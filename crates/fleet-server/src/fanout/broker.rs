//! The scheduler and the in-memory pipe between a derive and an install session.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fleet_core::DerivedCredential;
use sqlx::PgPool;
use tokio::time::{Instant as TokioInstant, interval_at};

use super::store::{FanoutRow, FanoutStore, PushBoxes};
use super::{
    AUTH_FAILED_HINT, DERIVE_FAILURES_BEFORE_AUTH_FAILED, FanoutLimits, QUEUE_LOGIN_BOX_DOWN,
    QUEUE_LOGIN_BOX_ONLY, QUEUE_PUSH_PENDING, SessionError, Sessions, expires_at_ms,
};

type PushKey = (i64, String, i64);

struct InFlight {
    set: Arc<Mutex<HashSet<PushKey>>>,
    key: PushKey,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut set) = self.set.lock() {
            set.remove(&self.key);
        }
    }
}

/// Why a push to one target was refused before any session opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushRefused {
    /// The login has no `interactive_fanout` row, or the target box does not exist.
    NotInFanout,
    /// The login box, the target and the fan-out row do not share one owner.
    OwnerMismatch,
    /// The target is the login box itself.
    TargetIsLoginBox,
    /// The login box is not `ready`.
    LoginBoxNotReady,
    /// The target is not `ready`.
    TargetNotReady,
    /// The database failed.
    Store,
}

/// What one scheduler pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassReport {
    /// Credentials derived.
    pub derived: u32,
    /// Targets that took an install.
    pub installed: u32,
    /// Targets skipped for a failed or unavailable install.
    pub skipped: u32,
    /// Derives that failed.
    pub derive_failures: u32,
    /// Logins marked `auth_failed`.
    pub auth_failed: u32,
}

/// The broker: the store, a [`Sessions`] and the limits.
#[derive(Debug)]
pub struct Broker<S> {
    store: FanoutStore,
    sessions: S,
    limits: FanoutLimits,
    in_flight: Arc<Mutex<HashSet<PushKey>>>,
}

