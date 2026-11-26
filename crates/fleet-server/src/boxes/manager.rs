//! The Managed Box lifecycle (ADR-0088): create, delete and the reconcile pass.
//!
//! [`BoxManager`] ties the `managed_box` rows, the [`BoxPlatform`] and the [`BoxesConfig`]
//! together. Every create, delete and reconcile pass first takes the Postgres advisory lock
//! [`BOXES_LOCK_KEY`] with `pg_try_advisory_xact_lock`, held on a transaction that stays open
//! for the whole operation. A second server instance, or a second call in this one, gets
//! [`BoxManagerError::Busy`] and changes nothing. Because the lock excludes every other
//! operation, a `requested` or `creating` row that a pass sees belongs to a create that never
//! finished.
//!
//! A failed create cleans up before it returns: the row leaves `requested` and `creating`,
//! and the pod, if the platform made one, is deleted. The home PVC is never deleted here
//! (ADR-0091). Inferred, not part of the design: [`START_BOUND_SECS`] of 180 s and a pass
//! every [`RECONCILE_INTERVAL`].
//!
//! With the box lifecycle on (ADR-0111, `BoxesConfig::scratch_persistent`) the same pass also
//! pauses idle boxes, resumes paused ones and expires each box's scratch and home volumes, all
//! under the same lock. A pause deletes the pod, keeps the row `paused` and starts that box's
//! volume clocks. A resume moves the row to `creating` and clears the clocks in one transaction
//! before it ensures the scratch claim, so an expiry racing a resume deletes nothing. A resume
//! with no free slot leaves the row `paused` and retries with a backoff.
//!
//! With `BoxesConfig::roll_image` on (ADR-0130) the pass also rolls boxes onto a newer image:
//! a `ready` box whose pod runs another image digest than the configured one, with no Job or
//! shell on it, moves to `creating` with its tokens closed, loses its pod and gets a new pod on
//! the same row and home volume. One box rolls per pass, and a roll that cannot finish keeps its
//! row `creating`, marked by columns on the row so a restart resumes it, and retries with a
//! backoff until `ROLL_BOUND_SECS` or `MAX_ROLL_ATTEMPTS` fails it as `roll_failed`. The roll
//! needs neither the lifecycle nor a `paused` row.
//!
//! [`BoxManagerError`] holds fixed reasons only. No client value reaches its `Display`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fleet_core::BoxName;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};

use super::config::BoxesConfig;
use super::lifecycle::Lifecycle;
use super::platform::{BoxPlatform, CreatedPod, PlatformError, PodInfo, PodPhase};
use super::spec::{BoxId, BoxSpec, ManagedBoxName, OwnerId};
use crate::box_volume::BoxVolumes;
use crate::managed_box::{
    MAX_BOXES_PER_USER, ManagedBox, ManagedBoxError, ManagedBoxState, ManagedBoxes, PodName,
    PodUid, RetireReason, RollState,
};

/// Box slots: the most live Managed Boxes at once. The `ResourceQuota` `pods: 10` in
/// `deploy/boxes/` matches it (ADR-0088, ADR-0091).
pub const BOX_SLOTS: usize = 10;

/// The Postgres advisory lock key every create, delete and reconcile pass takes.
pub const BOXES_LOCK_KEY: i64 = 0x666c_6565_7442_6f78;

/// How long a box may stay `starting` before the reconciler gives up on it, in seconds.
pub const START_BOUND_SECS: i64 = 180;

/// Seconds an image roll may run before the row fails as `roll_failed` (ADR-0130).
pub const ROLL_BOUND_SECS: i64 = 900;

/// Failed attempts to start the new pod of a roll before the row fails as `roll_failed`.
pub const MAX_ROLL_ATTEMPTS: i32 = 8;

/// First wait before a resume that found no free slot tries again.
pub const RESUME_BACKOFF_START: Duration = Duration::from_secs(5);

/// Longest wait between resume attempts of a box that waits for a slot.
pub const RESUME_BACKOFF_MAX: Duration = Duration::from_secs(300);

/// Pause between reconcile passes in the server binary.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

/// Why a manager operation failed. Messages are fixed text.
#[derive(Debug)]
#[non_exhaustive]
pub enum BoxManagerError {
    /// Another create, delete or pass holds the advisory lock.
    Busy,
    /// [`BOX_SLOTS`] boxes are live.
    AtCapacity,
    /// No user has the owner id.
    NoSuchOwner,
    /// The owner already has [`MAX_BOXES_PER_USER`] live boxes.
    OwnerHasLiveBox,
    /// The chosen box name is in use, or every generated name clashed.
    NameTaken,
    /// No box has the id.
    NoSuchBox,
    /// The platform call failed.
    Platform(PlatformError),
    /// The row store failed.
    Store(ManagedBoxError),
}

impl fmt::Display for BoxManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Busy => "another box operation is running",
            Self::AtCapacity => "no free box slot",
            Self::NoSuchOwner => "no such user",
            Self::OwnerHasLiveBox => "the user has the most managed boxes allowed",
            Self::NameTaken => "the box name is taken",
            Self::NoSuchBox => "no such managed box",
            Self::Platform(e) => e.reason(),
            Self::Store(_) => "managed box store error",
        })
    }
}

impl std::error::Error for BoxManagerError {}

impl From<PlatformError> for BoxManagerError {
    fn from(e: PlatformError) -> Self {
        Self::Platform(e)
    }
}

