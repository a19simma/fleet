//! The box manager against Postgres and `FakePlatform`: create, delete, the advisory lock, the
//! reconcile pass and cleanup after a failed create. The tests need a Postgres superuser URL in
//! `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::time::Duration;

use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::{Notify, watch};
use tokio::time::{sleep, timeout};

use fleet_server::boxes::platform::fake::Op;
use fleet_server::boxes::{
    BOX_SLOTS, BOXES_LOCK_KEY, BoxId, BoxManager, BoxManagerError, BoxPlatform, BoxSpec,
    BoxesConfig, BoxesSettings, CreatedPod, FakePlatform, ManagedBoxName, OwnerId, PlatformError,
    PodList, PodPhase, PvcState, ReconcileReport, START_BOUND_SECS, VolumeKind, run_reconciler,
};
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::users::{EnrolTtl, Users};
use fleet_server::managed_box::{
    ManagedBox, ManagedBoxError, ManagedBoxState, ManagedBoxes, PodName, PodUid,
};

const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OUTER: Duration = Duration::from_secs(10);

struct Probe {
    inner: Arc<FakePlatform>,
    gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl BoxPlatform for Probe {
    fn ensure_home_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.ensure_home_pvc(spec)
    }

    fn create_pod(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<CreatedPod, PlatformError>> + Send {
        let gate = self.gate.clone();
        let inner = Arc::clone(&self.inner);
        let spec = spec.clone();
        async move {
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            inner.create_pod(&spec).await
        }
    }

    fn delete_pod(
        &self,
        name: &ManagedBoxName,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.delete_pod(name)
    }

    fn delete_home_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.delete_home_pvc(box_id)
    }

    fn list_pods(&self) -> impl Future<Output = Result<PodList, PlatformError>> + Send {
        self.inner.list_pods()
    }

    fn ensure_scratch_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.ensure_scratch_pvc(spec)
    }

    fn delete_scratch_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.delete_scratch_pvc(box_id)
    }

    fn get_pvc_state(
        &self,
        box_id: BoxId,
        kind: VolumeKind,
    ) -> impl Future<Output = Result<PvcState, PlatformError>> + Send {
        self.inner.get_pvc_state(box_id, kind)
    }
}

struct Rig {
    manager: Arc<BoxManager<Probe>>,
    fake: Arc<FakePlatform>,
    store: ManagedBoxes,
    users: Users,
    pool: PgPool,
}

fn config() -> BoxesConfig {
    BoxesConfig::new(BoxesSettings::defaults(format!(
        "registry.example.org/fleet/box@sha256:{HEX}"
    )))
    .unwrap()
}

fn rig_with(pool: PgPool, slots: usize, gate: Option<(Arc<Notify>, Arc<Notify>)>) -> Rig {
    let fake = Arc::new(FakePlatform::new());
    let probe = Probe {
        inner: Arc::clone(&fake),
        gate,
    };
    Rig {
        manager: Arc::new(BoxManager::new(pool.clone(), probe, config()).with_slots(slots)),
        fake,
        store: ManagedBoxes::new(pool.clone()),
        users: Users::new(pool.clone()),
        pool,
    }
}

fn rig(pool: PgPool) -> Rig {
    rig_with(pool, BOX_SLOTS, None)
}

async fn user(rig: &Rig, name: &str) -> OwnerId {
    let id = run(&rig.pool, &AdminCommand::CreateUser(name.into()), "op")
        .await
        .unwrap()
        .user_id;
    OwnerId::new(id).unwrap()
}

async fn state(rig: &Rig, id: i64) -> ManagedBoxState {
    rig.store.get(id).await.unwrap().unwrap().state
}

async fn reason(rig: &Rig, id: i64) -> Option<String> {
    rig.store.get(id).await.unwrap().unwrap().retire_reason
}

async fn stuck_rows(rig: &Rig) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM managed_box WHERE state IN ('requested', 'creating')")
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

