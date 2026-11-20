//! The `FleetBoxShell` RPCs (ADR-0090, ADR-0096): the server relays a PTY between a client and a
//! box without ever dialling the box.
//!
//! fleetd opens `ServeShell` outbound with a per-Box token and sends `ready`; the stream waits
//! in the [`Hub`] and serves exactly one session. A client's `OpenShell` validates its first
//! frame once ([`Open::parse`]), checks the owner, claims the box's one session slot, writes a
//! `shell_session` row and waits up to `pairing_expiry` for the box's stream. The session then
//! runs under an idle limit, a hard limit, a frame cap and a client frame rate cap, every limit
//! an injected value of [`ShellLimits`]. The server forwards bytes and counts them; it never
//! stores or logs one. Every refusal carries a fixed message: no client value reaches a status,
//! a frame or a log line.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use fleet_core::{BoxName, SHELL_FRAME_MAX, SHELL_HARD_LIMIT, SHELL_IDLE_LIMIT};
use fleet_proto::v1::fleet_box_shell_server::FleetBoxShell;
use fleet_proto::v1::{
    ListShellTargetsReply, ListShellTargetsRequest, ShellBoxFrame, ShellBoxHome, ShellClientFrame,
    ShellEndReason, ShellEnded, ShellJobTarget, ShellOpen, ShellOpened, ShellRelayFrame,
    ShellResize, ShellServerFrame, ShellStart, ShellTarget, ShellTargetInfo, shell_box_frame,
    shell_client_frame, shell_relay_frame, shell_server_frame, shell_target,
};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use tonic::codegen::BoxStream;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use super::FleetService;
use crate::auth::{ADMIN_REQUIRED, BoxCaller, Caller, Credential};

/// `FAILED_PRECONDITION` text while `FLEET_BOX_SHELL` is off.
pub const SHELL_OFF: &str = "box shell is off";

/// `PERMISSION_DENIED` text when the token names no User.
pub const SHELL_NEEDS_USER_TOKEN: &str = crate::auth::SHELL_NEEDS_USER_TOKEN;

/// `PERMISSION_DENIED` text when the caller may not open a shell in the box, or the box does not
/// exist. The two look alike so a name probe learns nothing.
pub const SHELL_NOT_PERMITTED: &str = "you may not open a shell in this box";

/// `PERMISSION_DENIED` text when `ServeShell` has no per-Box token of the box's owner.
pub const SHELL_BOX_TOKEN_REQUIRED: &str = "a box token of the box's owner is required";

/// `ALREADY_EXISTS` text when the box already has a shell session.
pub const SHELL_BUSY: &str = "a shell is already open in this box";

/// `INVALID_ARGUMENT` text for a first frame that is not a valid open request.
pub const SHELL_OPEN_INVALID: &str = "shell open request is not valid";

/// `INVALID_ARGUMENT` text when the first frame of `ServeShell` is not `ready`.
pub const SHELL_READY_INVALID: &str = "first frame must be ready";

/// `DEADLINE_EXCEEDED` text when no first frame arrives in time.
pub const SHELL_FIRST_FRAME_LATE: &str = "first frame did not arrive in time";

/// `NOT_FOUND` text when the caller has no managed box and named none.
pub const SHELL_NO_BOX: &str = "you have no managed box";

/// `NOT_FOUND` text when the Job is unknown, not running, or not the box owner's Job.
///
/// One text for all three, so a Job id cannot be probed.
pub const SHELL_NO_JOB: &str = "job is not running in this box";

/// `FAILED_PRECONDITION` text when the box is not `ready`.
pub const SHELL_BOX_NOT_READY: &str = "box is not ready";

/// `INTERNAL` text when the shell store fails.
pub const SHELL_STORE_FAILED: &str = "shell store error";

/// Largest terminal dimension in rows or columns.
pub const MAX_TERMINAL_DIM: u32 = 1000;

/// Longest `client_kind`, in bytes.
pub const MAX_CLIENT_KIND_BYTES: usize = 32;

/// Longest Job id, in bytes.
pub const MAX_JOB_ID_BYTES: usize = crate::jobs::MAX_JOB_ID_BYTES;

const MESSAGE_OVERHEAD: usize = 4096;
const CHANNEL_DEPTH: usize = 8;
const MAX_TARGET_ROWS: i64 = 2000;
const DEFAULT_RATE_FRAMES: usize = 200;
const DEFAULT_RATE_WINDOW: Duration = Duration::from_secs(1);
const DEFAULT_PAIRING_EXPIRY: Duration = Duration::from_secs(60);