impl From<ManagedBoxError> for BoxManagerError {
    fn from(e: ManagedBoxError) -> Self {
        match e {
            ManagedBoxError::NoSuchOwner => Self::NoSuchOwner,
            ManagedBoxError::OwnerHasLiveBox => Self::OwnerHasLiveBox,
            ManagedBoxError::NameTaken => Self::NameTaken,
            ManagedBoxError::NoSuchBox => Self::NoSuchBox,
            other => Self::Store(other),
        }
    }
}

impl From<sqlx::Error> for BoxManagerError {
    fn from(e: sqlx::Error) -> Self {
        Self::Store(ManagedBoxError::Db(e))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    CreateFailed,
    PodRecordFailed,
    CreateInterrupted,
    StartTimeout,
    PodMissing,
    PodFailed,
    Deleted,
    ResumeFailed,
    RollFailed,
}

impl Why {
    #[cfg(test)]
    const ALL: [Self; 9] = [
        Self::CreateFailed,
        Self::PodRecordFailed,
        Self::CreateInterrupted,
        Self::StartTimeout,
        Self::PodMissing,
        Self::PodFailed,
        Self::Deleted,
        Self::ResumeFailed,
        Self::RollFailed,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::CreateFailed => "create_failed",
            Self::PodRecordFailed => "pod_record_failed",
            Self::CreateInterrupted => "create_interrupted",
            Self::StartTimeout => "start_timeout",
            Self::PodMissing => "pod_missing",
            Self::PodFailed => "pod_failed",
            Self::Deleted => "deleted",
            Self::ResumeFailed => "resume_failed",
            Self::RollFailed => "roll_failed",
        }
    }

    fn reason(self) -> Option<RetireReason> {
        RetireReason::new(self.as_str()).ok()
    }
}

/// What one reconcile pass changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Rows moved to `failed_start`: a `starting` row past [`START_BOUND_SECS`], or a
    /// `requested` or `creating` row left by an interrupted create.
    pub failed_start: u32,
    /// Boxes moved from `ready` to `paused` with their pod deleted.
    pub paused: u32,
    /// Boxes moved from `paused` to `creating` with a new pod.
    pub resumed: u32,
    /// Paused boxes with work that found no free slot.
    pub resume_waiting: u32,
    /// Scratch claims deleted at their expiry.
    pub scratch_deleted: u32,
    /// Home volumes deleted at their expiry.
    pub home_expired: u32,
    /// Rows moved to `lost` because their pod vanished.
    pub lost: u32,
    /// `draining` rows moved to `gone` because their pod vanished.
    pub gone: u32,
    /// Labelled pods with no live row that the pass deleted.
    pub orphans_deleted: u32,
    /// Boxes whose roll made a new pod.
    pub rolled: u32,
    /// Rolls that wait for the old pod to go or for a backoff to pass.
    pub roll_waiting: u32,
    /// Items the pass could not finish. The next pass retries them.
    pub errors: u32,
}

impl ReconcileReport {
    /// Whether the pass changed nothing and met no error.
    pub const fn is_quiet(&self) -> bool {
        self.failed_start == 0
            && self.paused == 0
            && self.resumed == 0
            && self.resume_waiting == 0
            && self.rolled == 0
            && self.roll_waiting == 0
            && self.scratch_deleted == 0
            && self.home_expired == 0
            && self.lost == 0
            && self.gone == 0
            && self.orphans_deleted == 0
            && self.errors == 0
    }
}

/// A future boxed for use behind [`BoxControl`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The calls the admin RPCs make, object safe so the service holds one handle whatever the
/// platform.
pub trait BoxControl: Send + Sync {
    /// See [`BoxManager::create_for_user`].
    fn create_for_user(
        &self,
        owner: OwnerId,
        name: Option<BoxName>,
    ) -> BoxFuture<'_, Result<ManagedBox, BoxManagerError>>;

    /// See [`BoxManager::delete_box`].
    fn delete_box(&self, box_id: i64) -> BoxFuture<'_, Result<ManagedBox, BoxManagerError>>;

    /// See [`BoxManager::list`].
    fn list(&self) -> BoxFuture<'_, Result<Vec<ManagedBox>, BoxManagerError>>;

    /// See [`BoxManager::image_pending`].
    fn image_pending(&self, box_id: i64) -> bool;
}

/// Creates, deletes and reconciles Managed Boxes.
pub struct BoxManager<P> {
    pool: PgPool,
    store: ManagedBoxes,
    platform: P,
    config: BoxesConfig,
    slots: usize,
    start_bound_secs: i64,
    lifecycle: Lifecycle,
    volumes: BoxVolumes,
    resume_waits: Mutex<HashMap<i64, ResumeWait>>,
    roll_waits: Mutex<HashMap<i64, ResumeWait>>,
    image_pending: Mutex<HashSet<i64>>,
    resume_backoff: (Duration, Duration),
}

#[derive(Debug, Clone, Copy)]
struct ResumeWait {
    retry_at: Instant,
    wait: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RollStep {
    Waiting,
    Rolled,
    Failed,
}

impl<P: BoxPlatform> BoxManager<P> {
    /// A manager with [`BOX_SLOTS`] slots and [`START_BOUND_SECS`].
    pub fn new(pool: PgPool, platform: P, config: BoxesConfig) -> Self {
        Self {
            store: ManagedBoxes::new(pool.clone()),
            lifecycle: Lifecycle::new(pool.clone()),
            volumes: BoxVolumes::new(pool.clone()),
            resume_waits: Mutex::new(HashMap::new()),
            roll_waits: Mutex::new(HashMap::new()),
            image_pending: Mutex::new(HashSet::new()),
            resume_backoff: (RESUME_BACKOFF_START, RESUME_BACKOFF_MAX),
            pool,
            platform,
            config,
            slots: BOX_SLOTS,
            start_bound_secs: START_BOUND_SECS,
        }
    }

