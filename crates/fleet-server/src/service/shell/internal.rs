//! Server-initiated shell sessions for the login fan-out broker (ADR-0121).
//!
//! The broker opens a session on a box's waiting `ServeShell` stream with no client on the
//! other end. It uses the same hub, session slot and `shell_session` row as a client shell, so a
//! box serves one session at a time and every session is audited. Only byte counts and the end
//! reason reach the row and the log.

use std::future::Future;
use std::time::Duration;

use fleet_core::{DERIVED_CREDENTIAL_MAX, DerivedCredential, LoginName};
use fleet_proto::v1::{
    ShellEnded, ShellLoginDerive, ShellLoginInstall, ShellLoginRemove, ShellRelayFrame, ShellStart,
    ShellTarget, shell_relay_frame, shell_target,
};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout_at};
use zeroize::Zeroizing;

use super::{BoxEvent, BoxSide, Counts, EndReason, FleetService, START, ShellRelay, store_failed};
use crate::fanout::{Broker, FanoutLimits, SessionError, Sessions};

const FIND_READY_BOX: &str = "SELECT name FROM managed_box \
WHERE id = $1 AND owner_user_id = $2 AND state = 'ready' FOR SHARE";
const CLIENT_KIND: &str = "fanout";
const COLS: u32 = 80;
const ROWS: u32 = 24;

enum Role<'a> {
    Derive,
    Install(&'a DerivedCredential),
    Remove,
}

impl ShellRelay {
    async fn pair_internal(&self, box_name: &str, deadline: Instant) -> Result<BoxSide, EndReason> {
        let mut changes = self.hub.changed.subscribe();
        loop {
            if let Some(side) = self.hub.take(box_name) {
                return Ok(side);
            }
            tokio::select! {
                () = sleep_until(deadline) => return Err(EndReason::PairingExpired),
                signal = changes.changed() => {
                    if signal.is_err() {
                        return Err(EndReason::BoxGone);
                    }
                }
            }
        }
    }

    async fn converse(
        side: &mut BoxSide,
        role: &Role<'_>,
        deadline: Instant,
        counts: &mut Counts,
    ) -> (EndReason, Result<Option<Vec<u8>>, SessionError>) {
        if let Role::Install(credential) = role {
            let bytes = credential.as_bytes().to_vec();
            counts.to_box = super::count(bytes.len());
            let frame = ShellRelayFrame {
                frame: Some(shell_relay_frame::Frame::Data(bytes)),
            };
            if side.to_box.send(Ok(frame)).await.is_err() {
                return (EndReason::BoxGone, Err(SessionError::Unavailable));
            }
        }
        let mut frame: Option<Zeroizing<Vec<u8>>> = None;
        loop {
            let event = match timeout_at(deadline, side.from_box.recv()).await {
                Err(_) => return (EndReason::HardLimit, Err(SessionError::Failed)),
                Ok(None) => return (EndReason::BoxGone, Err(SessionError::Failed)),
                Ok(Some(event)) => event,
            };
            match (event, role) {
                (BoxEvent::Data(data), Role::Derive) => {
                    let data = Zeroizing::new(data);
                    counts.from_box = counts.from_box.saturating_add(super::count(data.len()));
                    if frame.is_some() || data.len() > DERIVED_CREDENTIAL_MAX {
                        return (EndReason::Refused, Err(SessionError::Failed));
                    }
                    frame = Some(data);
                }
                (BoxEvent::Ended(ended), _) => {
                    let clean = ended.exit_code == Some(0);
                    let reason = EndReason::of_box(ended.reason);
                    return match (clean, role, frame) {
                        (true, Role::Install(_) | Role::Remove, None) => (reason, Ok(None)),
                        (true, Role::Derive, Some(mut data)) => {
                            (reason, Ok(Some(std::mem::take(&mut *data))))
                        }
                        _ => (reason, Err(SessionError::Failed)),
                    };
                }
                _ => return (EndReason::Refused, Err(SessionError::Failed)),
            }
        }
    }

