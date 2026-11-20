//! The Platform pin every Job insert records: a replayed submit must ask for the same
//! `platform_off`, a CI fix Job copies its parent's pin, and a judge Job pins no Platform layer.
//! The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_core::BoxName;
use fleet_proto::v1::{
    CiState, Job, JobCi, JobState, ReportJobRequest, SubmitJobRequest, SubmitJudgeRequest,
};
use fleet_server::layers;
use fleet_server::profiles::{self, ProfileContent};
use fleet_server::store::{Store, StoreError};
use sqlx::PgPool;

const REPO: &str = "https://example.com/org/repo.git";
const PR: &str = "https://example.com/org/repo/pull/7";
const LOG: &str = "step one\nerror: it broke\n";
const OFF: &str = r#"{"claude_md":"off","platform_layer":"off"}"#;

type PlatformPin = (Option<i32>, Option<String>, bool);

fn boxed() -> BoxName {
    BoxName::new(&format!("box-{}", 1)).unwrap()
}

async fn store(pool: &PgPool) -> Store {
    let store = Store::new(pool.clone()).with_max_ci_retries(2);
    store.migrate().await.unwrap();
    store
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn platform(pool: &PgPool, text: &str) -> layers::PlatformLayerVersion {
    let admin: i64 = sqlx::query_scalar("SELECT system_user_id()")
        .fetch_one(pool)
        .await
        .unwrap();
    layers::insert_platform(pool, admin, text).await.unwrap()
}

fn submit(key: &str, platform_off: bool) -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: key.to_owned(),
        prompt: "do it".to_owned(),
        repo: REPO.to_owned(),
        base_ref: "main".to_owned(),
        open_pr: true,
        agent: String::new(),
        profile: String::new(),
        environment: String::new(),
        platform_off,
        claude_login: String::new(),
    }
}

async fn pin(pool: &PgPool, job_id: &str) -> PlatformPin {
    sqlx::query_as(
        "SELECT platform_layer_version, platform_layer_hash, platform_off FROM jobs \
         WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn fix_of(pool: &PgPool, parent: &str) -> String {
    sqlx::query_scalar("SELECT job_id FROM jobs WHERE parent_job_id = $1")
        .bind(parent)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn claim(store: &Store) -> Job {
    store.claim_job(&boxed()).await.unwrap().unwrap()
}

async fn finish(store: &Store, job: &Job, ci: Option<JobCi>) {
    let report = ReportJobRequest {
        job_id: job.job_id.clone(),
        attempt: job.attempt,
        r#box: boxed().as_str().to_owned(),
        terminal_state: Some(JobState::Succeeded as i32),
        pr_url: Some(PR.to_owned()),
        branch: job.branch.clone(),
        ci,
        ..ReportJobRequest::default()
    };
    store.report_job(&boxed(), &report).await.unwrap();
}

fn failed_ci() -> JobCi {
    JobCi {
        state: CiState::Failure as i32,
        url: None,
        failure_log: Some(LOG.to_owned()),
    }
}

#[sqlx::test]
async fn a_replay_asking_to_turn_the_platform_layer_off_is_refused(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    platform(&pool, "platform one").await;
    store
        .submit_job_for(Some(alice), &submit("on", false))
        .await
        .unwrap();
    let replay = store.submit_job_for(Some(alice), &submit("on", true)).await;
    assert!(matches!(replay, Err(StoreError::KeyConflict)));
}

#[sqlx::test]
async fn a_replay_asking_to_turn_the_platform_layer_on_is_refused(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    platform(&pool, "platform one").await;
    store
        .submit_job_for(Some(alice), &submit("off", true))
        .await
        .unwrap();
    let replay = store
        .submit_job_for(Some(alice), &submit("off", false))
        .await;
    assert!(matches!(replay, Err(StoreError::KeyConflict)));
}

#[sqlx::test]
async fn a_legacy_replay_with_another_platform_off_is_refused(pool: PgPool) {
    let store = store(&pool).await;
    store.submit_job(&submit("legacy", false)).await.unwrap();
    let replay = store.submit_job(&submit("legacy", true)).await;
    assert!(matches!(replay, Err(StoreError::KeyConflict)));
}

#[sqlx::test]
async fn a_replay_with_the_same_platform_off_returns_the_job(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let first = store
        .submit_job_for(Some(alice), &submit("same", true))
        .await
        .unwrap();
    let again = store
        .submit_job_for(Some(alice), &submit("same", true))
        .await
        .unwrap();
    assert_eq!(again.job_id, first.job_id);
}

#[sqlx::test]
async fn a_profile_replay_without_the_request_flag_returns_the_job(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profiles::create_owned(&pool, Some(alice), None, "quiet", ProfileContent::Json(OFF))
        .await
        .unwrap();
    platform(&pool, "platform one").await;
    let request = SubmitJobRequest {
        profile: "quiet".to_owned(),
        ..submit("quiet", false)
    };
    let first = store.submit_job_for(Some(alice), &request).await.unwrap();
    assert_eq!(pin(&pool, &first.job_id).await, (None, None, true));
    let again = store.submit_job_for(Some(alice), &request).await.unwrap();
    assert_eq!(again.job_id, first.job_id);
}

#[sqlx::test]
async fn a_ci_fix_job_copies_its_parents_platform_pin(pool: PgPool) {
    let store = store(&pool).await;
    let first = platform(&pool, "platform one").await;
    store.submit_job(&submit("root", false)).await.unwrap();
    let root = claim(&store).await;
    platform(&pool, "platform two").await;
    finish(&store, &root, Some(failed_ci())).await;
    let fix = fix_of(&pool, &root.job_id).await;
    assert_eq!(
        pin(&pool, &fix).await,
        (Some(first.version), Some(first.hash), false)
    );
}

#[sqlx::test]
async fn a_ci_fix_job_copies_its_parents_platform_off(pool: PgPool) {
    let store = store(&pool).await;
    platform(&pool, "platform one").await;
    store.submit_job(&submit("root", true)).await.unwrap();
    let root = claim(&store).await;
    finish(&store, &root, Some(failed_ci())).await;
    let fix = fix_of(&pool, &root.job_id).await;
    assert_eq!(pin(&pool, &fix).await, (None, None, true));
}

#[sqlx::test]
async fn a_ci_fix_job_of_an_unpinned_parent_pins_nothing(pool: PgPool) {
    let store = store(&pool).await;
    store.submit_job(&submit("root", false)).await.unwrap();
    let root = claim(&store).await;
    platform(&pool, "platform one").await;
    finish(&store, &root, Some(failed_ci())).await;
    let fix = fix_of(&pool, &root.job_id).await;
    assert_eq!(pin(&pool, &fix).await, (None, None, false));
}

#[sqlx::test]
async fn a_judge_job_pins_no_platform_layer_and_records_it_off(pool: PgPool) {
    let store = store(&pool).await;
    platform(&pool, "platform one").await;
    store.submit_job(&submit("target", false)).await.unwrap();
    let target = claim(&store).await;
    finish(&store, &target, None).await;
    let judge = store
        .submit_judge(&SubmitJudgeRequest {
            idempotency_key: "judge".to_owned(),
            prompt: "grade it".to_owned(),
            target_job_id: target.job_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(pin(&pool, &judge.job_id).await, (None, None, true));
}