    /// The same manager with another slot cap, so a test can cross it cheaply.
    #[must_use]
    pub const fn with_slots(mut self, slots: usize) -> Self {
        self.slots = slots;
        self
    }

    /// The same manager with another start bound, in seconds.
    #[must_use]
    pub const fn with_start_bound_secs(mut self, secs: i64) -> Self {
        self.start_bound_secs = secs;
        self
    }

    /// The same manager with another resume backoff: the first wait and the longest.
    #[must_use]
    pub const fn with_resume_backoff(mut self, start: Duration, max: Duration) -> Self {
        self.resume_backoff = (start, max);
        self
    }

    const fn lifecycle_on(&self) -> bool {
        self.config.scratch_persistent()
    }

    async fn lock(&self) -> Result<Transaction<'static, Postgres>, BoxManagerError> {
        let mut tx = self.pool.begin().await?;
        let held: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
            .bind(BOXES_LOCK_KEY)
            .fetch_one(&mut *tx)
            .await?;
        if held {
            Ok(tx)
        } else {
            Err(BoxManagerError::Busy)
        }
    }

    async fn release(tx: Transaction<'static, Postgres>) {
        if tx.commit().await.is_err() {
            tracing::warn!("box advisory lock release failed");
        }
    }

    /// Creates one of the owner's boxes: a `requested` row, the home PVC, the pod, then
    /// `starting` with the pod name and UID recorded. The owner's cap of
    /// [`MAX_BOXES_PER_USER`] live boxes is checked first, then the slot cap, so an owner at the
    /// cap on a full node learns of the cap. The trigger `managed_box_cap` stays the guard under
    /// a race. A failure after the row exists moves it to `failed_start`, deletes the pod when
    /// one may exist and returns the cause, so no row stays `requested` or `creating`.
    ///
    /// # Errors
    ///
    /// Returns [`BoxManagerError::Busy`], [`BoxManagerError::AtCapacity`],
    /// [`BoxManagerError::NoSuchOwner`], [`BoxManagerError::OwnerHasLiveBox`],
    /// [`BoxManagerError::NameTaken`], [`BoxManagerError::Platform`] and [`BoxManagerError::Store`].
    pub async fn create_for_user(
        &self,
        owner: OwnerId,
        name: Option<BoxName>,
    ) -> Result<ManagedBox, BoxManagerError> {
        let lock = self.lock().await?;
        let result = self.create_locked(owner, name.as_ref()).await;
        Self::release(lock).await;
        result
    }

    async fn create_locked(
        &self,
        owner: OwnerId,
        name: Option<&BoxName>,
    ) -> Result<ManagedBox, BoxManagerError> {
        if self.store.live_for_owner(owner.get()).await?.len() >= MAX_BOXES_PER_USER {
            return Err(BoxManagerError::OwnerHasLiveBox);
        }
        if !self.has_free_slot().await? {
            return Err(BoxManagerError::AtCapacity);
        }
        let row = self.store.create(owner.get(), name).await?;
        let Ok(spec) = BoxSpec::new(row.name.as_str(), row.id, owner.get()) else {
            self.abandon(&row, None, Why::CreateFailed).await;
            return Err(BoxManagerError::Store(ManagedBoxError::BadTransition));
        };
        if let Err(e) = self.platform.ensure_home_pvc(&spec).await {
            self.abandon(&row, None, Why::CreateFailed).await;
            return Err(e.into());
        }
        if let Err(e) = self.ensure_scratch(&spec).await {
            self.abandon(&row, None, Why::CreateFailed).await;
            return Err(e);
        }
        if let Err(e) = self
            .store
            .set_state(row.id, ManagedBoxState::Creating, None)
            .await
        {
            self.abandon(&row, None, Why::CreateFailed).await;
            return Err(e.into());
        }
        let created = match self.platform.create_pod(&spec).await {
            Ok(created) => created,
            Err(e) => {
                let foreign = matches!(e, PlatformError::AlreadyExists);
                let pod = (!foreign).then(|| spec.box_name());
                self.abandon(&row, pod, Why::CreateFailed).await;
                return Err(e.into());
            }
        };
        match self.record(&row, &created).await {
            Ok(recorded) => Ok(recorded),
            Err(e) => {
                self.abandon(&row, Some(spec.box_name()), Why::PodRecordFailed)
                    .await;
                Err(e)
            }
        }
    }

    async fn has_free_slot(&self) -> Result<bool, BoxManagerError> {
        let rows = usize::try_from(self.store.count_live().await?).unwrap_or(usize::MAX);
        let listed = self.platform.list_pods().await?;
        let pods = listed.iter().filter(|pod| !pod.phase.is_over()).count();
        let pods = pods.saturating_add(usize::try_from(listed.skipped).unwrap_or(usize::MAX));
        Ok(rows.max(pods) < self.slots)
    }

    async fn ensure_scratch(&self, spec: &BoxSpec) -> Result<(), BoxManagerError> {
        if !self.lifecycle_on() {
            return Ok(());
        }
        self.platform.ensure_scratch_pvc(spec).await?;
        self.volumes.pod_created(spec.box_id().get()).await?;
        Ok(())
    }

    async fn pod_gone(&self, box_id: i64) -> Result<(), BoxManagerError> {
        if self.lifecycle_on() {
            self.volumes
                .pod_gone(box_id, self.config.lifecycle().volume_ttls())
                .await?;
        }
        Ok(())
    }