async fn active_tokens(rig: &Rig, name: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM box_tokens WHERE box_name = $1 AND revoked_at IS NULL")
        .bind(name)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

async fn token_audit(rig: &Rig, name: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT action FROM box_token_audit WHERE box_name = $1 ORDER BY id")
        .bind(name)
        .fetch_all(&rig.pool)
        .await
        .unwrap()
}

async fn backdate(rig: &Rig, id: i64, seconds: i32) {
    sqlx::query(
        "UPDATE managed_box SET created_at = now() - make_interval(secs => $2), \
         starting_at = now() - make_interval(secs => $2) WHERE id = $1",
    )
    .bind(id)
    .bind(f64::from(seconds))
    .execute(&rig.pool)
    .await
    .unwrap();
}

async fn ready(rig: &Rig, owner: OwnerId) -> ManagedBox {
    let created = rig.manager.create_for_user(owner, None).await.unwrap();
    rig.users
        .enrol_box(
            &PodName::new(created.pod_name.as_deref().unwrap()).unwrap(),
            &PodUid::new(created.pod_uid.as_deref().unwrap()).unwrap(),
            None,
            EnrolTtl::default(),
        )
        .await
        .unwrap();
    let row = rig.store.get(created.id).await.unwrap().unwrap();
    assert_eq!(row.state, ManagedBoxState::Ready);
    assert_eq!(active_tokens(rig, row.name.as_str()).await, 1);
    row
}

fn pod_name(row: &ManagedBox) -> ManagedBoxName {
    ManagedBoxName::new(row.name.as_str()).unwrap()
}

fn bid(row: &ManagedBox) -> BoxId {
    BoxId::new(row.id).unwrap()
}

fn spec_for(name: &str, box_id: i64, owner: i64) -> BoxSpec {
    BoxSpec::new(name, box_id, owner).unwrap()
}

#[sqlx::test]
async fn create_makes_the_pvc_the_pod_and_records_it(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = rig.manager.create_for_user(alice, None).await.unwrap();
    assert_eq!(row.state, ManagedBoxState::Starting);
    assert_eq!(row.owner_user_id, alice.get());
    assert_eq!(row.pod_name.as_deref(), Some(row.name.as_str()));
    assert!(row.pod_uid.as_deref().is_some_and(|uid| !uid.is_empty()));
    assert_eq!(rig.fake.pod_names(), [row.name.as_str().to_owned()]);
    assert!(rig.fake.has_home_pvc(bid(&row)));
    assert_eq!(
        rig.fake.calls(),
        [Op::ListPods, Op::EnsureHomePvc, Op::CreatePod]
    );
    assert_eq!(rig.store.get(row.id).await.unwrap().unwrap(), row);
}

#[sqlx::test]
async fn a_user_at_the_cap_gets_a_distinct_error_and_no_extra_pod(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    for _ in 0..3 {
        rig.manager.create_for_user(alice, None).await.unwrap();
    }
    let again = rig.manager.create_for_user(alice, None).await;
    assert!(
        matches!(again, Err(BoxManagerError::OwnerHasLiveBox)),
        "{again:?}"
    );
    assert_eq!(rig.fake.pod_names().len(), 3);
    assert_eq!(stuck_rows(&rig).await, 0);
}

#[sqlx::test]
async fn an_unknown_owner_is_refused_before_the_platform_is_changed(pool: PgPool) {
    let rig = rig(pool);
    let missing = OwnerId::new(987_654).unwrap();
    let result = rig.manager.create_for_user(missing, None).await;
    assert!(
        matches!(result, Err(BoxManagerError::NoSuchOwner)),
        "{result:?}"
    );
    assert_eq!(rig.fake.calls(), [Op::ListPods]);
    assert_eq!(rig.store.count_live().await.unwrap(), 0);
}

#[sqlx::test]
async fn the_slot_cap_refuses_before_any_row_or_platform_call(pool: PgPool) {
    let rig = rig_with(pool, 1, None);
    let alice = user(&rig, "alice").await;
    let bob = user(&rig, "bob").await;
    let first = rig.manager.create_for_user(alice, None).await.unwrap();
    let calls = rig.fake.calls().len();
    let refused = rig.manager.create_for_user(bob, None).await;
    assert!(
        matches!(refused, Err(BoxManagerError::AtCapacity)),
        "{refused:?}"
    );
    assert_eq!(rig.fake.calls().len(), calls + 1);
    assert_eq!(rig.store.list_for_owner(bob.get()).await.unwrap(), []);
    rig.manager.delete_box(first.id).await.unwrap();
    rig.manager.create_for_user(bob, None).await.unwrap();
}

#[sqlx::test]
async fn a_failing_pvc_marks_failed_start_and_frees_the_owner(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    rig.fake
        .inject_error(Op::EnsureHomePvc, PlatformError::Unavailable);
    let failed = rig.manager.create_for_user(alice, None).await;
    assert!(
        matches!(
            failed,
            Err(BoxManagerError::Platform(PlatformError::Unavailable))
        ),
        "{failed:?}"
    );
    let rows = rig.store.list_for_owner(alice.get()).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, ManagedBoxState::FailedStart);
    assert_eq!(rows[0].retire_reason.as_deref(), Some("create_failed"));
    assert_eq!(rig.fake.pod_names(), Vec::<String>::new());
    assert_eq!(stuck_rows(&rig).await, 0);
    rig.manager.create_for_user(alice, None).await.unwrap();
}

