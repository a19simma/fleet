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
//! [`BoxManagerError`] holds fixed reasons only. No client value reaches its `Display`.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};

use super::config::BoxesConfig;
use super::platform::{BoxPlatform, CreatedPod, PlatformError, PodInfo};
use super::spec::{BoxSpec, ManagedBoxName, OwnerId};
use crate::managed_box::{
    ManagedBox, ManagedBoxError, ManagedBoxState, ManagedBoxes, PodName, PodUid, RetireReason,
};

/// Box slots: the most live Managed Boxes at once. The `ResourceQuota` `pods: 10` in
/// `deploy/boxes/` matches it (ADR-0088, ADR-0091).
pub const BOX_SLOTS: usize = 10;

/// The Postgres advisory lock key every create, delete and reconcile pass takes.
pub const BOXES_LOCK_KEY: i64 = 0x666c_6565_7442_6f78;

/// How long a box may stay `starting` before the reconciler gives up on it, in seconds.
pub const START_BOUND_SECS: i64 = 180;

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
    /// The owner already has a live box.
    OwnerHasLiveBox,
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
            Self::OwnerHasLiveBox => "the user already has a managed box",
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
}

impl Why {
    #[cfg(test)]
    const ALL: [Self; 7] = [
        Self::CreateFailed,
        Self::PodRecordFailed,
        Self::CreateInterrupted,
        Self::StartTimeout,
        Self::PodMissing,
        Self::PodFailed,
        Self::Deleted,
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
    /// Rows moved to `lost` because their pod vanished.
    pub lost: u32,
    /// `draining` rows moved to `gone` because their pod vanished.
    pub gone: u32,
    /// Labelled pods with no live row that the pass deleted.
    pub orphans_deleted: u32,
    /// Items the pass could not finish. The next pass retries them.
    pub errors: u32,
}

impl ReconcileReport {
    /// Whether the pass changed nothing and met no error.
    pub const fn is_quiet(&self) -> bool {
        self.failed_start == 0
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
    fn create_for_user(&self, owner: OwnerId)
    -> BoxFuture<'_, Result<ManagedBox, BoxManagerError>>;

    /// See [`BoxManager::delete_box`].
    fn delete_box(&self, box_id: i64) -> BoxFuture<'_, Result<ManagedBox, BoxManagerError>>;

    /// See [`BoxManager::list`].
    fn list(&self) -> BoxFuture<'_, Result<Vec<ManagedBox>, BoxManagerError>>;
}

/// Creates, deletes and reconciles Managed Boxes.
pub struct BoxManager<P> {
    pool: PgPool,
    store: ManagedBoxes,
    platform: P,
    config: BoxesConfig,
    slots: usize,
    start_bound_secs: i64,
}

impl<P: BoxPlatform> BoxManager<P> {
    /// A manager with [`BOX_SLOTS`] slots and [`START_BOUND_SECS`].
    pub fn new(pool: PgPool, platform: P, config: BoxesConfig) -> Self {
        Self {
            store: ManagedBoxes::new(pool.clone()),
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

    /// Creates the owner's box: a `requested` row, the home PVC, the pod, then `starting`
    /// with the pod name and UID recorded. The one-live-box rule is checked first, then the slot
    /// cap, so an owner with a box on a full node learns of the box. The unique index
    /// `managed_box_one_live_per_owner` stays the guard under a race. A failure after the row exists moves it to `failed_start`, deletes the pod when
    /// one may exist and returns the cause, so no row stays `requested` or `creating`.
    ///
    /// # Errors
    ///
    /// Returns [`BoxManagerError::Busy`], [`BoxManagerError::AtCapacity`],
    /// [`BoxManagerError::NoSuchOwner`], [`BoxManagerError::OwnerHasLiveBox`],
    /// [`BoxManagerError::Platform`] and [`BoxManagerError::Store`].
    pub async fn create_for_user(&self, owner: OwnerId) -> Result<ManagedBox, BoxManagerError> {
        let lock = self.lock().await?;
        let result = self.create_locked(owner).await;
        Self::release(lock).await;
        result
    }

    async fn create_locked(&self, owner: OwnerId) -> Result<ManagedBox, BoxManagerError> {
        if self.store.live_for_owner(owner.get()).await?.is_some() {
            return Err(BoxManagerError::OwnerHasLiveBox);
        }
        let rows = usize::try_from(self.store.count_live().await?).unwrap_or(usize::MAX);
        let listed = self.platform.list_pods().await?;
        let pods = listed.iter().filter(|pod| !pod.phase.is_over()).count();
        let pods = pods.saturating_add(usize::try_from(listed.skipped).unwrap_or(usize::MAX));
        if rows.max(pods) >= self.slots {
            return Err(BoxManagerError::AtCapacity);
        }
        let row = self.store.create(owner.get()).await?;
        let Ok(spec) = BoxSpec::new(row.name.as_str(), owner.get()) else {
            self.abandon(&row, None, Why::CreateFailed).await;
            return Err(BoxManagerError::Store(ManagedBoxError::BadTransition));
        };
        if let Err(e) = self.platform.ensure_home_pvc(&spec).await {
            self.abandon(&row, None, Why::CreateFailed).await;
            return Err(e.into());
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
                self.abandon(&row, Some(spec.box_name()), Why::CreateFailed)
                    .await;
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
        Ok(self
            .store
            .retire_revoking(
                row.id,
                ManagedBoxState::Gone,
                Why::Deleted.reason().as_ref(),
            )
            .await?)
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
        let mut report = ReconcileReport::default();
        for (row, age) in &rows {
            let pod = by_name.get(row.name.as_str()).copied();
            if let Err(e) = self.reconcile_row(row, *age, pod, &mut report).await {
                report.errors += 1;
                tracing::warn!(box_id = row.id, reason = %e, "box reconcile step failed");
            }
        }
        let live: std::collections::HashSet<&str> =
            rows.iter().map(|(r, _)| r.name.as_str()).collect();
        for pod in pods.iter().filter(|p| !live.contains(p.box_name.as_str())) {
            match self.platform.delete_pod(&pod.box_name).await {
                Ok(()) => report.orphans_deleted += 1,
                Err(e) => {
                    report.errors += 1;
                    tracing::warn!(reason = %e, "orphan box pod not deleted");
                }
            }
        }
        Ok(report)
    }

    async fn reconcile_row(
        &self,
        row: &ManagedBox,
        age: i64,
        pod: Option<&PodInfo>,
        report: &mut ReconcileReport,
    ) -> Result<(), BoxManagerError> {
        match (row.state, pod) {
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
            (ManagedBoxState::Draining, Some(pod)) => {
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
                    Ok(_) => report.gone += 1,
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
    ) -> BoxFuture<'_, Result<ManagedBox, BoxManagerError>> {
        Box::pin(Self::create_for_user(self, owner))
    }

    fn delete_box(&self, box_id: i64) -> BoxFuture<'_, Result<ManagedBox, BoxManagerError>> {
        Box::pin(Self::delete_box(self, box_id))
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<ManagedBox>, BoxManagerError>> {
        Box::pin(Self::list(self))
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
