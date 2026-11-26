//! The box lifecycle passes of the manager (ADR-0111): pause, resume and the scratch and home
//! expiry, against Postgres and `FakePlatform`. They need a Postgres superuser URL in
//! `DATABASE_URL`. Timer tests move stored timestamps with SQL, since the server reads the
//! Postgres clock.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::time::Duration;

use fleet_core::BoxName;
use fleet_server::box_volume::BoxVolumes;
use fleet_server::boxes::lifecycle::HOME_EXPIRED_REASON;
use fleet_server::boxes::platform::fake::Op;
use fleet_server::boxes::{
    BoxId, BoxManager, BoxManagerError, BoxPlatform, BoxSpec, BoxesConfig, BoxesSettings,
    CreatedPod, FakePlatform, ManagedBoxName, OwnerId, PlatformError, PodList, PodPhase, PvcState,
    VolumeKind,
};
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::users::{EnrolTtl, Users};
use fleet_server::managed_box::{ManagedBox, ManagedBoxState, ManagedBoxes, PodName, PodUid};
use fleet_server::store::Store;
use sqlx::PgPool;

const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const SPEC: &str = r#"{"key":"k","question":"Use sqlite or postgres?","why":"w","options":[{"key":"pg","label":"Postgres","detail":"d","consequence":"c"},{"key":"lite","label":"SQLite","detail":"d","consequence":"c"}]}"#;

struct Shared(Arc<FakePlatform>);

impl BoxPlatform for Shared {
    fn ensure_home_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.ensure_home_pvc(spec)
    }

    fn create_pod(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<CreatedPod, PlatformError>> + Send {
        self.0.create_pod(spec)
    }

    fn delete_pod(
        &self,
        name: &ManagedBoxName,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_pod(name)
    }

    fn delete_home_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_home_pvc(box_id)
    }

    fn ensure_scratch_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.ensure_scratch_pvc(spec)
    }

    fn delete_scratch_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_scratch_pvc(box_id)
    }

    fn get_pvc_state(
        &self,
        box_id: BoxId,
        kind: VolumeKind,
    ) -> impl Future<Output = Result<PvcState, PlatformError>> + Send {
        self.0.get_pvc_state(box_id, kind)
    }

    fn list_pods(&self) -> impl Future<Output = Result<PodList, PlatformError>> + Send {
        self.0.list_pods()
    }
}

struct Rig {
    manager: BoxManager<Shared>,
    fake: Arc<FakePlatform>,
    boxes: ManagedBoxes,
    users: Users,
    pool: PgPool,
}

fn config(lifecycle: bool) -> BoxesConfig {
    BoxesConfig::new(BoxesSettings::defaults(format!(
        "registry.example.org/fleet/box@sha256:{HEX}"
    )))
    .unwrap()
    .with_scratch_persistent(lifecycle)
}

fn rig_with(pool: PgPool, lifecycle: bool, slots: usize) -> Rig {
    let fake = Arc::new(FakePlatform::new());
    let manager = BoxManager::new(pool.clone(), Shared(Arc::clone(&fake)), config(lifecycle))
        .with_slots(slots)
        .with_resume_backoff(Duration::from_millis(1), Duration::from_millis(1));
    Rig {
        manager,
        fake,
        boxes: ManagedBoxes::new(pool.clone()),
        users: Users::new(pool.clone()),
        pool,
    }
}

fn rig(pool: PgPool) -> Rig {
    rig_with(pool, true, 10)
}

async fn user(rig: &Rig, name: &str) -> OwnerId {
    let id = run(&rig.pool, &AdminCommand::CreateUser(name.into()), "op")
        .await
        .unwrap()
        .user_id;
    OwnerId::new(id).unwrap()
}

async fn enrol(rig: &Rig, row: &ManagedBox) {
    rig.users
        .enrol_box(
            &PodName::new(row.pod_name.as_deref().unwrap()).unwrap(),
            &PodUid::new(row.pod_uid.as_deref().unwrap()).unwrap(),
            None,
            EnrolTtl::default(),
        )
        .await
        .unwrap();
}

async fn ready(rig: &Rig, owner: OwnerId) -> ManagedBox {
    let created = rig.manager.create_for_user(owner, None).await.unwrap();
    enrol(rig, &created).await;
    let row = rig.boxes.get(created.id).await.unwrap().unwrap();
    assert_eq!(row.state, ManagedBoxState::Ready);
    row
}

async fn state(rig: &Rig, id: i64) -> ManagedBoxState {
    rig.boxes.get(id).await.unwrap().unwrap().state
}