#[sqlx::test]
async fn a_failing_pod_create_after_the_pvc_cleans_up_and_keeps_the_pvc(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    rig.fake
        .inject_error(Op::CreatePod, PlatformError::Rejected);
    let failed = rig.manager.create_for_user(alice, None).await;
    assert!(
        matches!(
            failed,
            Err(BoxManagerError::Platform(PlatformError::Rejected))
        ),
        "{failed:?}"
    );
    let rows = rig.store.list_for_owner(alice.get()).await.unwrap();
    assert_eq!(rows[0].state, ManagedBoxState::FailedStart);
    assert_eq!(rows[0].retire_reason.as_deref(), Some("create_failed"));
    assert!(rig.fake.has_home_pvc(bid(&rows[0])));
    assert_eq!(
        rig.fake.calls(),
        [
            Op::ListPods,
            Op::EnsureHomePvc,
            Op::CreatePod,
            Op::DeletePod
        ]
    );
    assert_eq!(stuck_rows(&rig).await, 0);
    assert_eq!(rig.fake.pod_names(), Vec::<String>::new());
}

#[sqlx::test]
async fn a_failing_record_after_the_pod_exists_deletes_the_pod(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let bob = user(&rig, "bob").await;
    let squatter = rig.store.create(bob.get(), None).await.unwrap();
    rig.store
        .record_pod(
            squatter.id,
            &PodName::new("elsewhere").unwrap(),
            &PodUid::new("fake-uid-1").unwrap(),
        )
        .await
        .unwrap();
    let failed = rig.manager.create_for_user(alice, None).await;
    assert!(
        matches!(
            failed,
            Err(BoxManagerError::Store(ManagedBoxError::PodUidTaken))
        ),
        "{failed:?}"
    );
    assert_eq!(rig.fake.pod_names(), Vec::<String>::new());
    assert_eq!(rig.fake.calls().last(), Some(&Op::DeletePod));
    let rows = rig.store.list_for_owner(alice.get()).await.unwrap();
    assert_eq!(rows[0].state, ManagedBoxState::FailedStart);
    assert_eq!(rows[0].retire_reason.as_deref(), Some("pod_record_failed"));
    assert_eq!(stuck_rows(&rig).await, 0);
}

#[sqlx::test]
async fn a_failed_cleanup_delete_still_returns_the_original_cause(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    rig.fake.inject_error(Op::CreatePod, PlatformError::Timeout);
    rig.fake
        .inject_error(Op::DeletePod, PlatformError::Unavailable);
    let failed = rig.manager.create_for_user(alice, None).await;
    assert!(
        matches!(
            failed,
            Err(BoxManagerError::Platform(PlatformError::Timeout))
        ),
        "{failed:?}"
    );
    let rows = rig.store.list_for_owner(alice.get()).await.unwrap();
    assert_eq!(rows[0].state, ManagedBoxState::FailedStart);
}