    async fn record(
        &self,
        row: &ManagedBox,
        created: &CreatedPod,
    ) -> Result<ManagedBox, BoxManagerError> {
        let invalid = || BoxManagerError::Store(ManagedBoxError::BadTransition);
        let name = PodName::new(&created.name).map_err(|_| invalid())?;
        let uid = PodUid::new(&created.uid).map_err(|_| invalid())?;
        Ok(self.store.record_pod(row.id, &name, &uid).await?)
    }

    async fn abandon(&self, row: &ManagedBox, pod: Option<&ManagedBoxName>, why: Why) {
        if self
            .store
            .set_state(row.id, ManagedBoxState::FailedStart, why.reason().as_ref())
            .await
            .is_err()
        {
            tracing::warn!(box_id = row.id, "box row not moved to failed_start");
        }
        if self.pod_gone(row.id).await.is_err() {
            tracing::warn!(box_id = row.id, "box volume clocks not started");
        }
        if let Some(name) = pod
            && self.platform.delete_pod(name).await.is_err()
        {
            tracing::warn!(box_id = row.id, "box pod not deleted after a failed create");
        }
    }

    /// Retires the box: `draining`, delete the pod, close its box tokens, then `gone` with
    /// the retire reason `deleted`. A box that is over already succeeds and still closes any
    /// token it holds, and a pod that is gone already is not an error. The home PVC stays.
    ///
    /// # Errors
    ///
    /// Returns [`BoxManagerError::Busy`], [`BoxManagerError::NoSuchBox`],
    /// [`BoxManagerError::Platform`] and [`BoxManagerError::Store`]. After a failure past
    /// `draining` the row stays `draining` and a repeat call finishes the job.
    pub async fn delete_box(&self, box_id: i64) -> Result<ManagedBox, BoxManagerError> {
        let lock = self.lock().await?;
        let result = self.delete_locked(box_id).await;
        Self::release(lock).await;
        result
    }

    async fn delete_locked(&self, box_id: i64) -> Result<ManagedBox, BoxManagerError> {
        let row = self
            .store
            .get(box_id)
            .await?
            .ok_or(BoxManagerError::NoSuchBox)?;
        if row.state.is_terminal() {
            self.store.revoke_box_tokens(&row.name).await?;
            return Ok(row);
        }
        if row.state.can_move_to(ManagedBoxState::Draining) {
            self.store
                .set_state(row.id, ManagedBoxState::Draining, None)
                .await?;
        }
        let name = ManagedBoxName::new(row.name.as_str())
            .map_err(|_| BoxManagerError::Store(ManagedBoxError::BadTransition))?;
        self.platform.delete_pod(&name).await?;
        let gone = self
            .store
            .retire_revoking(
                row.id,
                ManagedBoxState::Gone,
                Why::Deleted.reason().as_ref(),
            )
            .await?;
        if row.state != ManagedBoxState::Paused {
            self.pod_gone(row.id).await?;
        }
        Ok(gone)
    }

    /// The newest rows, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`BoxManagerError::Store`].
    pub async fn list(&self) -> Result<Vec<ManagedBox>, BoxManagerError> {
        Ok(self.store.list_recent().await?)
    }

    /// One reconcile pass under the advisory lock.
    ///
    /// - A `requested` or `creating` row: an interrupted create. Move to `failed_start`, then
    ///   delete its pod if one exists.
    /// - A `starting` row older than the start bound: move to `failed_start`, then delete the
    ///   pod. A row that enrolled in the meantime is left alone.
    /// - A `starting` row whose pod ended (phase `Failed` or `Succeeded`): move to
    ///   `failed_start`, then delete the pod.
    /// - A `starting` or `ready` row whose pod is gone or ended: move to `lost` and close its
    ///   box tokens in one transaction, then delete the pod.
    /// - A `draining` row with a pod: delete the pod again.
    /// - A `draining` row whose pod is gone: move to `gone` and close its box tokens.
    /// - A labelled pod with no live row: delete it.
    /// - A pass whose listing skipped an unreadable labelled pod changes nothing, since its row
    ///   could not be told apart from a missing pod.
    /// - A `paused` row with a pod: delete the pod.
    ///
    /// - A `creating` row that an image roll holds waits for its pod to go, then gets a new one.
    ///
    /// With the lifecycle on, the pass runs the pause, resume, scratch expiry and home expiry
    /// steps, in that order. With the image roll on, it ends with the roll step.
    ///
    /// An item that fails is counted in [`ReconcileReport::errors`] and retried next pass.
    ///
    /// # Errors
    ///
    /// Returns [`BoxManagerError::Busy`], [`BoxManagerError::Platform`] when the pods cannot be
    /// listed, and [`BoxManagerError::Store`] when the rows cannot be read.
    pub async fn reconcile_once(&self) -> Result<ReconcileReport, BoxManagerError> {
        let lock = self.lock().await?;
        let result = self.reconcile_locked().await;
        Self::release(lock).await;
        result
    }