async fn backdate_ready(rig: &Rig, id: i64, secs: i64) {
    sqlx::query("UPDATE managed_box SET ready_at = now() - $2 * interval '1 second' WHERE id = $1")
        .bind(id)
        .bind(secs)
        .execute(&rig.pool)
        .await
        .unwrap();
}

async fn job(rig: &Rig, job_id: &str, owner: OwnerId, box_name: &str, state: &str) {
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, box, attempt, \
         lease_expires_at, user_id) VALUES ($1, 'p', 'r', 'main', 'b', false, $4, $2, 1, \
         CASE WHEN $4 = 'RUNNING' THEN now() + interval '120 seconds' END, $3)",
    )
    .bind(job_id)
    .bind(box_name)
    .bind(owner.get())
    .bind(state)
    .execute(&rig.pool)
    .await
    .unwrap();
}

async fn open_ask(rig: &Rig, job_id: &str, owner: OwnerId) {
    sqlx::query(
        "INSERT INTO ask (ask_id, job_id, attempt, user_id, kind, state, title, expires_at, created_at) \
         VALUES ($1, $2, 1, $3, 'decision', 'open', 't', now() + interval '1 day', \
         now() - interval '2 hours')",
    )
    .bind(format!("ask-{job_id}"))
    .bind(job_id)
    .bind(owner.get())
    .execute(&rig.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO ask_version (ask_id, version, job_id, spec_json, created_at) \
         VALUES ($1, 1, $2, $3, now() - interval '2 hours')",
    )
    .bind(format!("ask-{job_id}"))
    .bind(job_id)
    .bind(SPEC)
    .execute(&rig.pool)
    .await
    .unwrap();
}

async fn ack(rig: &Rig, job_id: &str, age_secs: i64) {
    sqlx::query(
        "UPDATE jobs SET checkpoint_branch = 'fleet-wip/j', checkpoint_sha = $2, \
         claude_session_id = 'sess-1', \
         checkpoint_acked_at = now() - $3 * interval '1 second' WHERE job_id = $1",
    )
    .bind(job_id)
    .bind(SHA)
    .bind(age_secs)
    .execute(&rig.pool)
    .await
    .unwrap();
}

async fn waiting(rig: &Rig, job_id: &str, owner: OwnerId, row: &ManagedBox, ack_age: i64) {
    job(rig, job_id, owner, row.name.as_str(), "RUNNING").await;
    open_ask(rig, job_id, owner).await;
    ack(rig, job_id, ack_age).await;
}

async fn answer(rig: &Rig, job_id: &str) {
    sqlx::query("UPDATE ask SET state = 'answered', answered_at = now() WHERE ask_id = $1")
        .bind(format!("ask-{job_id}"))
        .execute(&rig.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE ask_version SET outcome_json = '{\"outcome\":\"pick\",\"key\":\"pg\",\"note\":\"use 17\"}' \
         WHERE ask_id = $1",
    )
    .bind(format!("ask-{job_id}"))
    .execute(&rig.pool)
    .await
    .unwrap();
}

async fn job_state(rig: &Rig, job_id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM jobs WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

fn bid(row: &ManagedBox) -> BoxId {
    BoxId::new(row.id).unwrap()
}

async fn set_clocks(rig: &Rig, row: &ManagedBox, scratch_secs: i64, home_secs: i64) {
    sqlx::query(
        "UPDATE box_volume SET scratch_expires_at = now() + $2 * interval '1 second', \
         home_expires_at = now() + $3 * interval '1 second' WHERE box_id = $1",
    )
    .bind(row.id)
    .bind(scratch_secs)
    .bind(home_secs)
    .execute(&rig.pool)
    .await
    .unwrap();
}

fn count(rig: &Rig, op: Op) -> usize {
    rig.fake.calls().into_iter().filter(|c| *c == op).count()
}

async fn paused_waiting(rig: &Rig, owner: OwnerId) -> ManagedBox {
    let row = ready(rig, owner).await;
    waiting(rig, "job-1", owner, &row, 11 * 60).await;
    backdate_ready(rig, row.id, 3600).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.paused, 1);
    assert_eq!(state(rig, row.id).await, ManagedBoxState::Paused);
    row
}