#[sqlx::test]
async fn delete_drains_deletes_the_pod_revokes_tokens_and_keeps_the_pvc(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, alice).await;
    let gone = rig.manager.delete_box(row.id).await.unwrap();
    assert_eq!(gone.state, ManagedBoxState::Gone);
    assert_eq!(gone.retire_reason.as_deref(), Some("deleted"));
    assert_eq!(rig.fake.pod_names(), Vec::<String>::new());
    assert!(rig.fake.has_home_pvc(bid(&row)));
    assert!(!rig.fake.calls().contains(&Op::DeleteHomePvc));
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 0);
    assert_eq!(
        token_audit(&rig, row.name.as_str()).await,
        ["issue", "revoke"]
    );
    assert_eq!(
        rig.store.live_for_owner(alice.get()).await.unwrap(),
        Vec::new()
    );
}

#[sqlx::test]
async fn delete_is_idempotent_and_survives_a_missing_pod(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, alice).await;
    rig.fake.delete_pod(&pod_name(&row)).await.unwrap();
    let first = rig.manager.delete_box(row.id).await.unwrap();
    assert_eq!(first.state, ManagedBoxState::Gone);
    let second = rig.manager.delete_box(row.id).await.unwrap();
    assert_eq!(second.state, ManagedBoxState::Gone);
    assert_eq!(
        token_audit(&rig, row.name.as_str()).await,
        ["issue", "revoke"]
    );
}

#[sqlx::test]
async fn delete_of_an_unknown_box_is_no_such_box(pool: PgPool) {
    let rig = rig(pool);
    let result = rig.manager.delete_box(424_242).await;
    assert!(
        matches!(result, Err(BoxManagerError::NoSuchBox)),
        "{result:?}"
    );
}

#[sqlx::test]
async fn a_failed_pod_delete_leaves_draining_with_tokens_and_a_repeat_finishes(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, alice).await;
    rig.fake
        .inject_error(Op::DeletePod, PlatformError::Unavailable);
    let failed = rig.manager.delete_box(row.id).await;
    assert!(
        matches!(
            failed,
            Err(BoxManagerError::Platform(PlatformError::Unavailable))
        ),
        "{failed:?}"
    );
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Draining);
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 1);
    let done = rig.manager.delete_box(row.id).await.unwrap();
    assert_eq!(done.state, ManagedBoxState::Gone);
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 0);
}

#[sqlx::test]
async fn delete_of_a_lost_box_still_revokes_its_token(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, alice).await;
    rig.store
        .set_state(row.id, ManagedBoxState::Lost, None)
        .await
        .unwrap();
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 1);
    let done = rig.manager.delete_box(row.id).await.unwrap();
    assert_eq!(done.state, ManagedBoxState::Lost);
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 0);
}

#[sqlx::test]
async fn delete_of_a_requested_row_goes_straight_to_gone(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = rig.store.create(alice.get(), None).await.unwrap();
    let done = rig.manager.delete_box(row.id).await.unwrap();
    assert_eq!(done.state, ManagedBoxState::Gone);
    assert_eq!(done.retire_reason.as_deref(), Some("deleted"));
}

async fn hold_lock(pool: &PgPool) -> Transaction<'static, Postgres> {
    let mut tx = pool.begin().await.unwrap();
    let held: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(BOXES_LOCK_KEY)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert!(held);
    tx
}