fn millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl<S: Sessions> Broker<S> {
    /// Builds the broker over `pool`.
    pub fn new(pool: PgPool, sessions: S, limits: FanoutLimits) -> Self {
        Self {
            store: FanoutStore::new(pool),
            sessions,
            limits,
            in_flight: Arc::default(),
        }
    }

    /// Runs passes forever, one per [`FanoutLimits::interval`].
    pub async fn run(self: Arc<Self>) {
        let mut tick = interval_at(
            TokioInstant::now() + self.limits.interval,
            self.limits.interval,
        );
        loop {
            tick.tick().await;
            if let Err(error) = self.pass().await {
                tracing::error!(%error, "login fan-out pass failed");
            }
        }
    }

    /// Checks that a push of `login` to `target_box_id` is allowed: the fan-out row, the login
    /// box and the target share one owner, both boxes are `ready`, and the target is not the
    /// login box.
    ///
    /// # Errors
    ///
    /// Returns the [`PushRefused`] reason.
    pub async fn authorise(
        &self,
        owner_id: i64,
        login: &fleet_core::LoginName,
        target_box_id: i64,
    ) -> Result<(), PushRefused> {
        let boxes = self
            .store
            .boxes_of(owner_id, login, target_box_id)
            .await
            .map_err(|_| PushRefused::Store)?
            .ok_or(PushRefused::NotInFanout)?;
        check(owner_id, target_box_id, &boxes)
    }

    /// Runs one scheduler pass over every login in fan-out mode.
    ///
    /// # Errors
    ///
    /// Returns the database error that stopped the pass.
    pub async fn pass(&self) -> Result<PassReport, sqlx::Error> {
        let mut report = PassReport::default();
        for row in self.store.due().await? {
            if !self.store.login_box_ready(&row).await? {
                continue;
            }
            let targets = self
                .store
                .needy_targets(&row, self.limits.push_before)
                .await?;
            if targets.is_empty() {
                continue;
            }
            self.push(&row, &targets, &mut report).await?;
        }
        Ok(report)
    }

    /// Pushes a fresh credential to one target now, for the claim path: derive, authorise and
    /// install.
    ///
    /// # Errors
    ///
    /// Returns the database error.
    pub async fn ensure_fresh(
        &self,
        row: &FanoutRow,
        target_box_id: i64,
    ) -> Result<PassReport, sqlx::Error> {
        let mut report = PassReport::default();
        self.push(row, &[target_box_id], &mut report).await?;
        Ok(report)
    }

    /// Applies the claim gate for a box that found no Job: every queued Job of `owner_id` whose
    /// login is in fan-out mode and whose token on `box_name` has less than `margin` left gets
    /// a fixed queue reason. A login box that is `ready` starts a push to `box_name` in the
    /// background, one at a time per login and box, so the claim never waits on a session.
    ///
    /// # Errors
    ///
    /// Returns the database error.
    pub async fn gate(
        self: &Arc<Self>,
        box_name: &str,
        owner_id: i64,
        margin: Duration,
    ) -> Result<(), sqlx::Error> {
        let gated = self.store.gated(box_name, owner_id, margin).await?;
        let (mut pending, mut down, mut login_box_only) = (Vec::new(), Vec::new(), Vec::new());
        for job in gated {
            if job.target_box_id == job.row.login_box_id {
                login_box_only.push(job.job_id);
            } else if job.login_box_state != "ready" {
                down.push(job.job_id);
            } else {
                self.push_in_background(&job.row, job.target_box_id);
                pending.push(job.job_id);
            }
        }
        for (reason, ids) in [
            (QUEUE_PUSH_PENDING, pending),
            (QUEUE_LOGIN_BOX_DOWN, down),
            (QUEUE_LOGIN_BOX_ONLY, login_box_only),
        ] {
            if !ids.is_empty() {
                self.store.set_queue_reason(&ids, reason).await?;
            }
        }
        Ok(())
    }

    fn push_in_background(self: &Arc<Self>, row: &FanoutRow, target: i64) {
        let key = (row.owner_id, row.login_name.as_str().to_owned(), target);
        let inserted = self
            .in_flight
            .lock()
            .is_ok_and(|mut set| set.insert(key.clone()));
        if !inserted {
            return;
        }
        let guard = InFlight {
            set: Arc::clone(&self.in_flight),
            key,
        };
        let broker = Arc::clone(self);
        let row = row.clone();
        tokio::spawn(async move {
            if let Err(error) = broker.ensure_fresh(&row, target).await {
                tracing::error!(%error, "login fan-out claim push failed");
            }
            drop(guard);
        });
    }

    async fn derive(
        &self,
        row: &FanoutRow,
        report: &mut PassReport,
    ) -> Result<Option<(DerivedCredential, i64)>, sqlx::Error> {
        let started = Instant::now();
        let derived = self
            .sessions
            .derive(
                row.owner_id,
                row.login_box_id,
                &row.login_name,
                self.limits.session_limit,
            )
            .await;
        let frame = match derived {
            Ok(frame) => frame,
            Err(SessionError::Unavailable) => return Ok(None),
            Err(_) => return self.derive_failed(row, report).await,
        };
        let bytes = frame.len();
        let parsed = DerivedCredential::new(frame).ok().and_then(|credential| {
            let expiry = expires_at_ms(&credential)?;
            Some((credential, expiry))
        });
        let Some((credential, expiry)) = parsed else {
            tracing::warn!(
                login = row.login_name.as_str(),
                box_id = row.login_box_id,
                bytes,
                "login derive frame refused"
            );
            return self.derive_failed(row, report).await;
        };
        self.store.record_derived(row, expiry).await?;
        report.derived += 1;
        tracing::info!(
            login = row.login_name.as_str(),
            box_id = row.login_box_id,
            bytes,
            duration_ms = millis(started),
            "login derived"
        );
        Ok(Some((credential, expiry)))
    }

    async fn derive_failed(
        &self,
        row: &FanoutRow,
        report: &mut PassReport,
    ) -> Result<Option<(DerivedCredential, i64)>, sqlx::Error> {
        report.derive_failures += 1;
        let failures = self.store.count_failure(row).await?;
        if failures >= DERIVE_FAILURES_BEFORE_AUTH_FAILED {
            self.store.mark_auth_failed(row).await?;
            report.auth_failed += 1;
            tracing::warn!(
                login = row.login_name.as_str(),
                hint = AUTH_FAILED_HINT,
                "login marked auth_failed"
            );
        }
        Ok(None)
    }

    async fn push(
        &self,
        row: &FanoutRow,
        targets: &[i64],
        report: &mut PassReport,
    ) -> Result<(), sqlx::Error> {
        let Some((credential, expiry)) = self.derive(row, report).await? else {
            return Ok(());
        };
        for &target in targets {
            if let Err(refused) = self.authorise(row.owner_id, &row.login_name, target).await {
                report.skipped += 1;
                tracing::warn!(box_id = target, ?refused, "login push refused");
                continue;
            }
            let started = Instant::now();
            let sent = self
                .sessions
                .install(
                    row.owner_id,
                    target,
                    &row.login_name,
                    &credential,
                    self.limits.session_limit,
                )
                .await;
            if sent.is_err() {
                report.skipped += 1;
                continue;
            }
            self.store.record_target(row, target, expiry).await?;
            report.installed += 1;
            tracing::info!(
                login = row.login_name.as_str(),
                box_id = target,
                bytes = credential.as_bytes().len(),
                duration_ms = millis(started),
                "login installed"
            );
        }
        Ok(())
    }
}

fn check(owner_id: i64, target_box_id: i64, boxes: &PushBoxes) -> Result<(), PushRefused> {
    if boxes.login_box_owner != owner_id || boxes.target_owner != owner_id {
        return Err(PushRefused::OwnerMismatch);
    }
    if boxes.login_box_id == target_box_id {
        return Err(PushRefused::TargetIsLoginBox);
    }
    if boxes.login_box_state != "ready" {
        return Err(PushRefused::LoginBoxNotReady);
    }
    if boxes.target_state != "ready" {
        return Err(PushRefused::TargetNotReady);
    }
    Ok(())
}