#[sqlx::test]
async fn an_acked_ask_pauses_after_ten_minutes_and_an_answer_resumes_on_the_same_scratch(
    pool: PgPool,
) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = paused_waiting(&rig, alice).await;

    assert_eq!(rig.fake.pod_names().len(), 0);
    assert!(rig.fake.has_scratch_pvc(bid(&row)));
    assert!(rig.fake.has_home_pvc(bid(&row)));
    let volume = BoxVolumes::new(rig.pool.clone())
        .get(row.id)
        .await
        .unwrap()
        .unwrap();
    assert!(volume.scratch_expires_at.is_some() && volume.home_expires_at.is_some());
    assert_eq!(job_state(&rig, "job-1").await, "RUNNING");
    let ask_state: String = sqlx::query_scalar("SELECT state FROM ask WHERE job_id = 'job-1'")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(ask_state, "open");
    let tokens: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM box_tokens WHERE box_name = $1 AND revoked_at IS NULL",
    )
    .bind(row.name.as_str())
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(tokens, 0);

    let quiet = rig.manager.reconcile_once().await.unwrap();
    assert!(quiet.is_quiet(), "{quiet:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Paused);

    answer(&rig, "job-1").await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.resumed, 1);
    let resumed = rig.boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(resumed.state, ManagedBoxState::Starting);
    assert_eq!(rig.fake.pod_names(), [row.name.as_str().to_owned()]);
    assert_eq!(job_state(&rig, "job-1").await, "QUEUED");
    let volume = BoxVolumes::new(rig.pool.clone())
        .get(row.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(volume.scratch_expires_at, None);
    assert_eq!(volume.home_expires_at, None);
    assert_eq!(count(&rig, Op::EnsureScratchPvc), 2);
    assert_eq!(count(&rig, Op::DeleteScratchPvc), 0);

    enrol(&rig, &resumed).await;
    let name = BoxName::new(row.name.as_str()).unwrap();
    let claimed = Store::new(rig.pool.clone())
        .claim_job_for(&name, Some(alice.get()))
        .await
        .unwrap()
        .unwrap();
    let resume = claimed.resume.unwrap();
    assert_eq!(resume.checkpoint_branch, "fleet-wip/j");
    assert_eq!(resume.checkpoint_sha, SHA);
    assert_eq!(resume.claude_session_id.as_deref(), Some("sess-1"));
    assert!(!resume.checkpoint_missing);
    assert_eq!(resume.question.as_deref(), Some("Use sqlite or postgres?"));
    assert_eq!(
        resume.answer.as_deref(),
        Some("chose Postgres (pg): use 17")
    );
}

#[sqlx::test]
async fn a_box_that_has_work_or_lacks_a_fresh_ack_never_pauses(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, alice).await;
    backdate_ready(&rig, row.id, 7200).await;
    let name = row.name.as_str();

    job(&rig, "running", alice, name, "RUNNING").await;
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        state(&rig, row.id).await,
        ManagedBoxState::Ready,
        "running job"
    );
    sqlx::query("DELETE FROM jobs")
        .execute(&rig.pool)
        .await
        .unwrap();

    job(&rig, "queued", alice, "", "QUEUED").await;
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        state(&rig, row.id).await,
        ManagedBoxState::Ready,
        "queued job"
    );
    sqlx::query("DELETE FROM jobs")
        .execute(&rig.pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO shell_session (user_id, managed_box_id, target_kind, client_kind, \
         admin_override) VALUES ($1, $2, 'box', 'fleet-cli', false)",
    )
    .bind(alice.get())
    .bind(row.id)
    .execute(&rig.pool)
    .await
    .unwrap();
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        state(&rig, row.id).await,
        ManagedBoxState::Ready,
        "open shell"
    );
    sqlx::query("UPDATE shell_session SET ended_at = now(), end_reason = 'exited'")
        .execute(&rig.pool)
        .await
        .unwrap();

    job(&rig, "ask", alice, name, "RUNNING").await;
    open_ask(&rig, "ask", alice).await;
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready, "no ack");

    ack(&rig, "ask", 7200 + 60).await;
    sqlx::query("UPDATE ask_version SET created_at = now() - interval '1 hour'")
        .execute(&rig.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET checkpoint_acked_at = now() - interval '2 hours'")
        .execute(&rig.pool)
        .await
        .unwrap();
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        state(&rig, row.id).await,
        ManagedBoxState::Ready,
        "ack older than the ask"
    );
    assert_eq!(count(&rig, Op::DeletePod), 0);
}

#[sqlx::test]
async fn the_ask_and_idle_timers_each_hold_until_just_after_their_edge(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, alice).await;

    backdate_ready(&rig, row.id, 15 * 60 - 20).await;
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        state(&rig, row.id).await,
        ManagedBoxState::Ready,
        "idle before"
    );
    backdate_ready(&rig, row.id, 15 * 60 + 20).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.paused, 1);
    assert_eq!(
        state(&rig, row.id).await,
        ManagedBoxState::Paused,
        "idle after"
    );

    let bob = user(&rig, "bob").await;
    let row = ready(&rig, bob).await;
    backdate_ready(&rig, row.id, 7200).await;
    waiting(&rig, "job-b", bob, &row, 10 * 60 - 20).await;
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        state(&rig, row.id).await,
        ManagedBoxState::Ready,
        "ask before"
    );
    ack(&rig, "job-b", 10 * 60 + 20).await;
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(
        state(&rig, row.id).await,
        ManagedBoxState::Paused,
        "ask after"
    );
}