#[sqlx::test]
async fn every_operation_is_busy_while_the_lock_is_held_elsewhere(pool: PgPool) {
    let rig = rig(pool.clone());
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, user(&rig, "bob").await).await;
    let tx = hold_lock(&pool).await;
    assert!(matches!(
        rig.manager.create_for_user(alice, None).await,
        Err(BoxManagerError::Busy)
    ));
    assert!(matches!(
        rig.manager.delete_box(row.id).await,
        Err(BoxManagerError::Busy)
    ));
    assert!(matches!(
        rig.manager.reconcile_once().await,
        Err(BoxManagerError::Busy)
    ));
    assert_eq!(rig.store.list_for_owner(alice.get()).await.unwrap(), []);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    tx.commit().await.unwrap();
    rig.manager.create_for_user(alice, None).await.unwrap();
    rig.manager.delete_box(row.id).await.unwrap();
    rig.manager.reconcile_once().await.unwrap();
}

#[sqlx::test]
async fn a_second_call_during_a_running_create_is_busy_and_the_lock_is_released_after(
    pool: PgPool,
) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let rig = rig_with(
        pool,
        BOX_SLOTS,
        Some((Arc::clone(&entered), Arc::clone(&release))),
    );
    let alice = user(&rig, "alice").await;
    let bob = user(&rig, "bob").await;
    let first = {
        let manager = Arc::clone(&rig.manager);
        tokio::spawn(async move { manager.create_for_user(alice, None).await })
    };
    timeout(OUTER, entered.notified()).await.unwrap();
    assert!(matches!(
        rig.manager.create_for_user(bob, None).await,
        Err(BoxManagerError::Busy)
    ));
    assert!(matches!(
        rig.manager.reconcile_once().await,
        Err(BoxManagerError::Busy)
    ));
    release.notify_one();
    let created = timeout(OUTER, first).await.unwrap().unwrap().unwrap();
    assert_eq!(created.state, ManagedBoxState::Starting);
    assert_eq!(rig.store.list_for_owner(bob.get()).await.unwrap(), []);
    let after = tokio::spawn({
        let manager = Arc::clone(&rig.manager);
        async move { manager.create_for_user(bob, None).await }
    });
    timeout(OUTER, entered.notified()).await.unwrap();
    release.notify_one();
    timeout(OUTER, after).await.unwrap().unwrap().unwrap();
}

#[sqlx::test]
async fn reconcile_fails_a_starting_box_past_the_bound_and_spares_a_fresh_one(pool: PgPool) {
    let rig = rig(pool);
    let slow = rig
        .manager
        .create_for_user(user(&rig, "alice").await, None)
        .await
        .unwrap();
    let fresh = rig
        .manager
        .create_for_user(user(&rig, "bob").await, None)
        .await
        .unwrap();
    backdate(&rig, slow.id, i32::try_from(START_BOUND_SECS).unwrap() + 30).await;
    backdate(&rig, fresh.id, 10).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            failed_start: 1,
            ..ReconcileReport::default()
        }
    );
    assert_eq!(state(&rig, slow.id).await, ManagedBoxState::FailedStart);
    assert_eq!(
        reason(&rig, slow.id).await.as_deref(),
        Some("start_timeout")
    );
    assert_eq!(state(&rig, fresh.id).await, ManagedBoxState::Starting);
    assert_eq!(rig.fake.pod_names(), [fresh.name.as_str().to_owned()]);
}