    async fn reconcile_locked(&self) -> Result<ReconcileReport, BoxManagerError> {
        let listed = self.platform.list_pods().await?;
        let pods = listed.pods;
        let rows = self.store.live_with_age().await?;
        if listed.skipped > 0 {
            tracing::warn!(
                skipped = listed.skipped,
                "box rows left alone: a labelled pod could not be read"
            );
            return Ok(ReconcileReport::default());
        }
        let by_name: HashMap<&str, &PodInfo> =
            pods.iter().map(|p| (p.box_name.as_str(), p)).collect();
        let rolls: HashMap<i64, RollState> = self
            .store
            .rolls()
            .await?
            .into_iter()
            .map(|r| (r.id, r))
            .collect();
        let mut report = ReconcileReport::default();
        for (row, age) in &rows {
            let pod = by_name.get(row.name.as_str()).copied();
            let rolling = rolls.contains_key(&row.id);
            if let Err(e) = self
                .reconcile_row(row, *age, pod, rolling, &mut report)
                .await
            {
                report.errors += 1;
                tracing::warn!(box_id = row.id, reason = %e, "box reconcile step failed");
            }
        }
        let live: HashSet<&str> = rows.iter().map(|(r, _)| r.name.as_str()).collect();
        for pod in pods.iter().filter(|p| !live.contains(p.box_name.as_str())) {
            match self.platform.delete_pod(&pod.box_name).await {
                Ok(()) => report.orphans_deleted += 1,
                Err(e) => {
                    report.errors += 1;
                    tracing::warn!(reason = %e, "orphan box pod not deleted");
                }
            }
        }
        if self.lifecycle_on() {
            self.lifecycle_passes(&rows, &pods, &mut report).await;
        }
        if self.config.roll_image() {
            self.roll_pass(&rows, &pods, &rolls, &mut report).await;
        }
        Ok(report)
    }

    async fn lifecycle_passes(
        &self,
        rows: &[(ManagedBox, i64)],
        pods: &[PodInfo],
        report: &mut ReconcileReport,
    ) {
        let by_name: HashMap<&str, &PodInfo> =
            pods.iter().map(|p| (p.box_name.as_str(), p)).collect();
        let settled = |result: Result<(), BoxManagerError>, report: &mut ReconcileReport| {
            if let Err(e) = result {
                report.errors += 1;
                tracing::warn!(reason = %e, "box lifecycle step failed");
            }
        };
        for (row, _) in rows
            .iter()
            .filter(|(r, _)| r.state == ManagedBoxState::Ready)
        {
            if by_name.contains_key(row.name.as_str()) {
                settled(self.plan_pause(row).await, report);
            }
        }
        match self.store.past_pause_deadline().await {
            Ok(due) => {
                for id in due {
                    settled(self.pause_box(id, report).await, report);
                }
            }
            Err(e) => settled(Err(e.into()), report),
        }
        for (row, _) in rows
            .iter()
            .filter(|(r, _)| r.state == ManagedBoxState::Paused)
        {
            let pod_left = by_name.contains_key(row.name.as_str());
            settled(self.resume_box(row, pod_left, report).await, report);
        }
        settled(self.expire_scratch(report).await, report);
        settled(self.expire_home(report).await, report);
    }

    async fn plan_pause(&self, row: &ManagedBox) -> Result<(), BoxManagerError> {
        let life = self.config.lifecycle();
        let plan = self
            .lifecycle
            .pause_plan(
                row.id,
                life.pause_after_ask_secs,
                life.pause_after_idle_secs,
            )
            .await?;
        let in_secs = plan.filter(|p| !p.blocked).map(|p| p.secs_left);
        self.store.set_pause_deadline(row.id, in_secs).await?;
        Ok(())
    }