#[sqlx::test]
async fn with_the_flag_off_an_idle_box_stays_and_no_scratch_call_is_made(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, alice).await;
    backdate_ready(&rig, row.id, 7200).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert!(report.is_quiet());
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    assert_eq!(count(&rig, Op::EnsureScratchPvc), 0);
    assert!(
        BoxVolumes::new(rig.pool.clone())
            .get(row.id)
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test]
async fn a_paused_box_holds_no_slot_and_waits_for_one(pool: PgPool) {
    let rig = rig_with(pool, true, 1);
    let alice = user(&rig, "alice").await;
    let bob = user(&rig, "bob").await;
    let row = paused_waiting(&rig, alice).await;

    let other = rig.manager.create_for_user(bob, None).await.unwrap();
    assert_eq!(other.state, ManagedBoxState::Starting);

    answer(&rig, "job-1").await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.resumed, 0);
    assert_eq!(report.resume_waiting, 1);
    let stuck = rig.boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(stuck.state, ManagedBoxState::Paused);
    assert_eq!(job_state(&rig, "job-1").await, "RUNNING");
    assert!(rig.manager.waiting_for_slot(&stuck).await.unwrap());

    rig.manager.delete_box(other.id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.resumed, 1);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
    assert_eq!(job_state(&rig, "job-1").await, "QUEUED");
}

#[sqlx::test]
async fn a_paused_box_counts_toward_the_cap(pool: PgPool) {
    let rig = rig_with(pool, true, 10);
    let alice = user(&rig, "alice").await;
    paused_waiting(&rig, alice).await;

    rig.manager.create_for_user(alice, None).await.unwrap();
    rig.manager.create_for_user(alice, None).await.unwrap();
    assert!(matches!(
        rig.manager.create_for_user(alice, None).await,
        Err(BoxManagerError::OwnerHasLiveBox)
    ));
}

#[sqlx::test]
async fn an_expired_scratch_is_deleted_and_a_resume_that_follows_recreates_it(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = paused_waiting(&rig, alice).await;

    set_clocks(&rig, &row, 30, 3600).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.scratch_deleted, 0, "just before");
    assert!(rig.fake.has_scratch_pvc(bid(&row)));

    set_clocks(&rig, &row, -30, 3600).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.scratch_deleted, 1, "just after");
    assert!(!rig.fake.has_scratch_pvc(bid(&row)));
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Paused);

    answer(&rig, "job-1").await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.resumed, 1);
    assert!(rig.fake.has_scratch_pvc(bid(&row)));
}

#[sqlx::test]
async fn a_resume_that_wins_the_race_keeps_the_expired_scratch(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = paused_waiting(&rig, alice).await;

    set_clocks(&rig, &row, -30, 3600).await;
    answer(&rig, "job-1").await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.resumed, 1);
    assert_eq!(report.scratch_deleted, 0);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
    assert!(rig.fake.has_scratch_pvc(bid(&row)));
    assert_eq!(count(&rig, Op::DeleteScratchPvc), 0);
}

#[sqlx::test]
async fn a_lost_pod_starts_the_owner_clocks_and_a_stray_pod_of_a_paused_row_is_deleted(
    pool: PgPool,
) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = ready(&rig, alice).await;
    let name = ManagedBoxName::new(row.name.as_str()).unwrap();
    rig.fake.delete_pod(&name).await.unwrap();
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.lost, 1);
    let volume = BoxVolumes::new(rig.pool.clone())
        .get(row.id)
        .await
        .unwrap()
        .unwrap();
    assert!(volume.scratch_expires_at.is_some() && volume.home_expires_at.is_some());

    let bob = user(&rig, "bob").await;
    let paused = paused_waiting_job(&rig, bob).await;
    let spec = BoxSpec::new(paused.name.as_str(), paused.id, bob.get()).unwrap();
    rig.fake.create_pod(&spec).await.unwrap();
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(rig.fake.pod_names().len(), 0);
    assert_eq!(state(&rig, paused.id).await, ManagedBoxState::Paused);
}

async fn paused_waiting_job(rig: &Rig, owner: OwnerId) -> ManagedBox {
    let row = ready(rig, owner).await;
    waiting(rig, "job-2", owner, &row, 11 * 60).await;
    backdate_ready(rig, row.id, 3600).await;
    rig.manager.reconcile_once().await.unwrap();
    assert_eq!(state(rig, row.id).await, ManagedBoxState::Paused);
    row
}