#[sqlx::test]
async fn reconcile_leaves_a_box_that_enrolled_and_runs_quiet(pool: PgPool) {
    let rig = rig(pool);
    let row = ready(&rig, user(&rig, "alice").await).await;
    backdate(&rig, row.id, 100_000).await;
    rig.fake.set_phase(row.name.as_str(), PodPhase::Running);
    let report = rig.manager.reconcile_once().await.unwrap();
    assert!(report.is_quiet(), "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 1);
    assert_eq!(rig.fake.pod_names().len(), 1);
}

#[sqlx::test]
async fn reconcile_leaves_rows_alone_while_a_labelled_pod_was_skipped(pool: PgPool) {
    let rig = rig(pool);
    let row = ready(&rig, user(&rig, "alice").await).await;
    rig.fake.delete_pod(&pod_name(&row)).await.unwrap();
    rig.fake.set_skipped(1);
    let report = rig.manager.reconcile_once().await.unwrap();
    assert!(report.is_quiet(), "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 1);
}

#[sqlx::test]
async fn reconcile_marks_lost_when_the_pod_vanished_and_revokes_tokens(pool: PgPool) {
    let rig = rig(pool);
    let enrolled = ready(&rig, user(&rig, "alice").await).await;
    let waiting = rig
        .manager
        .create_for_user(user(&rig, "bob").await, None)
        .await
        .unwrap();
    rig.fake.delete_pod(&pod_name(&enrolled)).await.unwrap();
    rig.fake.delete_pod(&pod_name(&waiting)).await.unwrap();
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            lost: 2,
            ..ReconcileReport::default()
        }
    );
    assert_eq!(state(&rig, enrolled.id).await, ManagedBoxState::Lost);
    assert_eq!(state(&rig, waiting.id).await, ManagedBoxState::Lost);
    assert_eq!(
        reason(&rig, enrolled.id).await.as_deref(),
        Some("pod_missing")
    );
    assert_eq!(active_tokens(&rig, enrolled.name.as_str()).await, 0);
    assert_eq!(
        token_audit(&rig, enrolled.name.as_str()).await,
        ["issue", "revoke"]
    );
}

#[sqlx::test]
async fn reconcile_deletes_labelled_pods_with_no_live_row(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    rig.fake
        .create_pod(&spec_for("sbx-99999", 99, 7))
        .await
        .unwrap();
    let retired = rig.manager.create_for_user(alice, None).await.unwrap();
    rig.manager.delete_box(retired.id).await.unwrap();
    rig.fake
        .create_pod(&pod_spec(&retired, alice))
        .await
        .unwrap();
    assert_eq!(rig.fake.pod_names().len(), 2);
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            orphans_deleted: 2,
            ..ReconcileReport::default()
        }
    );
    assert_eq!(rig.fake.pod_names(), Vec::<String>::new());
}

fn pod_spec(row: &ManagedBox, owner: OwnerId) -> BoxSpec {
    spec_for(row.name.as_str(), row.id, owner.get())
}

#[sqlx::test]
async fn reconcile_fails_interrupted_creates_and_deletes_their_pods(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let bob = user(&rig, "bob").await;
    let requested = rig.store.create(alice.get(), None).await.unwrap();
    let creating = rig.store.create(bob.get(), None).await.unwrap();
    rig.store
        .set_state(creating.id, ManagedBoxState::Creating, None)
        .await
        .unwrap();
    rig.fake
        .create_pod(&pod_spec(&creating, bob))
        .await
        .unwrap();
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            failed_start: 2,
            ..ReconcileReport::default()
        }
    );
    for row in [&requested, &creating] {
        assert_eq!(state(&rig, row.id).await, ManagedBoxState::FailedStart);
        assert_eq!(
            reason(&rig, row.id).await.as_deref(),
            Some("create_interrupted")
        );
    }
    assert_eq!(rig.fake.pod_names(), Vec::<String>::new());
}

#[sqlx::test]
async fn reconcile_finishes_a_draining_box_whose_pod_is_gone_and_spares_one_with_a_pod(
    pool: PgPool,
) {
    let rig = rig(pool);
    let a = rig
        .manager
        .create_for_user(user(&rig, "alice").await, None)
        .await
        .unwrap();
    let b = rig
        .manager
        .create_for_user(user(&rig, "bob").await, None)
        .await
        .unwrap();
    for row in [&a, &b] {
        rig.store
            .set_state(row.id, ManagedBoxState::Draining, None)
            .await
            .unwrap();
    }
    rig.fake.delete_pod(&pod_name(&a)).await.unwrap();
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            gone: 1,
            ..ReconcileReport::default()
        }
    );
    assert_eq!(state(&rig, a.id).await, ManagedBoxState::Gone);
    assert_eq!(state(&rig, b.id).await, ManagedBoxState::Draining);
    assert_eq!(rig.fake.pod_names().len(), 0);
}