    async fn pause_box(
        &self,
        id: i64,
        report: &mut ReconcileReport,
    ) -> Result<(), BoxManagerError> {
        let Some(row) = self.store.get(id).await? else {
            return Ok(());
        };
        let life = self.config.lifecycle();
        let plan = self
            .lifecycle
            .pause_plan(id, life.pause_after_ask_secs, life.pause_after_idle_secs)
            .await?;
        if plan.is_none_or(|p| p.blocked || p.secs_left > 0) {
            self.store.set_pause_deadline(id, None).await?;
            return Ok(());
        }
        self.lifecycle
            .park(row.name.as_str(), row.owner_user_id, life.home_ttl_secs)
            .await?;
        match self.store.pause(id, life.volume_ttls()).await {
            Ok(_) => {}
            Err(ManagedBoxError::BadTransition) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        report.paused += 1;
        let name = ManagedBoxName::new(row.name.as_str())
            .map_err(|_| BoxManagerError::Store(ManagedBoxError::BadTransition))?;
        self.platform.delete_pod(&name).await?;
        Ok(())
    }

    fn resume_due(&self, id: i64) -> bool {
        let waits = self
            .resume_waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        waits.get(&id).is_none_or(|w| w.retry_at <= Instant::now())
    }

    fn note_resume_wait(&self, id: i64) {
        self.back_off(&self.resume_waits, id);
    }

    fn back_off(&self, waits: &Mutex<HashMap<i64, ResumeWait>>, id: i64) {
        let (start, max) = self.resume_backoff;
        let mut waits = waits.lock().unwrap_or_else(PoisonError::into_inner);
        let wait = waits
            .get(&id)
            .map_or(start, |w| {
                if w.wait.is_zero() {
                    start
                } else {
                    w.wait.saturating_mul(2)
                }
            })
            .min(max.max(start));
        waits.insert(
            id,
            ResumeWait {
                retry_at: Instant::now() + wait,
                wait,
            },
        );
    }

    fn clear_resume_wait(&self, id: i64) {
        self.resume_waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }

    /// Whether a paused box waits for a free slot: it has work and no pass has resumed it.
    /// The CLI status shows "waiting for a free box slot" while this is true.
    ///
    /// # Errors
    ///
    /// Returns [`BoxManagerError::Store`].
    pub async fn waiting_for_slot(&self, row: &ManagedBox) -> Result<bool, BoxManagerError> {
        if row.state != ManagedBoxState::Paused {
            return Ok(false);
        }
        Ok(self
            .lifecycle
            .resume_pending(row.owner_user_id, row.name.as_str())
            .await?)
    }

    async fn resume_box(
        &self,
        row: &ManagedBox,
        pod_left: bool,
        report: &mut ReconcileReport,
    ) -> Result<(), BoxManagerError> {
        if pod_left
            || !self
                .lifecycle
                .resume_pending(row.owner_user_id, row.name.as_str())
                .await?
        {
            return Ok(());
        }
        if !self.resume_due(row.id) {
            report.resume_waiting += 1;
            return Ok(());
        }
        if !self.has_free_slot().await? {
            self.note_resume_wait(row.id);
            report.resume_waiting += 1;
            return Ok(());
        }
        let spec = BoxSpec::new(row.name.as_str(), row.id, row.owner_user_id)
            .map_err(|_| BoxManagerError::Store(ManagedBoxError::BadTransition))?;
        match self.store.resume(row.id).await {
            Ok(_) => {}
            Err(ManagedBoxError::BadTransition) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        self.clear_resume_wait(row.id);
        self.lifecycle
            .requeue_parked(row.owner_user_id, row.name.as_str())
            .await?;
        match self.start_pod(row, &spec).await {
            Ok(_) => {
                report.resumed += 1;
                Ok(())
            }
            Err(e) => {
                self.abandon(row, Some(spec.box_name()), Why::ResumeFailed)
                    .await;
                Err(e)
            }
        }
    }

    async fn start_pod(
        &self,
        row: &ManagedBox,
        spec: &BoxSpec,
    ) -> Result<ManagedBox, BoxManagerError> {
        self.platform.ensure_home_pvc(spec).await?;
        self.ensure_scratch(spec).await?;
        let created = self.platform.create_pod(spec).await?;
        self.record(row, &created).await
    }

    /// Whether the box runs an older image than the configured one and waits for a quiet moment
    /// to roll. The answer is from the last reconcile pass of this server.
    pub fn image_pending(&self, box_id: i64) -> bool {
        self.image_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&box_id)
    }

    async fn roll_pass(
        &self,
        rows: &[(ManagedBox, i64)],
        pods: &[PodInfo],
        rolls: &HashMap<i64, RollState>,
        report: &mut ReconcileReport,
    ) {
        let by_name: HashMap<&str, &PodInfo> =
            pods.iter().map(|p| (p.box_name.as_str(), p)).collect();
        self.roll_waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|id, _| rolls.contains_key(id));
        let settled = |result: Result<(), BoxManagerError>, report: &mut ReconcileReport| {
            if let Err(e) = result {
                report.errors += 1;
                tracing::warn!(reason = %e, "box roll step failed");
            }
        };
        let mut in_flight = false;
        for (row, _) in rows
            .iter()
            .filter(|(r, _)| r.state == ManagedBoxState::Creating)
        {
            let Some(roll) = rolls.get(&row.id) else {
                continue;
            };
            let pod = by_name.get(row.name.as_str()).copied();
            match self.continue_roll(row, roll, pod, report).await {
                Ok(RollStep::Waiting) => in_flight = true,
                Ok(RollStep::Rolled | RollStep::Failed) => {}
                Err(e) => {
                    in_flight = true;
                    settled(Err(e), report);
                }
            }
        }
        let busy = in_flight
            || report.rolled > 0
            || rows
                .iter()
                .any(|(r, _)| r.state == ManagedBoxState::Starting);
        let mut pending: HashSet<i64> = rows
            .iter()
            .map(|(r, _)| r)
            .filter(|r| r.state == ManagedBoxState::Ready)
            .filter(|r| {
                by_name.get(r.name.as_str()).is_some_and(|pod| {
                    pod.phase == PodPhase::Running && pod.drifted_from(self.config.image())
                })
            })
            .map(|r| r.id)
            .collect();
        if !busy {
            let mut candidates: Vec<i64> = pending.iter().copied().collect();
            candidates.sort_unstable();
            for id in candidates {
                let Some((row, _)) = rows.iter().find(|(r, _)| r.id == id) else {
                    continue;
                };
                match self.begin_roll(row, report).await {
                    Ok(false) => {}
                    Ok(true) => {
                        pending.remove(&id);
                        break;
                    }
                    Err(e) => {
                        settled(Err(e), report);
                        break;
                    }
                }
            }
        }
        *self
            .image_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = pending;
    }