#[sqlx::test]
async fn home_expiry_deletes_the_volumes_fails_the_waiting_job_and_lets_the_owner_add_a_box(
    pool: PgPool,
) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let row = paused_waiting(&rig, alice).await;
    sqlx::query(
        "INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint, host, \
         label, login_state, login_checked_at, login_box) \
         VALUES ($1, 'claude_login', 'resident', NULL, NULL, '', 'claude', 'main', 'ready', now(), $2)",
    )
    .bind(alice.get())
    .bind(row.name.as_str())
    .execute(&rig.pool)
    .await
    .unwrap();

    set_clocks(&rig, &row, -60, 30).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.home_expired, 0, "just before");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Paused);

    set_clocks(&rig, &row, -60, -30).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.home_expired, 1, "just after");
    let gone = rig.boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(gone.state, ManagedBoxState::Gone);
    assert_eq!(gone.retire_reason.as_deref(), Some("home_expired"));
    assert!(!rig.fake.has_home_pvc(bid(&row)));
    assert!(!rig.fake.has_scratch_pvc(bid(&row)));
    assert_eq!(job_state(&rig, "job-1").await, "FAILED");
    let error: String = sqlx::query_scalar("SELECT error FROM jobs WHERE job_id = 'job-1'")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(error, HOME_EXPIRED_REASON);
    let login: String =
        sqlx::query_scalar("SELECT login_state FROM credentials WHERE kind = 'claude_login'")
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    assert_eq!(login, "auth_failed");

    let fresh = rig.manager.create_for_user(alice, None).await.unwrap();
    assert_eq!(fresh.state, ManagedBoxState::Starting);
    assert!(rig.fake.has_home_pvc(bid(&fresh)));
}

#[sqlx::test]
async fn a_second_box_of_one_owner_gets_its_own_volumes_and_starts(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let first = rig.manager.create_for_user(alice, None).await.unwrap();
    let second = rig.manager.create_for_user(alice, None).await.unwrap();

    assert_ne!(first.id, second.id);
    for row in [&first, &second] {
        assert_eq!(row.state, ManagedBoxState::Starting);
        assert!(rig.fake.has_home_pvc(bid(row)));
        assert!(rig.fake.has_scratch_pvc(bid(row)));
    }
    assert_eq!(rig.fake.pod_names().len(), 2);
    for row in [&first, &second] {
        assert!(rig.fake.set_phase(row.name.as_str(), PodPhase::Running));
    }
    let quiet = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(quiet.failed_start, 0, "{quiet:?}");
    for row in [&first, &second] {
        assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
    }
}

#[sqlx::test]
async fn pausing_one_box_leaves_the_other_live_and_each_expires_on_its_own_clock(pool: PgPool) {
    let rig = rig(pool);
    let alice = user(&rig, "alice").await;
    let first = ready(&rig, alice).await;
    let second = ready(&rig, alice).await;
    waiting(&rig, "job-1", alice, &first, 11 * 60).await;
    backdate_ready(&rig, first.id, 3600).await;

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.paused, 1);
    assert_eq!(state(&rig, first.id).await, ManagedBoxState::Paused);
    assert_eq!(state(&rig, second.id).await, ManagedBoxState::Ready);
    assert_eq!(rig.fake.pod_names(), [second.name.as_str().to_owned()]);
    let volumes = BoxVolumes::new(rig.pool.clone());
    assert!(volumes.get(first.id).await.unwrap().is_some());
    assert!(volumes.get(second.id).await.unwrap().is_none());

    set_clocks(&rig, &first, -60, -30).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.home_expired, 1);
    assert_eq!(state(&rig, first.id).await, ManagedBoxState::Gone);
    assert!(!rig.fake.has_home_pvc(bid(&first)));
    assert!(!rig.fake.has_scratch_pvc(bid(&first)));
    assert_eq!(state(&rig, second.id).await, ManagedBoxState::Ready);
    assert!(rig.fake.has_home_pvc(bid(&second)));
    assert!(rig.fake.has_scratch_pvc(bid(&second)));
    assert_eq!(rig.fake.pod_names(), [second.name.as_str().to_owned()]);
}

const OLD_IMAGE: &str = "registry.example.org/fleet/box@sha256:ffffffffffffffffffffffffffffffffffffffffffffffff0000000000000000";

fn new_image() -> String {
    format!("registry.example.org/fleet/box@sha256:{HEX}")
}