#[sqlx::test]
async fn reconcile_retries_the_pod_delete_of_a_draining_box_then_finishes_it(pool: PgPool) {
    let rig = rig(pool);
    let row = ready(&rig, user(&rig, "alice").await).await;
    rig.fake
        .inject_error(Op::DeletePod, PlatformError::Unavailable);
    assert!(rig.manager.delete_box(row.id).await.is_err());
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Draining);
    assert_eq!(rig.fake.pod_names().len(), 1);
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(rig.fake.pod_names().len(), 0);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Draining);
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.gone, 1);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Gone);
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 0);
}

#[sqlx::test]
async fn reconcile_treats_a_failed_or_succeeded_pod_as_gone(pool: PgPool) {
    let rig = rig(pool);
    let enrolled = ready(&rig, user(&rig, "alice").await).await;
    let waiting = rig
        .manager
        .create_for_user(user(&rig, "bob").await, None)
        .await
        .unwrap();
    assert!(rig.fake.set_phase(enrolled.name.as_str(), PodPhase::Failed));
    assert!(
        rig.fake
            .set_phase(waiting.name.as_str(), PodPhase::Succeeded)
    );
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        report,
        ReconcileReport {
            lost: 1,
            failed_start: 1,
            ..ReconcileReport::default()
        }
    );
    assert_eq!(state(&rig, enrolled.id).await, ManagedBoxState::Lost);
    assert_eq!(state(&rig, waiting.id).await, ManagedBoxState::FailedStart);
    assert_eq!(active_tokens(&rig, enrolled.name.as_str()).await, 0);
    assert_eq!(rig.fake.pod_names(), Vec::<String>::new());
    let owner = user(&rig, "carol").await;
    assert!(rig.manager.create_for_user(owner, None).await.is_ok());
}

#[sqlx::test]
async fn a_failed_state_move_leaves_the_tokens_of_a_lost_box_untouched(pool: PgPool) {
    let rig = rig(pool);
    let row = ready(&rig, user(&rig, "alice").await).await;
    rig.fake.delete_pod(&pod_name(&row)).await.unwrap();
    sqlx::query(
        "CREATE FUNCTION block_lost() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'blocked'; END $$",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER block_lost BEFORE UPDATE ON managed_box FOR EACH ROW \
         WHEN (NEW.state = 'lost') EXECUTE FUNCTION block_lost()",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.errors, 1);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    assert_eq!(active_tokens(&rig, row.name.as_str()).await, 1);
}

#[sqlx::test]
async fn pods_the_rows_do_not_cover_still_take_a_slot(pool: PgPool) {
    let rig = rig_with(pool, 1, None);
    rig.fake
        .create_pod(&spec_for("sbx-99999", 99, 7))
        .await
        .unwrap();
    let alice = user(&rig, "alice").await;
    let refused = rig.manager.create_for_user(alice, None).await;
    assert!(
        matches!(refused, Err(BoxManagerError::AtCapacity)),
        "{refused:?}"
    );
    assert_eq!(
        rig.store.list_for_owner(alice.get()).await.unwrap().len(),
        0
    );
    rig.fake.set_phase("sbx-99999", PodPhase::Succeeded);
    assert!(rig.manager.create_for_user(alice, None).await.is_ok());
}

#[sqlx::test]
async fn reconcile_changes_nothing_when_the_pods_cannot_be_listed(pool: PgPool) {
    let rig = rig(pool);
    let row = rig
        .manager
        .create_for_user(user(&rig, "alice").await, None)
        .await
        .unwrap();
    rig.fake.delete_pod(&pod_name(&row)).await.unwrap();
    rig.fake
        .inject_error(Op::ListPods, PlatformError::Unavailable);
    let failed = rig.manager.reconcile_once().await;
    assert!(
        matches!(
            failed,
            Err(BoxManagerError::Platform(PlatformError::Unavailable))
        ),
        "{failed:?}"
    );
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Lost);
}