    async fn run_internal(
        &self,
        owner_id: i64,
        box_id: i64,
        login: &LoginName,
        role: Role<'_>,
        limit: Duration,
    ) -> Result<Option<Vec<u8>>, SessionError> {
        let started = Instant::now();
        let deadline = started + limit;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|_| SessionError::Unavailable)?;
        let name: Option<String> = sqlx::query_scalar(FIND_READY_BOX)
            .bind(box_id)
            .bind(owner_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| SessionError::Unavailable)?;
        let name = name.ok_or(SessionError::Unavailable)?;
        let guard = self.hub.claim(&name).ok_or(SessionError::Unavailable)?;
        let session: i64 = sqlx::query_scalar(START)
            .bind(owner_id)
            .bind(box_id)
            .bind("box")
            .bind(None::<&str>)
            .bind(CLIENT_KIND)
            .bind(false)
            .fetch_one(&mut *tx)
            .await
            .map_err(|err| {
                let _ = store_failed(err);
                SessionError::Unavailable
            })?;
        tx.commit().await.map_err(|_| SessionError::Unavailable)?;
        let mut counts = Counts::default();
        let (reason, outcome) = match self.pair_internal(&name, deadline).await {
            Err(reason) => (reason, Err(SessionError::Unavailable)),
            Ok(mut side) => {
                let target = ShellTarget {
                    target: Some(match role {
                        Role::Derive => shell_target::Target::LoginDerive(ShellLoginDerive {
                            login: login.as_str().to_owned(),
                        }),
                        Role::Install(_) => shell_target::Target::LoginInstall(ShellLoginInstall {
                            login: login.as_str().to_owned(),
                        }),
                        Role::Remove => shell_target::Target::LoginRemove(ShellLoginRemove {
                            login: login.as_str().to_owned(),
                        }),
                    }),
                };
                let start = ShellRelayFrame {
                    frame: Some(shell_relay_frame::Frame::Start(ShellStart {
                        target: Some(target),
                        cols: COLS,
                        rows: ROWS,
                    })),
                };
                let result = if side.to_box.send(Ok(start)).await.is_err() {
                    (EndReason::BoxGone, Err(SessionError::Unavailable))
                } else {
                    Self::converse(&mut side, &role, deadline, &mut counts).await
                };
                let close = ShellRelayFrame {
                    frame: Some(shell_relay_frame::Frame::Close(ShellEnded {
                        reason: result.0.wire().into(),
                        exit_code: None,
                    })),
                };
                let _ = side.to_box.try_send(Ok(close));
                result
            }
        };
        self.record_end(session, reason, &counts).await;
        drop(guard);
        outcome
    }
}

/// The real [`Sessions`]: shell sessions over the relay's hub.
#[derive(Debug, Clone)]
struct HubSessions {
    relay: ShellRelay,
}

impl Sessions for HubSessions {
    fn derive(
        &self,
        owner_id: i64,
        box_id: i64,
        login: &LoginName,
        limit: Duration,
    ) -> impl Future<Output = Result<Vec<u8>, SessionError>> + Send {
        let login = login.clone();
        async move {
            self.relay
                .run_internal(owner_id, box_id, &login, Role::Derive, limit)
                .await?
                .ok_or(SessionError::Failed)
        }
    }

    fn install(
        &self,
        owner_id: i64,
        box_id: i64,
        login: &LoginName,
        credential: &DerivedCredential,
        limit: Duration,
    ) -> impl Future<Output = Result<(), SessionError>> + Send {
        let login = login.clone();
        async move {
            self.relay
                .run_internal(owner_id, box_id, &login, Role::Install(credential), limit)
                .await
                .map(|_| ())
        }
    }
}