const FIND_OWN_BOX: &str = "SELECT id, name, owner_user_id, state FROM managed_box \
WHERE owner_user_id = $1 AND state NOT IN ('gone', 'failed_start', 'lost')";
const FIND_BOX: &str = "SELECT id, name, owner_user_id, state FROM managed_box WHERE name = $1";
const FIND_SERVING_BOX: &str = "SELECT id FROM managed_box \
WHERE name = $1 AND owner_user_id = $2 AND state = 'ready'";
const FIND_JOB: &str = "SELECT 1 FROM jobs j JOIN users u ON u.id = $4 \
WHERE j.job_id = $1 AND j.box = $2 AND j.state = 'RUNNING' AND j.user_id = $3 \
FOR SHARE OF j, u";
const START: &str = "INSERT INTO shell_session \
(user_id, managed_box_id, target_kind, job_id, client_kind, admin_override) \
VALUES ($1, $2, $3, $4, $5, $6) RETURNING id";
const END: &str = "UPDATE shell_session SET ended_at = now(), end_reason = $2, \
bytes_to_box = $3, bytes_from_box = $4 WHERE id = $1 AND ended_at IS NULL";
const TARGETS: &str = "SELECT b.name, j.job_id, j.repo, j.claude_login, \
COALESCE((EXTRACT(EPOCH FROM now() - b.ready_at) * 1000)::bigint, 0), \
COALESCE((EXTRACT(EPOCH FROM now() - j.claimed_at) * 1000)::bigint, 0) \
FROM managed_box b \
LEFT JOIN jobs j ON j.box = b.name AND j.state = 'RUNNING' AND j.user_id = b.owner_user_id \
WHERE b.state = 'ready' AND ($1 OR b.owner_user_id = $2) \
ORDER BY b.id, j.claimed_at LIMIT $3";

/// The limits of one shell relay. Every value is injected so a test shrinks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellLimits {
    /// How long a client waits for the box's `ServeShell` stream, and how long a new `ServeShell`
    /// stream may take to send `ready`.
    pub pairing_expiry: Duration,
    /// A session with no frame in either direction for this long ends.
    pub idle: Duration,
    /// A session ends after this long, active or not.
    pub hard: Duration,
    /// Largest data payload of one frame, in bytes.
    pub frame_max: usize,
    /// Most client frames admitted in one `rate_window`.
    pub rate_frames: usize,
    /// The client frame rate window.
    pub rate_window: Duration,
}