async fn drifted_ready(rig: &Rig, owner: OwnerId) -> ManagedBox {
    rig.fake.set_create_image(Some(OLD_IMAGE));
    let row = ready(rig, owner).await;
    assert!(rig.fake.set_phase(row.name.as_str(), PodPhase::Running));
    rig.fake.set_create_image(Some(&new_image()));
    row
}

async fn backdate_created(rig: &Rig, id: i64) {
    sqlx::query("UPDATE managed_box SET created_at = now() - interval '1 day' WHERE id = $1")
        .bind(id)
        .execute(&rig.pool)
        .await
        .unwrap();
}

async fn pod_image(rig: &Rig, name: &str) -> Option<String> {
    rig.fake
        .list_pods()
        .await
        .unwrap()
        .iter()
        .find(|pod| pod.box_name.as_str() == name)
        .and_then(|pod| pod.image.clone())
}

async fn open_tokens(rig: &Rig, row: &ManagedBox) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM box_tokens WHERE box_name = $1 AND revoked_at IS NULL")
        .bind(row.name.as_str())
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

async fn token_closes(rig: &Rig, row: &ManagedBox) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM box_token_audit WHERE box_name = $1 AND action = 'revoke'",
    )
    .bind(row.name.as_str())
    .fetch_one(&rig.pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn an_idle_box_on_an_old_image_gets_a_new_pod_on_the_same_row_and_home(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = drifted_ready(&rig, alice).await;
    let old_uid = rig.fake.pod_uid(row.name.as_str()).unwrap();
    assert_eq!(open_tokens(&rig, &row).await, 1);

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1, "{report:?}");
    let rolled = rig.boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(rolled.state, ManagedBoxState::Starting);
    assert_eq!(rolled.name, row.name);
    assert_eq!(rolled.pod_name, row.pod_name);
    assert_ne!(rolled.pod_uid, row.pod_uid);
    assert_ne!(rig.fake.pod_uid(row.name.as_str()).unwrap(), old_uid);
    assert_eq!(
        pod_image(&rig, row.name.as_str()).await.as_deref(),
        Some(new_image().as_str())
    );
    assert!(rig.fake.has_home_pvc(bid(&row)));
    assert_eq!(open_tokens(&rig, &row).await, 0);

    enrol(&rig, &rolled).await;
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    assert_eq!(open_tokens(&rig, &row).await, 1);
    assert!(rig.manager.reconcile_once().await.unwrap().is_quiet());
    assert!(!rig.manager.image_pending(row.id));
}

#[sqlx::test]
async fn a_running_job_holds_the_roll_until_it_ends(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = drifted_ready(&rig, alice).await;
    job(&rig, "job-1", alice, row.name.as_str(), "RUNNING").await;

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 0);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    assert_eq!(open_tokens(&rig, &row).await, 1);
    assert!(rig.manager.image_pending(row.id));

    sqlx::query("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id = 'job-1'")
        .execute(&rig.pool)
        .await
        .unwrap();
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1);
    assert!(!rig.manager.image_pending(row.id));
}

#[sqlx::test]
async fn an_open_shell_holds_the_roll(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = drifted_ready(&rig, alice).await;
    sqlx::query(
        "INSERT INTO shell_session (user_id, managed_box_id, target_kind, client_kind, \
         admin_override) VALUES ($1, $2, 'box', 'fleet-cli', false)",
    )
    .bind(alice.get())
    .bind(row.id)
    .execute(&rig.pool)
    .await
    .unwrap();

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 0);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    assert!(rig.manager.image_pending(row.id));
}

#[sqlx::test]
async fn a_pod_with_an_unreadable_image_is_never_rolled(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    rig.fake.set_create_image(None);
    let row = ready(&rig, alice).await;
    assert!(rig.fake.set_phase(row.name.as_str(), PodPhase::Running));
    rig.fake.set_create_image(Some(&new_image()));

    let report = rig.manager.reconcile_once().await.unwrap();
    assert!(report.is_quiet(), "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Ready);
    assert!(!rig.manager.image_pending(row.id));
}

#[sqlx::test]
async fn two_drifted_boxes_roll_one_per_pass(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let first = drifted_ready(&rig, alice).await;
    let second = drifted_ready(&rig, alice).await;

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1);
    assert_eq!(state(&rig, first.id).await, ManagedBoxState::Starting);
    assert_eq!(state(&rig, second.id).await, ManagedBoxState::Ready);
    assert!(rig.manager.image_pending(second.id));

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 0);
    assert_eq!(state(&rig, second.id).await, ManagedBoxState::Ready);

    let rolled = rig.boxes.get(first.id).await.unwrap().unwrap();
    enrol(&rig, &rolled).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1);
    assert_eq!(state(&rig, second.id).await, ManagedBoxState::Starting);
}