/// Aborts the scheduler task when the last clone of the service drops.
#[derive(Debug)]
#[expect(
    unreachable_pub,
    reason = "re-exported to the service through a private module"
)]
pub struct Scheduler {
    task: JoinHandle<()>,
    broker: std::sync::Arc<Broker<HubSessions>>,
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl super::super::login_remove::LoginRemover for ShellRelay {
    fn remove(
        &self,
        owner_id: i64,
        box_id: i64,
        login: &LoginName,
    ) -> impl Future<Output = Result<(), SessionError>> + Send {
        let login = login.clone();
        async move {
            self.run_internal(
                owner_id,
                box_id,
                &login,
                Role::Remove,
                crate::fanout::SESSION_LIMIT,
            )
            .await
            .map(|_| ())
        }
    }
}

impl FleetService {
    /// Turns the login fan-out on: interactive-fanout reports are accepted and a scheduler runs
    /// until the last clone of the service drops. `None`, or a service with the Box shell off,
    /// leaves it off, runs no scheduler and refuses interactive-fanout reports.
    #[must_use]
    pub fn with_login_fanout(mut self, limits: Option<FanoutLimits>) -> Self {
        self.fanout = match (limits, &self.shell) {
            (Some(limits), Some(relay)) => {
                let sessions = HubSessions {
                    relay: relay.clone(),
                };
                let broker =
                    std::sync::Arc::new(Broker::new(self.store.pool().clone(), sessions, limits));
                let task = tokio::spawn(std::sync::Arc::clone(&broker).run());
                Some(std::sync::Arc::new(Scheduler { task, broker }))
            }
            _ => None,
        };
        self
    }

    /// Holds back queued Login Jobs a box cannot start for want of token margin and starts the
    /// push (ADR-0121). Does nothing while the fan-out is off. A database failure is logged and
    /// leaves the Jobs without a reason.
    pub(crate) async fn gate_fanout(&self, box_name: &str, owner_id: i64) {
        let Some(scheduler) = &self.fanout else {
            return;
        };
        if let Err(error) = scheduler
            .broker
            .gate(box_name, owner_id, crate::fanout::CLAIM_MARGIN)
            .await
        {
            tracing::error!(%error, "login fan-out claim gate failed");
        }
    }