    async fn begin_roll(
        &self,
        row: &ManagedBox,
        report: &mut ReconcileReport,
    ) -> Result<bool, BoxManagerError> {
        let name = ManagedBoxName::new(row.name.as_str())
            .map_err(|_| BoxManagerError::Store(ManagedBoxError::BadTransition))?;
        match self.store.begin_roll(row.id).await {
            Ok(Some(_)) => {}
            Ok(None) | Err(ManagedBoxError::BadTransition) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        let started = RollState {
            id: row.id,
            from_uid: row.pod_uid.clone(),
            attempts: 0,
            age_secs: 0,
        };
        let deleted = self.platform.delete_pod(&name).await;
        if let Err(e) = deleted {
            self.note_roll_failure(row.id).await;
            return Err(e.into());
        }
        self.continue_roll(row, &started, None, report).await?;
        Ok(true)
    }

    async fn continue_roll(
        &self,
        row: &ManagedBox,
        roll: &RollState,
        pod: Option<&PodInfo>,
        report: &mut ReconcileReport,
    ) -> Result<RollStep, BoxManagerError> {
        if roll.age_secs > ROLL_BOUND_SECS || roll.attempts >= MAX_ROLL_ATTEMPTS {
            self.fail_roll(row, pod, report).await?;
            return Ok(RollStep::Failed);
        }
        let stepped = self.roll_step(row, roll, pod, report).await;
        if stepped.is_err() {
            self.note_roll_failure(row.id).await;
        }
        stepped
    }

    async fn roll_step(
        &self,
        row: &ManagedBox,
        roll: &RollState,
        pod: Option<&PodInfo>,
        report: &mut ReconcileReport,
    ) -> Result<RollStep, BoxManagerError> {
        if let Some(pod) = pod {
            let old = roll.from_uid.as_deref() == Some(pod.uid.as_str());
            if !old && pod.drifted_from(self.config.image()) {
                self.fail_roll(row, Some(pod), report).await?;
                return Ok(RollStep::Failed);
            }
            if !old {
                let created = CreatedPod {
                    name: pod.name.clone(),
                    uid: pod.uid.clone(),
                };
                self.record(row, &created).await?;
                self.finish_roll(row.id, report);
                return Ok(RollStep::Rolled);
            }
            report.roll_waiting += 1;
            self.platform.delete_pod(&pod.box_name).await?;
            return Ok(RollStep::Waiting);
        }
        let due = self
            .roll_waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&row.id)
            .is_none_or(|w| w.retry_at <= Instant::now());
        if !due {
            report.roll_waiting += 1;
            return Ok(RollStep::Waiting);
        }
        let spec = BoxSpec::new(row.name.as_str(), row.id, row.owner_user_id)
            .map_err(|_| BoxManagerError::Store(ManagedBoxError::BadTransition))?;
        match self.start_pod(row, &spec).await {
            Ok(_) => {
                self.finish_roll(row.id, report);
                Ok(RollStep::Rolled)
            }
            Err(BoxManagerError::Platform(PlatformError::AlreadyExists)) => {
                report.roll_waiting += 1;
                Ok(RollStep::Waiting)
            }
            Err(e) => Err(e),
        }
    }

    fn finish_roll(&self, id: i64, report: &mut ReconcileReport) {
        self.roll_waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        report.rolled += 1;
    }

    async fn note_roll_failure(&self, id: i64) {
        self.back_off(&self.roll_waits, id);
        if self.store.note_roll_attempt(id).await.is_err() {
            tracing::warn!(box_id = id, "box roll attempt not counted");
        }
    }

    async fn fail_roll(
        &self,
        row: &ManagedBox,
        pod: Option<&PodInfo>,
        report: &mut ReconcileReport,
    ) -> Result<(), BoxManagerError> {
        if let Some(pod) = pod {
            self.platform.delete_pod(&pod.box_name).await?;
        }
        match self
            .store
            .set_state(
                row.id,
                ManagedBoxState::FailedStart,
                Why::RollFailed.reason().as_ref(),
            )
            .await
        {
            Ok(_) => {}
            Err(ManagedBoxError::BadTransition) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        self.roll_waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&row.id);
        report.failed_start += 1;
        tracing::warn!(box_id = row.id, "box roll gave up, the home volume stays");
        Ok(())
    }

    async fn expire_scratch(&self, report: &mut ReconcileReport) -> Result<(), BoxManagerError> {
        for box_id in self.volumes.scratch_due().await? {
            if self.lifecycle.has_active_pod(box_id).await? {
                continue;
            }
            let Ok(id) = BoxId::new(box_id) else {
                continue;
            };
            self.platform.delete_scratch_pvc(id).await?;
            if self.volumes.expire_scratch(box_id).await? {
                report.scratch_deleted += 1;
            }
        }
        Ok(())
    }

    async fn expire_home(&self, report: &mut ReconcileReport) -> Result<(), BoxManagerError> {
        for box_id in self.volumes.home_due().await? {
            if self.lifecycle.has_active_pod(box_id).await? {
                continue;
            }
            let Ok(id) = BoxId::new(box_id) else {
                continue;
            };
            self.platform.delete_scratch_pvc(id).await?;
            self.platform.delete_home_pvc(id).await?;
            self.lifecycle.expire_home_effects(box_id).await?;
            if self.volumes.expire_home(box_id).await? {
                report.home_expired += 1;
            }
        }
        Ok(())
    }