#[sqlx::test]
async fn a_refused_new_pod_leaves_the_row_and_home_and_the_next_pass_retries(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = drifted_ready(&rig, alice).await;
    rig.fake
        .inject_error(Op::CreatePod, PlatformError::QuotaExceeded);

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.errors, 1, "{report:?}");
    assert_eq!(report.rolled, 0);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Creating);
    assert!(rig.fake.has_home_pvc(bid(&row)));
    assert_eq!(rig.fake.pod_names().len(), 0);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
    assert!(rig.fake.has_home_pvc(bid(&row)));
}

#[sqlx::test]
async fn a_pod_name_still_held_retries_without_closing_the_tokens_again(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = drifted_ready(&rig, alice).await;
    rig.fake
        .inject_error(Op::CreatePod, PlatformError::AlreadyExists);

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.errors, 0, "{report:?}");
    assert_eq!(report.roll_waiting, 1);
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Creating);
    assert_eq!(token_closes(&rig, &row).await, 1);

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
    assert_eq!(token_closes(&rig, &row).await, 1);
}

#[sqlx::test]
async fn a_busy_box_of_another_user_is_skipped_and_left_untouched(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let bob = user(&rig, "bob").await;
    let alice = user(&rig, "alice").await;
    let busy = drifted_ready(&rig, bob).await;
    let idle = drifted_ready(&rig, alice).await;
    job(&rig, "job-1", bob, busy.name.as_str(), "RUNNING").await;
    let busy_uid = rig.fake.pod_uid(busy.name.as_str()).unwrap();

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1, "{report:?}");
    assert_eq!(state(&rig, idle.id).await, ManagedBoxState::Starting);
    assert_eq!(state(&rig, busy.id).await, ManagedBoxState::Ready);
    assert_eq!(rig.fake.pod_uid(busy.name.as_str()).unwrap(), busy_uid);
    assert_eq!(open_tokens(&rig, &busy).await, 1);
    assert_eq!(job_state(&rig, "job-1").await, "RUNNING");
}

fn second_manager(rig: &Rig) -> BoxManager<Shared> {
    BoxManager::new(
        rig.pool.clone(),
        Shared(Arc::clone(&rig.fake)),
        config(false),
    )
    .with_slots(10)
    .with_resume_backoff(Duration::from_millis(1), Duration::from_millis(1))
}

async fn stalled_roll(rig: &Rig, owner: OwnerId) -> ManagedBox {
    let row = drifted_ready(rig, owner).await;
    rig.fake
        .inject_error(Op::CreatePod, PlatformError::QuotaExceeded);
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.errors, 1, "{report:?}");
    assert_eq!(state(rig, row.id).await, ManagedBoxState::Creating);
    row
}

#[sqlx::test]
async fn a_roll_survives_a_restart_of_the_server(pool: PgPool) {
    let rig = rig_with(pool, true, 10);
    let alice = user(&rig, "alice").await;
    let row = stalled_roll(&rig, alice).await;

    let restarted = second_manager(&rig);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = restarted.reconcile_once().await.unwrap();
    assert_eq!(report.failed_start, 0, "{report:?}");
    assert_eq!(report.rolled, 1, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
    assert!(rig.fake.has_home_pvc(bid(&row)));
    let clocks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM box_volume WHERE box_id = $1 AND home_expires_at IS NOT NULL",
    )
    .bind(row.id)
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(clocks, 0);
}

#[sqlx::test]
async fn a_roll_that_keeps_failing_fails_the_row_and_frees_the_next_box(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let bob = user(&rig, "bob").await;
    let stuck = stalled_roll(&rig, alice).await;
    let next = drifted_ready(&rig, bob).await;
    sqlx::query("UPDATE managed_box SET roll_attempts = 8 WHERE id = $1")
        .bind(stuck.id)
        .execute(&rig.pool)
        .await
        .unwrap();

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.failed_start, 1, "{report:?}");
    let failed = rig.boxes.get(stuck.id).await.unwrap().unwrap();
    assert_eq!(failed.state, ManagedBoxState::FailedStart);
    assert_eq!(failed.retire_reason.as_deref(), Some("roll_failed"));
    assert!(rig.fake.has_home_pvc(bid(&stuck)));
    assert_eq!(state(&rig, next.id).await, ManagedBoxState::Starting);
}