#[sqlx::test]
async fn a_failed_pod_delete_is_counted_and_retried_next_pass(pool: PgPool) {
    let rig = rig(pool);
    let slow = rig
        .manager
        .create_for_user(user(&rig, "alice").await, None)
        .await
        .unwrap();
    backdate(&rig, slow.id, i32::try_from(START_BOUND_SECS).unwrap() + 30).await;
    rig.fake
        .inject_error(Op::DeletePod, PlatformError::Unavailable);
    let first = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(first.failed_start, 1);
    assert_eq!(first.errors, 1);
    assert_eq!(rig.fake.pod_names().len(), 1);
    let second = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        second,
        ReconcileReport {
            orphans_deleted: 1,
            ..ReconcileReport::default()
        }
    );
    assert_eq!(rig.fake.pod_names(), Vec::<String>::new());
}

#[sqlx::test]
async fn a_failed_orphan_delete_does_not_stop_the_other_work(pool: PgPool) {
    let rig = rig(pool);
    let waiting = rig
        .manager
        .create_for_user(user(&rig, "alice").await, None)
        .await
        .unwrap();
    rig.fake
        .create_pod(&spec_for("sbx-99998", 98, 3))
        .await
        .unwrap();
    rig.fake.delete_pod(&pod_name(&waiting)).await.unwrap();
    rig.fake
        .inject_error(Op::DeletePod, PlatformError::Unavailable);
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.lost, 1);
    assert_eq!(report.errors, 1);
    assert_eq!(report.orphans_deleted, 0);
}

#[sqlx::test]
async fn the_reconciler_runs_passes_and_stops_on_the_shutdown_flag(pool: PgPool) {
    let rig = rig(pool);
    rig.fake
        .create_pod(&spec_for("sbx-99997", 97, 3))
        .await
        .unwrap();
    let (stop_tx, stop_rx) = watch::channel(false);
    let task = tokio::spawn(run_reconciler(
        Arc::clone(&rig.manager),
        Duration::from_millis(20),
        stop_rx,
    ));
    timeout(OUTER, async {
        while !rig.fake.pod_names().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop_tx.send_replace(true);
    timeout(OUTER, task).await.unwrap().unwrap();
    let calls = rig.fake.calls().len();
    sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.fake.calls().len(), calls);
}

#[sqlx::test]
async fn the_reconciler_stops_at_once_while_its_next_tick_is_pending(pool: PgPool) {
    let rig = rig(pool);
    let (stop_tx, stop_rx) = watch::channel(false);
    let task = tokio::spawn(run_reconciler(
        Arc::clone(&rig.manager),
        Duration::from_secs(3600),
        stop_rx,
    ));
    timeout(OUTER, async {
        while !rig.fake.calls().contains(&Op::ListPods) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop_tx.send_replace(true);
    timeout(OUTER, task).await.unwrap().unwrap();
    assert_eq!(
        rig.fake
            .calls()
            .iter()
            .filter(|op| **op == Op::ListPods)
            .count(),
        1
    );
}

#[sqlx::test]
async fn the_reconciler_does_not_start_when_stop_is_already_set(pool: PgPool) {
    let rig = rig(pool);
    let (_stop_tx, stop_rx) = watch::channel(true);
    timeout(
        OUTER,
        run_reconciler(Arc::clone(&rig.manager), Duration::from_millis(10), stop_rx),
    )
    .await
    .unwrap();
    assert_eq!(rig.fake.calls(), []);
}

#[sqlx::test]
async fn a_pod_clash_on_create_does_not_delete_the_other_pod(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    rig.fake
        .inject_error(Op::CreatePod, PlatformError::AlreadyExists);
    let failed = rig.manager.create_for_user(alice, None).await;
    assert!(
        matches!(
            failed,
            Err(BoxManagerError::Platform(PlatformError::AlreadyExists))
        ),
        "{failed:?}"
    );
    assert_eq!(
        rig.fake.calls(),
        [Op::ListPods, Op::EnsureHomePvc, Op::CreatePod]
    );
    let rows = rig.store.list_for_owner(alice.get()).await.unwrap();
    assert_eq!(rows[0].state, ManagedBoxState::FailedStart);
}
