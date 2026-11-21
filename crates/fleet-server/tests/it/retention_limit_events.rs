//! Credential limit event retention (ADR-0086): the sweep deletes events whose job is gone and
//! the table trigger refuses every other delete. The tests need a Postgres superuser URL in
//! `DATABASE_URL`, which `#[sqlx::test]` reads.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_core::pool::COOLDOWN_BASE;
use fleet_proto::v1::{self, CredentialLimitObservation};
use fleet_server::cred::FileSealer;
use fleet_server::cred::clock::{Clock, ManualClock};
use fleet_server::cred::limit::LimitObservation;
use fleet_server::cred::store::CredentialStore;
use fleet_server::retention::{Policy, run_retention_once};
use fleet_server::store::Store;
use sqlx::PgPool;

const REFUSED: &str = "credential_limit_events is insert-only";
const SUB: CredentialKind = CredentialKind::ClaudeSubscriptionToken;
const STORE_MS: u64 = 1_800_000_000_000;

static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

async fn store(pool: &PgPool) -> Store {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    store
}

async fn job(pool: &PgPool, id: &str) {
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state) \
         VALUES ($1, 'p', 'r', 'main', 'b', false, 'SUCCEEDED')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn drop_job(pool: &PgPool, id: &str) {
    sqlx::query("DELETE FROM jobs WHERE job_id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

async fn event(pool: &PgPool, job_id: Option<&str>) {
    sqlx::query(
        "INSERT INTO credential_limit_events (credential_id, job_id, \"window\", status, \
         observed_at, source, reason) VALUES (1, $1, 'five_hour', 'ok', now(), 'header', 'none')",
    )
    .bind(job_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn count(pool: &PgPool, job_id: Option<&str>) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM credential_limit_events WHERE job_id IS NOT DISTINCT FROM $1",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn total(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM credential_limit_events")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn refused(pool: &PgPool, statement: &'static str) {
    let before = total(pool).await;
    let err = sqlx::query(statement).execute(pool).await.unwrap_err();
    let db = err.as_database_error().unwrap();
    assert_eq!(db.code().as_deref(), Some("23001"));
    assert_eq!(db.message(), REFUSED);
    assert_eq!(total(pool).await, before);
}

async fn seeded(pool: &PgPool) {
    job(pool, "gone").await;
    job(pool, "kept").await;
    event(pool, Some("gone")).await;
    event(pool, Some("gone")).await;
    event(pool, Some("kept")).await;
    event(pool, Some("kept")).await;
    event(pool, None).await;
    drop_job(pool, "gone").await;
}

#[sqlx::test]
async fn sweep_deletes_events_of_a_deleted_job_and_keeps_the_rest(pool: PgPool) {
    let store = store(&pool).await;
    seeded(&pool).await;
    let stats = run_retention_once(&store, &Policy::default()).await;
    assert_eq!(stats.error, None);
    assert_eq!(stats.limit_events_deleted, 2);
    assert_eq!(stats.limit_event_batches, 1);
    assert!(!stats.capped);
    assert_eq!(count(&pool, Some("gone")).await, 0);
    assert_eq!(count(&pool, Some("kept")).await, 2);
    assert_eq!(count(&pool, None).await, 1);
}

#[sqlx::test]
async fn sweep_stops_at_the_batch_bound(pool: PgPool) {
    let store = store(&pool).await;
    seeded(&pool).await;
    let policy = Policy::default().with_batches(1, 1);
    let stats = run_retention_once(&store, &policy).await;
    assert_eq!(stats.error, None);
    assert_eq!(stats.limit_events_deleted, 1);
    assert!(stats.capped);
    assert_eq!(count(&pool, Some("gone")).await, 1);
    let stats = run_retention_once(&store, &policy).await;
    assert_eq!(stats.limit_events_deleted, 1);
    assert_eq!(count(&pool, Some("gone")).await, 0);
    assert_eq!(count(&pool, Some("kept")).await, 2);
}

#[sqlx::test]
async fn delete_of_a_deleted_jobs_event_is_allowed(pool: PgPool) {
    store(&pool).await;
    seeded(&pool).await;
    let done = sqlx::query("DELETE FROM credential_limit_events WHERE job_id = 'gone'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(done.rows_affected(), 2);
}

#[sqlx::test]
async fn delete_of_a_live_jobs_event_is_refused(pool: PgPool) {
    store(&pool).await;
    seeded(&pool).await;
    refused(
        &pool,
        "DELETE FROM credential_limit_events WHERE job_id = 'kept'",
    )
    .await;
}

#[sqlx::test]
async fn delete_of_an_event_with_no_job_is_refused(pool: PgPool) {
    store(&pool).await;
    seeded(&pool).await;
    refused(
        &pool,
        "DELETE FROM credential_limit_events WHERE job_id IS NULL",
    )
    .await;
}

#[sqlx::test]
async fn update_of_a_deleted_jobs_event_is_refused(pool: PgPool) {
    store(&pool).await;
    seeded(&pool).await;
    refused(
        &pool,
        "UPDATE credential_limit_events SET status = 'warning' WHERE job_id = 'gone'",
    )
    .await;
}

#[sqlx::test]
async fn truncate_is_refused_with_only_deleted_job_events(pool: PgPool) {
    store(&pool).await;
    job(&pool, "gone").await;
    event(&pool, Some("gone")).await;
    drop_job(&pool, "gone").await;
    refused(&pool, "TRUNCATE credential_limit_events").await;
}

fn creds(pool: &PgPool, clock: Arc<ManualClock>) -> CredentialStore {
    let path = std::env::temp_dir().join(format!(
        "fleet-retention-limit-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap())).with_clock(clock)
}

fn exhausted(clock: &ManualClock) -> LimitObservation {
    let wire = CredentialLimitObservation {
        kind: SUB.wire_name().to_owned(),
        window: v1::LimitWindow::FiveHour as i32,
        status: v1::LimitStatus::Exhausted as i32,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        observed_at_ms: u64::try_from(clock.now_ms()).unwrap(),
        source: v1::LimitSource::CliEvent as i32,
        reason: v1::LimitReason::UsageLimit as i32,
    };
    LimitObservation::from_wire(&wire, clock.now()).unwrap()
}

#[sqlx::test]
async fn cooldown_streak_of_a_live_job_survives_the_sweep(pool: PgPool) {
    let fleet = store(&pool).await;
    let clock = Arc::new(ManualClock::at_ms(STORE_MS));
    let creds = creds(&pool, Arc::clone(&clock));
    let user_id: i64 =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let id = creds
        .put_labelled(
            user_id,
            "",
            SUB,
            None,
            CredentialShape::StaticSecret,
            Secret::new("sk-ant-oat01-abcdefghijklmnopqrstuvwxyz".into()),
            None,
            None,
        )
        .await
        .unwrap()
        .id;
    job(&pool, "live").await;
    job(&pool, "gone").await;
    event(&pool, Some("gone")).await;
    drop_job(&pool, "gone").await;
    for _ in 0..2 {
        creds
            .record_limits(user_id, id, Some("live"), &[exhausted(&clock)])
            .await
            .unwrap();
        clock.advance(Duration::from_secs(60));
    }
    let stats = run_retention_once(&fleet, &Policy::default()).await;
    assert_eq!(stats.error, None);
    assert_eq!(stats.limit_events_deleted, 1);
    creds
        .record_limits(user_id, id, Some("live"), &[exhausted(&clock)])
        .await
        .unwrap();
    let (reset_ms, observed_ms): (i64, i64) = sqlx::query_as(
        "SELECT round(extract(epoch FROM reset_at) * 1000)::bigint, \
         round(extract(epoch FROM observed_at) * 1000)::bigint FROM credential_limits \
         WHERE credential_id = $1 AND \"window\" = 'five_hour'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let base = i64::try_from(COOLDOWN_BASE.as_millis()).unwrap();
    assert_eq!(reset_ms - observed_ms, 4 * base);
}