impl Default for ShellLimits {
    fn default() -> Self {
        Self {
            pairing_expiry: DEFAULT_PAIRING_EXPIRY,
            idle: SHELL_IDLE_LIMIT,
            hard: SHELL_HARD_LIMIT,
            frame_max: SHELL_FRAME_MAX,
            rate_frames: DEFAULT_RATE_FRAMES,
            rate_window: DEFAULT_RATE_WINDOW,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndReason {
    Exited,
    ClientClosed,
    Idle,
    HardLimit,
    BoxGone,
    PairingExpired,
    Refused,
}

impl EndReason {
    const fn db(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::ClientClosed => "client_closed",
            Self::Idle => "idle",
            Self::HardLimit => "hard_limit",
            Self::BoxGone => "box_gone",
            Self::PairingExpired => "pairing_expired",
            Self::Refused => "refused",
        }
    }

    const fn wire(self) -> ShellEndReason {
        match self {
            Self::Exited => ShellEndReason::Exited,
            Self::ClientClosed => ShellEndReason::ClientClosed,
            Self::Idle => ShellEndReason::Idle,
            Self::HardLimit => ShellEndReason::HardLimit,
            Self::BoxGone => ShellEndReason::BoxGone,
            Self::PairingExpired => ShellEndReason::PairingExpired,
            Self::Refused => ShellEndReason::Refused,
        }
    }

    fn of_box(reason: i32) -> Self {
        match ShellEndReason::try_from(reason) {
            Ok(ShellEndReason::Idle) => Self::Idle,
            Ok(ShellEndReason::HardLimit) => Self::HardLimit,
            _ => Self::Exited,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetKind {
    BoxHome,
    Job(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Open {
    box_name: Option<String>,
    target: TargetKind,
    cols: u32,
    rows: u32,
    as_admin: bool,
    client_kind: String,
}

fn dimension(value: u32) -> bool {
    (1..=MAX_TERMINAL_DIM).contains(&value)
}

fn job_id_ok(raw: &str) -> bool {
    (1..=MAX_JOB_ID_BYTES).contains(&raw.len())
        && !raw.starts_with('-')
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn client_kind_ok(raw: &str) -> bool {
    let mut bytes = raw.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && raw.len() <= MAX_CLIENT_KIND_BYTES
        && bytes.all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

impl Open {
    fn parse(open: ShellOpen) -> Result<Self, Status> {
        let invalid = || Status::invalid_argument(SHELL_OPEN_INVALID);
        let box_name = if open.box_name.is_empty() {
            None
        } else {
            let name = BoxName::new(&open.box_name).map_err(|_| invalid())?;
            if !name.is_managed() {
                return Err(invalid());
            }
            Some(open.box_name)
        };
        let target = match open.target.and_then(|t| t.target) {
            None | Some(shell_target::Target::BoxHome(_)) => TargetKind::BoxHome,
            Some(shell_target::Target::Job(job)) => {
                if !job_id_ok(&job.job_id) {
                    return Err(invalid());
                }
                TargetKind::Job(job.job_id)
            }
        };
        if !dimension(open.cols) || !dimension(open.rows) || !client_kind_ok(&open.client_kind) {
            return Err(invalid());
        }
        Ok(Self {
            box_name,
            target,
            cols: open.cols,
            rows: open.rows,
            as_admin: open.as_admin,
            client_kind: open.client_kind,
        })
    }
}

#[derive(Debug)]
struct Plan {
    user_id: i64,
    box_id: i64,
    box_name: String,
    open: Open,
    admin_override: bool,
}

impl Plan {
    fn wire_target(&self) -> ShellTarget {
        ShellTarget {
            target: Some(match &self.open.target {
                TargetKind::BoxHome => shell_target::Target::BoxHome(ShellBoxHome {}),
                TargetKind::Job(id) => {
                    shell_target::Target::Job(ShellJobTarget { job_id: id.clone() })
                }
            }),
        }
    }
}

type RelayItem = Result<ShellRelayFrame, Status>;
type ServerItem = Result<ShellServerFrame, Status>;

enum BoxEvent {
    Data(Vec<u8>),
    Ended(ShellEnded),
    Refused,
}

struct BoxSide {
    to_box: mpsc::Sender<RelayItem>,
    from_box: mpsc::Receiver<BoxEvent>,
}

#[derive(Default)]
struct HubState {
    active: HashSet<String>,
    offers: HashMap<String, BoxSide>,
}

struct Hub {
    state: Mutex<HubState>,
    changed: watch::Sender<u64>,
}

impl Hub {
    fn new() -> Self {
        Self {
            state: Mutex::new(HubState::default()),
            changed: watch::channel(0).0,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn claim(self: &Arc<Self>, box_name: &str) -> Option<SessionGuard> {
        self.lock()
            .active
            .insert(box_name.to_owned())
            .then(|| SessionGuard {
                hub: Arc::clone(self),
                box_name: box_name.to_owned(),
            })
    }

    fn offer(&self, box_name: &str, side: BoxSide) {
        self.lock().offers.insert(box_name.to_owned(), side);
        self.changed.send_modify(|version| *version += 1);
    }

    fn take(&self, box_name: &str) -> Option<BoxSide> {
        let side = self.lock().offers.remove(box_name)?;
        (!side.to_box.is_closed()).then_some(side)
    }
}

struct SessionGuard {
    hub: Arc<Hub>,
    box_name: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.hub.lock().active.remove(&self.box_name);
    }
}

struct RateWindow {
    max: usize,
    window: Duration,
    started: Instant,
    count: usize,
}

impl RateWindow {
    fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            started: Instant::now(),
            count: 0,
        }
    }

    fn admit(&mut self) -> bool {
        let now = Instant::now();
        if now.saturating_duration_since(self.started) >= self.window {
            self.started = now;
            self.count = 0;
        }
        self.count += 1;
        self.count <= self.max
    }
}

#[derive(Default)]
struct Counts {
    to_box: u64,
    from_box: u64,
}

fn count(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

fn db_count(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

async fn pump(mut inbound: Streaming<ShellBoxFrame>, events: mpsc::Sender<BoxEvent>, max: usize) {
    loop {
        let event = match inbound.message().await {
            Ok(Some(ShellBoxFrame {
                frame: Some(shell_box_frame::Frame::Data(data)),
            })) if data.len() <= max => BoxEvent::Data(data),
            Ok(Some(ShellBoxFrame {
                frame: Some(shell_box_frame::Frame::Ended(ended)),
            })) => BoxEvent::Ended(ended),
            Ok(Some(_)) => BoxEvent::Refused,
            Ok(None) | Err(_) => return,
        };
        let last = !matches!(event, BoxEvent::Data(_));
        if events.send(event).await.is_err() || last {
            return;
        }
    }
}

/// The shell backend: the pool, the injected limits and the [`Hub`] of waiting box streams.
#[derive(Clone)]
pub(super) struct ShellRelay {
    pool: PgPool,
    limits: ShellLimits,
    hub: Arc<Hub>,
}

impl fmt::Debug for ShellRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellRelay").finish_non_exhaustive()
    }
}

struct BoxRow {
    id: i64,
    name: String,
    owner: i64,
    state: String,
}

fn store_failed(_: sqlx::Error) -> Status {
    Status::internal(SHELL_STORE_FAILED)
}

impl ShellRelay {
    pub(super) fn new(pool: PgPool, limits: ShellLimits) -> Self {
        Self {
            pool,
            limits,
            hub: Arc::new(Hub::new()),
        }
    }

    async fn read_open(&self, inbound: &mut Streaming<ShellClientFrame>) -> Result<Open, Status> {
        let first = timeout(self.limits.pairing_expiry, inbound.message())
            .await
            .map_err(|_| Status::deadline_exceeded(SHELL_FIRST_FRAME_LATE))?
            .map_err(|_| Status::invalid_argument(SHELL_OPEN_INVALID))?;
        match first {
            Some(ShellClientFrame {
                frame: Some(shell_client_frame::Frame::Open(open)),
            }) => Open::parse(open),
            _ => Err(Status::invalid_argument(SHELL_OPEN_INVALID)),
        }
    }

    async fn find_box(
        conn: &mut PgConnection,
        caller: Caller,
        open: &Open,
    ) -> Result<BoxRow, Status> {
        let row: Option<(i64, String, i64, String)> = match &open.box_name {
            None => {
                sqlx::query_as(FIND_OWN_BOX)
                    .bind(caller.user_id)
                    .fetch_optional(conn)
                    .await
            }
            Some(name) => {
                sqlx::query_as(FIND_BOX)
                    .bind(name)
                    .fetch_optional(conn)
                    .await
            }
        }
        .map_err(store_failed)?;
        match (row, &open.box_name) {
            (Some((id, name, owner, state)), _) => Ok(BoxRow {
                id,
                name,
                owner,
                state,
            }),
            (None, None) => Err(Status::not_found(SHELL_NO_BOX)),
            (None, Some(_)) => Err(Status::permission_denied(SHELL_NOT_PERMITTED)),
        }
    }

    /// Authorises `open` for `caller` on `tx`. A Job target takes `FOR SHARE` on the Job row and
    /// the caller's user row, and the lock lasts until the caller commits or drops `tx`.
    async fn authorise(
        tx: &mut Transaction<'_, Postgres>,
        caller: Caller,
        open: Open,
    ) -> Result<Plan, Status> {
        if open.as_admin && !caller.is_admin {
            return Err(Status::permission_denied(ADMIN_REQUIRED));
        }
        let row = Self::find_box(&mut **tx, caller, &open).await?;
        let owner = row.owner == caller.user_id;
        if !owner && !open.as_admin {
            return Err(Status::permission_denied(SHELL_NOT_PERMITTED));
        }
        if row.state != "ready" {
            return Err(Status::failed_precondition(SHELL_BOX_NOT_READY));
        }
        if let TargetKind::Job(job_id) = &open.target {
            let running: Option<i32> = sqlx::query_scalar(FIND_JOB)
                .bind(job_id)
                .bind(&row.name)
                .bind(row.owner)
                .bind(caller.user_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(store_failed)?;
            if running.is_none() {
                return Err(Status::not_found(SHELL_NO_JOB));
            }
        }
        Ok(Plan {
            user_id: caller.user_id,
            box_id: row.id,
            box_name: row.name,
            admin_override: !owner,
            open,
        })
    }

    async fn record_start(tx: &mut Transaction<'_, Postgres>, plan: &Plan) -> Result<i64, Status> {
        let (kind, job) = match &plan.open.target {
            TargetKind::BoxHome => ("box", None),
            TargetKind::Job(id) => ("job", Some(id.as_str())),
        };
        sqlx::query_scalar(START)
            .bind(plan.user_id)
            .bind(plan.box_id)
            .bind(kind)
            .bind(job)
            .bind(&plan.open.client_kind)
            .bind(plan.admin_override)
            .fetch_one(&mut **tx)
            .await
            .map_err(store_failed)
    }

    async fn record_end(&self, session: i64, reason: EndReason, counts: &Counts) {
        let closed = sqlx::query(END)
            .bind(session)
            .bind(reason.db())
            .bind(db_count(counts.to_box))
            .bind(db_count(counts.from_box))
            .execute(&self.pool)
            .await;
        if closed.is_err() {
            tracing::error!(session, "shell session row not closed");
        }
    }

    async fn pair(
        &self,
        box_name: &str,
        deadline: Instant,
        client: &mut Streaming<ShellClientFrame>,
    ) -> Result<BoxSide, EndReason> {
        let mut changes = self.hub.changed.subscribe();
        loop {
            if let Some(side) = self.hub.take(box_name) {
                return Ok(side);
            }
            tokio::select! {
                () = sleep_until(deadline) => return Err(EndReason::PairingExpired),
                changed = changes.changed() => {
                    if changed.is_err() {
                        return Err(EndReason::BoxGone);
                    }
                }
                frame = client.message() => {
                    return Err(match frame {
                        Ok(Some(_)) => EndReason::Refused,
                        Ok(None) | Err(_) => EndReason::ClientClosed,
                    });
                }
            }
        }
    }

    async fn forward(
        &self,
        frame: ShellClientFrame,
        to_box: &mpsc::Sender<RelayItem>,
        counts: &mut Counts,
        rate: &mut RateWindow,
        by: Instant,
    ) -> Result<(), EndReason> {
        let item = match frame.frame {
            Some(shell_client_frame::Frame::Data(data)) => {
                if data.len() > self.limits.frame_max || !rate.admit() {
                    return Err(EndReason::Refused);
                }
                counts.to_box = counts.to_box.saturating_add(count(data.len()));
                shell_relay_frame::Frame::Data(data)
            }
            Some(shell_client_frame::Frame::Resize(ShellResize { cols, rows })) => {
                if !dimension(cols) || !dimension(rows) || !rate.admit() {
                    return Err(EndReason::Refused);
                }
                shell_relay_frame::Frame::Resize(ShellResize { cols, rows })
            }
            Some(shell_client_frame::Frame::Open(_)) | None => return Err(EndReason::Refused),
        };
        match timeout_at(by, to_box.send(Ok(ShellRelayFrame { frame: Some(item) }))).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(EndReason::BoxGone),
            Err(_) => Err(EndReason::Idle),
        }
    }

    async fn drive(
        &self,
        plan: &Plan,
        client: &mut Streaming<ShellClientFrame>,
        out: &mpsc::Sender<ServerItem>,
        counts: &mut Counts,
    ) -> (EndReason, Option<i32>) {
        let limits = self.limits;
        let started = Instant::now();
        let hard_at = started + limits.hard;
        let mut side = match self
            .pair(&plan.box_name, started + limits.pairing_expiry, client)
            .await
        {
            Ok(side) => side,
            Err(reason) => return (reason, None),
        };
        let start = ShellRelayFrame {
            frame: Some(shell_relay_frame::Frame::Start(ShellStart {
                target: Some(plan.wire_target()),
                cols: plan.open.cols,
                rows: plan.open.rows,
            })),
        };
        if side.to_box.send(Ok(start)).await.is_err() {
            return (EndReason::BoxGone, None);
        }
        let opened = ShellServerFrame {
            frame: Some(shell_server_frame::Frame::Opened(ShellOpened {})),
        };
        if out.send(Ok(opened)).await.is_err() {
            return (EndReason::ClientClosed, None);
        }
        let mut idle_at = Instant::now() + limits.idle;
        let mut rate = RateWindow::new(limits.rate_frames, limits.rate_window);
        let outcome = loop {
            let by = hard_at.min(idle_at);
            let lapsed = if hard_at <= idle_at {
                EndReason::HardLimit
            } else {
                EndReason::Idle
            };
            tokio::select! {
                () = sleep_until(by) => break (lapsed, None),
                frame = client.message() => match frame {
                    Ok(Some(frame)) => {
                        idle_at = Instant::now() + limits.idle;
                        if let Err(reason) = self
                            .forward(frame, &side.to_box, counts, &mut rate, by)
                            .await
                        {
                            break (reason, None);
                        }
                    }
                    Ok(None) | Err(_) => break (EndReason::ClientClosed, None),
                },
                event = side.from_box.recv() => match event {
                    Some(BoxEvent::Data(data)) => {
                        idle_at = Instant::now() + limits.idle;
                        counts.from_box = counts.from_box.saturating_add(count(data.len()));
                        let frame = ShellServerFrame {
                            frame: Some(shell_server_frame::Frame::Data(data)),
                        };
                        match timeout_at(by, out.send(Ok(frame))).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => break (EndReason::ClientClosed, None),
                            Err(_) => break (lapsed, None),
                        }
                    }
                    Some(BoxEvent::Ended(ended)) => {
                        break (EndReason::of_box(ended.reason), ended.exit_code);
                    }
                    Some(BoxEvent::Refused) => break (EndReason::Refused, None),
                    None => break (EndReason::BoxGone, None),
                },
            }
        };
        let close = ShellRelayFrame {
            frame: Some(shell_relay_frame::Frame::Close(ShellEnded {
                reason: outcome.0.wire().into(),
                exit_code: None,
            })),
        };
        let _ = side.to_box.try_send(Ok(close));
        outcome
    }

    async fn run(
        self,
        session: i64,
        plan: Plan,
        guard: SessionGuard,
        mut client: Streaming<ShellClientFrame>,
        out: mpsc::Sender<ServerItem>,
    ) {
        let mut counts = Counts::default();
        let (reason, exit_code) = self.drive(&plan, &mut client, &out, &mut counts).await;
        self.record_end(session, reason, &counts).await;
        drop(guard);
        let ended = ShellServerFrame {
            frame: Some(shell_server_frame::Frame::Ended(ShellEnded {
                reason: reason.wire().into(),
                exit_code,
            })),
        };
        let _ = out.send(Ok(ended)).await;
    }

    async fn serve(
        &self,
        bound: BoxCaller,
        mut inbound: Streaming<ShellBoxFrame>,
    ) -> Result<BoxStream<ShellRelayFrame>, Status> {
        let first = timeout(self.limits.pairing_expiry, inbound.message())
            .await
            .map_err(|_| Status::deadline_exceeded(SHELL_FIRST_FRAME_LATE))?
            .map_err(|_| Status::invalid_argument(SHELL_READY_INVALID))?;
        if !matches!(
            first,
            Some(ShellBoxFrame {
                frame: Some(shell_box_frame::Frame::Ready(_)),
            })
        ) {
            return Err(Status::invalid_argument(SHELL_READY_INVALID));
        }
        let serving: Option<i64> = sqlx::query_scalar(FIND_SERVING_BOX)
            .bind(&bound.box_name)
            .bind(bound.user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(store_failed)?;
        if serving.is_none() {
            return Err(Status::permission_denied(SHELL_BOX_TOKEN_REQUIRED));
        }
        let (to_box, relay) = mpsc::channel(CHANNEL_DEPTH);
        let (events, from_box) = mpsc::channel(CHANNEL_DEPTH);
        tokio::spawn(pump(inbound, events, self.limits.frame_max));
        self.hub
            .offer(&bound.box_name, BoxSide { to_box, from_box });
        Ok(Box::pin(ReceiverStream::new(relay)))
    }

    async fn targets(
        &self,
        caller: Caller,
        as_admin: bool,
    ) -> Result<Vec<ShellTargetInfo>, Status> {
        if as_admin && !caller.is_admin {
            return Err(Status::permission_denied(ADMIN_REQUIRED));
        }
        let rows: Vec<(
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
            i64,
        )> = sqlx::query_as(TARGETS)
            .bind(as_admin)
            .bind(caller.user_id)
            .bind(MAX_TARGET_ROWS)
            .fetch_all(&self.pool)
            .await
            .map_err(store_failed)?;
        let age = |ms: i64| u64::try_from(ms).unwrap_or(0);
        let mut listed = Vec::new();
        let mut previous: Option<String> = None;
        for (box_name, job_id, repo, login, box_age, job_age) in rows {
            if previous.as_deref() != Some(box_name.as_str()) {
                listed.push(ShellTargetInfo {
                    box_name: box_name.clone(),
                    target: Some(ShellTarget {
                        target: Some(shell_target::Target::BoxHome(ShellBoxHome {})),
                    }),
                    repo: String::new(),
                    claude_login: String::new(),
                    age_ms: age(box_age),
                });
                previous = Some(box_name.clone());
            }
            if let Some(job_id) = job_id {
                listed.push(ShellTargetInfo {
                    box_name,
                    target: Some(ShellTarget {
                        target: Some(shell_target::Target::Job(ShellJobTarget { job_id })),
                    }),
                    repo: repo.unwrap_or_default(),
                    claude_login: login.unwrap_or_default(),
                    age_ms: age(job_age),
                });
            }
        }
        Ok(listed)
    }
}

fn user_of<T>(request: &Request<T>) -> Result<Caller, Status> {
    request
        .extensions()
        .get::<Caller>()
        .copied()
        .filter(|_| {
            request.extensions().get::<Credential>() != Some(&Credential::SharedClientToken)
        })
        .ok_or_else(|| Status::permission_denied(SHELL_NEEDS_USER_TOKEN))
}

impl FleetService {
    fn shell(&self) -> Result<&ShellRelay, Status> {
        self.shell
            .as_ref()
            .ok_or_else(|| Status::failed_precondition(SHELL_OFF))
    }

    /// Turns the Box shell on with `limits`. Without it every `FleetBoxShell` RPC answers
    /// `FAILED_PRECONDITION` with [`SHELL_OFF`].
    #[must_use]
    pub fn with_box_shell(mut self, limits: Option<ShellLimits>) -> Self {
        let pool = self.store.pool().clone();
        self.shell = limits.map(|limits| ShellRelay::new(pool, limits));
        self
    }
}

/// The largest message the shell service decodes: a frame payload and the protobuf framing.
pub const SHELL_MESSAGE_MAX: usize = SHELL_FRAME_MAX + MESSAGE_OVERHEAD;

#[tonic::async_trait]
impl FleetBoxShell for FleetService {
    type OpenShellStream = BoxStream<ShellServerFrame>;
    type ServeShellStream = BoxStream<ShellRelayFrame>;

    async fn open_shell(
        &self,
        request: Request<Streaming<ShellClientFrame>>,
    ) -> Result<Response<Self::OpenShellStream>, Status> {
        let relay = self.shell()?.clone();
        let caller = user_of(&request)?;
        let mut inbound = request.into_inner();
        let open = relay.read_open(&mut inbound).await?;
        let mut tx = relay.pool.begin().await.map_err(store_failed)?;
        let plan = ShellRelay::authorise(&mut tx, caller, open).await?;
        let guard = relay
            .hub
            .claim(&plan.box_name)
            .ok_or_else(|| Status::already_exists(SHELL_BUSY))?;
        let session = ShellRelay::record_start(&mut tx, &plan).await?;
        tx.commit().await.map_err(store_failed)?;
        let (out, replies) = mpsc::channel(CHANNEL_DEPTH);
        tokio::spawn(relay.run(session, plan, guard, inbound, out));
        Ok(Response::new(Box::pin(ReceiverStream::new(replies))))
    }

    async fn serve_shell(
        &self,
        request: Request<Streaming<ShellBoxFrame>>,
    ) -> Result<Response<Self::ServeShellStream>, Status> {
        let relay = self.shell()?;
        let bound = request
            .extensions()
            .get::<BoxCaller>()
            .cloned()
            .ok_or_else(|| Status::permission_denied(SHELL_BOX_TOKEN_REQUIRED))?;
        relay
            .serve(bound, request.into_inner())
            .await
            .map(Response::new)
    }

    async fn list_shell_targets(
        &self,
        request: Request<ListShellTargetsRequest>,
    ) -> Result<Response<ListShellTargetsReply>, Status> {
        let relay = self.shell()?;
        let caller = user_of(&request)?;
        let targets = relay.targets(caller, request.get_ref().as_admin).await?;
        Ok(Response::new(ListShellTargetsReply { targets }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(5);
    const NOT_YET: Duration = Duration::from_millis(500);

    fn open(box_name: &str, job_id: Option<&str>, client_kind: &str, cols: u32) -> ShellOpen {
        ShellOpen {
            box_name: box_name.to_owned(),
            target: job_id.map(|id| ShellTarget {
                target: Some(shell_target::Target::Job(ShellJobTarget {
                    job_id: id.to_owned(),
                })),
            }),
            cols,
            rows: 24,
            as_admin: false,
            client_kind: client_kind.to_owned(),
        }
    }

    #[test]
    fn hostile_open_fields_are_refused_with_the_fixed_text() {
        let long_kind = "a".repeat(MAX_CLIENT_KIND_BYTES + 1);
        let long_box = format!("sbx-{}", "1".repeat(21));
        let long_job = "j".repeat(65);
        let hostile: Vec<ShellOpen> = vec![
            open("sbx-1\r\n", None, "fleet-cli", 80),
            open("sbx-1\n", None, "fleet-cli", 80),
            open("sbx-1\u{85}", None, "fleet-cli", 80),
            open("sbx-1\u{2028}", None, "fleet-cli", 80),
            open("sbx-1@evil", None, "fleet-cli", 80),
            open("sbx-1\\x", None, "fleet-cli", 80),
            open("[::1]", None, "fleet-cli", 80),
            open("sbx-", None, "fleet-cli", 80),
            open(" sbx-1", None, "fleet-cli", 80),
            open("sbx-1 ", None, "fleet-cli", 80),
            open("SBX-1", None, "fleet-cli", 80),
            open("sbx-\u{661}", None, "fleet-cli", 80),
            open("sbx-1/../sbx-2", None, "fleet-cli", 80),
            open("box-one", None, "fleet-cli", 80),
            open(&long_box, None, "fleet-cli", 80),
            open("", Some("job\r\nx"), "fleet-cli", 80),
            open("", Some("job id"), "fleet-cli", 80),
            open("", Some("job/../x"), "fleet-cli", 80),
            open("", Some("-job"), "fleet-cli", 80),
            open("", Some("job.id"), "fleet-cli", 80),
            open("", Some(""), "fleet-cli", 80),
            open("", Some(&long_job), "fleet-cli", 80),
            open("", Some("j\u{2028}"), "fleet-cli", 80),
            open("", None, "", 80),
            open("", None, "Fleet-Cli", 80),
            open("", None, "fleet cli", 80),
            open("", None, "fleet-cli\r\n", 80),
            open("", None, "-fleet", 80),
            open("", None, "f\u{e9}", 80),
            open("", None, &long_kind, 80),
            open("", None, "fleet-cli", 0),
            open("", None, "fleet-cli", MAX_TERMINAL_DIM + 1),
        ];
        for message in hostile {
            let refused = Open::parse(message.clone()).unwrap_err();
            assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{message:?}");
            assert_eq!(refused.message(), SHELL_OPEN_INVALID);
        }
        let accepted = Open::parse(open(
            "sbx-12",
            Some("01J0000000000000000000000A"),
            "fleet-cli",
            80,
        ));
        assert!(accepted.is_ok_and(|parsed| parsed.box_name.as_deref() == Some("sbx-12")));
    }

    #[sqlx::test]
    #[expect(clippy::unwrap_used, reason = "test code asserts by panicking")]
    async fn job_open_holds_the_job_row_until_the_audit_row_commits(pool: PgPool) {
        let owner: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, is_admin) VALUES ('alice', false) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let box_name: String = sqlx::query_scalar(
            "INSERT INTO managed_box (owner_user_id, state, ready_at) \
             VALUES ($1, 'ready', now()) RETURNING name",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, box, user_id) \
             VALUES ('held-job', 'p', 'r', 'main', 'b', false, 'RUNNING', $1, $2)",
        )
        .bind(&box_name)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let caller = Caller {
            user_id: owner,
            is_admin: false,
        };
        let parsed = Open::parse(open("", Some("held-job"), "fleet-cli", 80)).unwrap();
        let mut tx = pool.begin().await.unwrap();
        let plan = ShellRelay::authorise(&mut tx, caller, parsed)
            .await
            .unwrap();
        ShellRelay::record_start(&mut tx, &plan).await.unwrap();
        let other = pool.clone();
        let mut finish = tokio::spawn(async move {
            sqlx::query("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id = 'held-job'")
                .execute(&other)
                .await
        });
        assert!(
            timeout(NOT_YET, &mut finish).await.is_err(),
            "the job left running while the open transaction held its row"
        );
        tx.commit().await.unwrap();
        let done = timeout(WAIT, finish).await.unwrap().unwrap().unwrap();
        assert_eq!(done.rows_affected(), 1);
    }
}