    async fn reconcile_row(
        &self,
        row: &ManagedBox,
        age: i64,
        pod: Option<&PodInfo>,
        rolling: bool,
        report: &mut ReconcileReport,
    ) -> Result<(), BoxManagerError> {
        match (row.state, pod) {
            (ManagedBoxState::Creating, _) if rolling => Ok(()),
            (ManagedBoxState::Requested | ManagedBoxState::Creating, pod) => {
                self.fail_start(row, pod, Why::CreateInterrupted, report)
                    .await
            }
            (ManagedBoxState::Starting, Some(pod)) if pod.phase.is_over() => {
                self.fail_start(row, Some(pod), Why::PodFailed, report)
                    .await
            }
            (ManagedBoxState::Starting, Some(pod)) if age > self.start_bound_secs => {
                self.fail_start(row, Some(pod), Why::StartTimeout, report)
                    .await
            }
            (ManagedBoxState::Starting | ManagedBoxState::Ready, None) => {
                self.lose(row, None, report).await
            }
            (ManagedBoxState::Starting | ManagedBoxState::Ready, Some(pod))
                if pod.phase.is_over() =>
            {
                self.lose(row, Some(pod), report).await
            }
            (ManagedBoxState::Paused | ManagedBoxState::Draining, Some(pod)) => {
                Ok(self.platform.delete_pod(&pod.box_name).await?)
            }
            (ManagedBoxState::Draining, None) => {
                match self
                    .store
                    .retire_revoking(
                        row.id,
                        ManagedBoxState::Gone,
                        Why::Deleted.reason().as_ref(),
                    )
                    .await
                {
                    Ok(_) => {
                        report.gone += 1;
                        self.pod_gone(row.id).await?;
                    }
                    Err(ManagedBoxError::BadTransition) => {}
                    Err(e) => return Err(e.into()),
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn lose(
        &self,
        row: &ManagedBox,
        pod: Option<&PodInfo>,
        report: &mut ReconcileReport,
    ) -> Result<(), BoxManagerError> {
        match self
            .store
            .retire_revoking(
                row.id,
                ManagedBoxState::Lost,
                Why::PodMissing.reason().as_ref(),
            )
            .await
        {
            Ok(_) => {}
            Err(ManagedBoxError::BadTransition) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        report.lost += 1;
        self.pod_gone(row.id).await?;
        if let Some(pod) = pod {
            self.platform.delete_pod(&pod.box_name).await?;
        }
        Ok(())
    }

    async fn fail_start(
        &self,
        row: &ManagedBox,
        pod: Option<&PodInfo>,
        why: Why,
        report: &mut ReconcileReport,
    ) -> Result<(), BoxManagerError> {
        match self
            .store
            .set_state(row.id, ManagedBoxState::FailedStart, why.reason().as_ref())
            .await
        {
            Ok(_) => {}
            Err(ManagedBoxError::BadTransition) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        report.failed_start += 1;
        self.pod_gone(row.id).await?;
        if let Some(pod) = pod {
            self.platform.delete_pod(&pod.box_name).await?;
        }
        Ok(())
    }

    /// The box configuration this manager builds pods from.
    pub const fn config(&self) -> &BoxesConfig {
        &self.config
    }
}

impl<P: BoxPlatform + 'static> BoxControl for BoxManager<P> {
    fn create_for_user(
        &self,
        owner: OwnerId,
        name: Option<BoxName>,
    ) -> BoxFuture<'_, Result<ManagedBox, BoxManagerError>> {
        Box::pin(Self::create_for_user(self, owner, name))
    }

    fn delete_box(&self, box_id: i64) -> BoxFuture<'_, Result<ManagedBox, BoxManagerError>> {
        Box::pin(Self::delete_box(self, box_id))
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<ManagedBox>, BoxManagerError>> {
        Box::pin(Self::list(self))
    }

    fn image_pending(&self, box_id: i64) -> bool {
        Self::image_pending(self, box_id)
    }
}

/// Runs [`BoxManager::reconcile_once`] every `period` until `stop` turns true.
///
/// The ticker uses delay mode, so a slow pass does not queue passes behind it. A pass that
/// meets [`BoxManagerError::Busy`] is skipped. Any other failure logs a fixed message and the
/// next tick retries. A pass in flight finishes before the task returns, so the advisory lock
/// is always released. `stop` ends the wait for the next tick at once.
pub async fn run_reconciler<P: BoxPlatform>(
    manager: Arc<BoxManager<P>>,
    period: Duration,
    mut stop: watch::Receiver<bool>,
) {
    let mut ticker = interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|halt| *halt) => return,
            _ = ticker.tick() => {}
        }
        match manager.reconcile_once().await {
            Ok(report) if report.is_quiet() => {}
            Ok(report) => tracing::warn!(
                failed_start = report.failed_start,
                paused = report.paused,
                resumed = report.resumed,
                resume_waiting = report.resume_waiting,
                rolled = report.rolled,
                roll_waiting = report.roll_waiting,
                scratch_deleted = report.scratch_deleted,
                home_expired = report.home_expired,
                lost = report.lost,
                gone = report.gone,
                orphans_deleted = report.orphans_deleted,
                errors = report.errors,
                "box reconcile changed state"
            ),
            Err(BoxManagerError::Busy) => tracing::debug!("box reconcile skipped, lock held"),
            Err(e) => tracing::error!(reason = %e, "box reconcile pass failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_and_reasons_are_valid() {
        assert_eq!(BOX_SLOTS, 10);
        assert_eq!(START_BOUND_SECS, 180);
        assert_eq!(RECONCILE_INTERVAL, Duration::from_secs(5));
        let reasons: std::collections::BTreeSet<&str> =
            Why::ALL.iter().map(|w| w.as_str()).collect();
        assert_eq!(reasons.len(), Why::ALL.len());
        for why in Why::ALL {
            assert!(why.reason().is_some(), "{}", why.as_str());
        }
    }

    #[test]
    fn error_text_is_fixed_and_distinct() {
        let all = [
            BoxManagerError::Busy,
            BoxManagerError::AtCapacity,
            BoxManagerError::NoSuchOwner,
            BoxManagerError::OwnerHasLiveBox,
            BoxManagerError::NameTaken,
            BoxManagerError::NoSuchBox,
            BoxManagerError::Platform(PlatformError::Unavailable),
            BoxManagerError::Store(ManagedBoxError::BadTransition),
        ];
        let texts: std::collections::BTreeSet<String> =
            all.iter().map(ToString::to_string).collect();
        assert_eq!(texts.len(), all.len());
        assert_eq!(
            BoxManagerError::Platform(PlatformError::Timeout).to_string(),
            PlatformError::Timeout.reason()
        );
    }
}