#[sqlx::test]
async fn a_new_pod_whose_record_failed_is_recorded_not_deleted(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = stalled_roll(&rig, alice).await;
    let spec = BoxSpec::new(row.name.as_str(), row.id, alice.get()).unwrap();
    let created = rig.fake.create_pod(&spec).await.unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1, "{report:?}");
    let recorded = rig.boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(recorded.state, ManagedBoxState::Starting);
    assert_eq!(recorded.pod_uid.as_deref(), Some(created.uid.as_str()));
    assert_eq!(rig.fake.pod_uid(row.name.as_str()).unwrap(), created.uid);
}

#[sqlx::test]
async fn a_job_claim_gets_nothing_while_the_box_rolls(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = stalled_roll(&rig, alice).await;
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, user_id) \
         VALUES ('job-q', 'p', 'r', 'main', 'b', false, 'QUEUED', $1)",
    )
    .bind(alice.get())
    .execute(&rig.pool)
    .await
    .unwrap();

    let claimed = Store::new(rig.pool.clone())
        .claim_job_for(&BoxName::new(row.name.as_str()).unwrap(), Some(alice.get()))
        .await
        .unwrap();
    assert!(claimed.is_none());
    assert_eq!(job_state(&rig, "job-q").await, "QUEUED");
}

#[sqlx::test]
async fn a_new_pod_with_an_unreadable_image_is_recorded(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = stalled_roll(&rig, alice).await;
    rig.fake.set_create_image(None);
    let spec = BoxSpec::new(row.name.as_str(), row.id, alice.get()).unwrap();
    let created = rig.fake.create_pod(&spec).await.unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1, "{report:?}");
    let recorded = rig.boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(recorded.state, ManagedBoxState::Starting);
    assert_eq!(recorded.pod_uid.as_deref(), Some(created.uid.as_str()));
}

#[sqlx::test]
async fn a_new_pod_on_the_wrong_digest_fails_the_roll_and_is_deleted(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = stalled_roll(&rig, alice).await;
    rig.fake.set_create_image(Some(OLD_IMAGE));
    let spec = BoxSpec::new(row.name.as_str(), row.id, alice.get()).unwrap();
    rig.fake.create_pod(&spec).await.unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.failed_start, 1, "{report:?}");
    let failed = rig.boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(failed.state, ManagedBoxState::FailedStart);
    assert_eq!(failed.retire_reason.as_deref(), Some("roll_failed"));
    assert_eq!(rig.fake.pod_names().len(), 0);
    assert!(rig.fake.has_home_pvc(bid(&row)));
}

#[sqlx::test]
async fn a_failed_roll_whose_pod_delete_fails_stays_mid_roll_and_retries(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = stalled_roll(&rig, alice).await;
    rig.fake.set_create_image(Some(OLD_IMAGE));
    let spec = BoxSpec::new(row.name.as_str(), row.id, alice.get()).unwrap();
    rig.fake.create_pod(&spec).await.unwrap();
    rig.fake
        .inject_error(Op::DeletePod, PlatformError::Unavailable);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.errors, 1, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Creating);
    assert_eq!(rig.fake.pod_names().len(), 1);

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.failed_start, 1, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::FailedStart);
    assert_eq!(rig.fake.pod_names().len(), 0);
}

#[sqlx::test]
async fn an_unscoped_job_claim_gets_nothing_while_the_box_rolls(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = stalled_roll(&rig, alice).await;
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, user_id) \
         VALUES ('job-q', 'p', 'r', 'main', 'b', false, 'QUEUED', $1)",
    )
    .bind(alice.get())
    .execute(&rig.pool)
    .await
    .unwrap();

    let claimed = Store::new(rig.pool.clone())
        .claim_job(&BoxName::new(row.name.as_str()).unwrap())
        .await
        .unwrap();
    assert!(claimed.is_none());
    assert_eq!(job_state(&rig, "job-q").await, "QUEUED");
}

#[sqlx::test]
async fn an_old_box_that_rolls_keeps_a_full_start_window(pool: PgPool) {
    let rig = rig_with(pool, false, 10);
    let alice = user(&rig, "alice").await;
    let row = drifted_ready(&rig, alice).await;
    backdate_created(&rig, row.id).await;

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.rolled, 1, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.failed_start, 0, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
}

#[sqlx::test]
async fn an_old_box_that_resumes_keeps_a_full_start_window(pool: PgPool) {
    let rig = rig_with(pool, true, 10);
    let alice = user(&rig, "alice").await;
    let row = paused_waiting(&rig, alice).await;
    backdate_created(&rig, row.id).await;
    answer(&rig, "job-1").await;

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.resumed, 1, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);

    let report = rig.manager.reconcile_once().await.unwrap();
    assert_eq!(report.failed_start, 0, "{report:?}");
    assert_eq!(state(&rig, row.id).await, ManagedBoxState::Starting);
}