    /// Whether the login fan-out scheduler runs.
    #[must_use]
    pub const fn login_fanout_running(&self) -> bool {
        self.fanout.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::PgPool;
    use tokio::sync::mpsc;

    use super::super::{CHANNEL_DEPTH, ShellLimits};

    const TOKEN: &[u8] = b"canary-frame";

    struct Rig {
        relay: ShellRelay,
        pool: PgPool,
        owner: i64,
        box_id: i64,
        name: String,
        login: LoginName,
    }

    async fn rig(pool: PgPool) -> Rig {
        crate::store::Store::new(pool.clone())
            .migrate()
            .await
            .unwrap();
        let owner: i64 =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
                .fetch_one(&pool)
                .await
                .unwrap();
        let (box_id, name): (i64, String) = sqlx::query_as(
            "INSERT INTO managed_box (owner_user_id, name, state) \
             VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), 'ready') RETURNING id, name",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        Rig {
            relay: ShellRelay::new(pool.clone(), ShellLimits::default()),
            pool,
            owner,
            box_id,
            name,
            login: LoginName::new("work").unwrap(),
        }
    }

    fn offer(
        rig: &Rig,
    ) -> (
        mpsc::Receiver<super::super::RelayItem>,
        mpsc::Sender<BoxEvent>,
    ) {
        let (to_box, relay) = mpsc::channel(CHANNEL_DEPTH);
        let (events, from_box) = mpsc::channel(CHANNEL_DEPTH);
        rig.relay.hub.offer(&rig.name, to_box, from_box);
        (relay, events)
    }

    fn exited(code: i32) -> BoxEvent {
        BoxEvent::Ended(ShellEnded {
            reason: fleet_proto::v1::ShellEndReason::Exited.into(),
            exit_code: Some(code),
        })
    }

    async fn session_row(rig: &Rig) -> (String, String, i64, i64) {
        sqlx::query_as(
            "SELECT client_kind, end_reason, bytes_to_box, bytes_from_box FROM shell_session \
             WHERE managed_box_id = $1",
        )
        .bind(rig.box_id)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
    }

    #[sqlx::test]
    async fn a_derive_session_returns_the_one_frame_and_audits_counts_only(pool: PgPool) {
        let rig = rig(pool).await;
        let (mut relay, events) = offer(&rig);
        let relay_box = tokio::spawn(async move {
            let start = relay.recv().await.unwrap().unwrap();
            events.send(BoxEvent::Data(TOKEN.to_vec())).await.unwrap();
            events.send(exited(0)).await.unwrap();
            start
        });
        let frame = rig
            .relay
            .run_internal(
                rig.owner,
                rig.box_id,
                &rig.login,
                Role::Derive,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(frame.as_deref(), Some(TOKEN));
        let start = relay_box.await.unwrap();
        assert!(matches!(
            start.frame,
            Some(shell_relay_frame::Frame::Start(ShellStart {
                target: Some(ShellTarget {
                    target: Some(shell_target::Target::LoginDerive(_))
                }),
                ..
            }))
        ));
        let row = session_row(&rig).await;
        assert_eq!((row.0.as_str(), row.1.as_str()), ("fanout", "exited"));
        assert_eq!((row.2, row.3), (0, i64::try_from(TOKEN.len()).unwrap()));
    }

    #[sqlx::test]
    async fn an_install_session_delivers_the_frame_and_needs_a_clean_exit(pool: PgPool) {
        let rig = rig(pool).await;
        let credential = DerivedCredential::new(TOKEN.to_vec()).unwrap();
        let (mut relay, events) = offer(&rig);
        let relay_box = tokio::spawn(async move {
            relay.recv().await.unwrap().unwrap();
            let data = relay.recv().await.unwrap().unwrap();
            events.send(exited(0)).await.unwrap();
            data
        });
        let done = rig
            .relay
            .run_internal(
                rig.owner,
                rig.box_id,
                &rig.login,
                Role::Install(&credential),
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(done, Ok(None));
        assert!(matches!(
            relay_box.await.unwrap().frame,
            Some(shell_relay_frame::Frame::Data(bytes)) if bytes == TOKEN
        ));
        let (offer_relay, events) = offer(&rig);
        events.send(exited(1)).await.unwrap();
        let failed = rig
            .relay
            .run_internal(
                rig.owner,
                rig.box_id,
                &rig.login,
                Role::Install(&credential),
                Duration::from_secs(5),
            )
            .await;
        drop(offer_relay);
        assert_eq!(failed, Err(SessionError::Failed));
    }

    #[sqlx::test]
    async fn a_silent_box_ends_the_session_at_the_hard_limit(pool: PgPool) {
        let rig = rig(pool).await;
        let (_relay, _events) = offer(&rig);
        let outcome = rig
            .relay
            .run_internal(
                rig.owner,
                rig.box_id,
                &rig.login,
                Role::Derive,
                Duration::from_millis(200),
            )
            .await;
        assert_eq!(outcome, Err(SessionError::Failed));
        assert_eq!(session_row(&rig).await.1, "hard_limit");
    }

    #[sqlx::test]
    async fn an_oversize_or_second_frame_ends_the_derive_as_failed(pool: PgPool) {
        let rig = rig(pool).await;
        for frames in [
            vec![vec![b'a'; DERIVED_CREDENTIAL_MAX + 1]],
            vec![TOKEN.to_vec(), TOKEN.to_vec()],
        ] {
            let (_relay, events) = offer(&rig);
            for frame in frames {
                events.send(BoxEvent::Data(frame)).await.unwrap();
            }
            events.send(exited(0)).await.unwrap();
            let outcome = rig
                .relay
                .run_internal(
                    rig.owner,
                    rig.box_id,
                    &rig.login,
                    Role::Derive,
                    Duration::from_secs(5),
                )
                .await;
            assert_eq!(outcome, Err(SessionError::Failed));
        }
    }

    #[sqlx::test]
    async fn another_owners_box_and_a_busy_box_never_open(pool: PgPool) {
        let rig = rig(pool).await;
        let (_relay, _events) = offer(&rig);
        let stranger: i64 =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ('bob') RETURNING id")
                .fetch_one(&rig.pool)
                .await
                .unwrap();
        let wrong_owner = rig
            .relay
            .run_internal(
                stranger,
                rig.box_id,
                &rig.login,
                Role::Derive,
                Duration::from_secs(1),
            )
            .await;
        assert_eq!(wrong_owner, Err(SessionError::Unavailable));
        let held = rig.relay.hub.claim(&rig.name).unwrap();
        let busy = rig
            .relay
            .run_internal(
                rig.owner,
                rig.box_id,
                &rig.login,
                Role::Derive,
                Duration::from_secs(1),
            )
            .await;
        drop(held);
        assert_eq!(busy, Err(SessionError::Unavailable));
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM shell_session")
            .fetch_one(&rig.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }
}
