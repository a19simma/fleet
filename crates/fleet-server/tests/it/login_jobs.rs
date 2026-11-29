//! Login Jobs (ADR-0095): submit refuses an unknown or `auth_failed` login, and only the owner's
//! Managed Box claims a Job that names one. The tests need a Postgres superuser URL in
//! `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_core::BoxName;
use fleet_proto::v1::SubmitJobRequest;
use fleet_proto::{ERR_LOGIN_NOT_FOUND, ERR_LOGIN_NOT_READY};
use fleet_server::jobs::JobInvalid;
use fleet_server::store::{Store, StoreError};
use sqlx::PgPool;

fn submit(key: &str, login: &str) -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: key.to_owned(),
        prompt: "p".to_owned(),
        repo: "https://example.com/o/r.git".to_owned(),
        base_ref: "main".to_owned(),
        open_pr: false,
        agent: String::new(),
        profile: String::new(),
        environment: String::new(),
        platform_off: false,
        claude_login: login.to_owned(),
    }
}

async fn user(pool: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn managed_box(pool: &PgPool, owner: i64) -> BoxName {
    let name: String = sqlx::query_scalar(
        "INSERT INTO managed_box (owner_user_id, name, state) \
         VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), 'ready') RETURNING name",
    )
    .bind(owner)
    .fetch_one(pool)
    .await
    .unwrap();
    BoxName::new(&name).unwrap()
}

async fn login(pool: &PgPool, owner: i64, name: &str, state: &str) {
    sqlx::query(
        "INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint, host, \
         label, login_state) VALUES ($1, 'claude_login', 'resident', NULL, NULL, '', 'claude', \
         $2, $3)",
    )
    .bind(owner)
    .bind(name)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
}

async fn store(pool: &PgPool) -> Store {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    store
}

async fn job_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM jobs")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn submit_refuses_an_unknown_login_and_another_users_login(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    login(&pool, bob, "work", "ready").await;
    for key in ["a", "b"] {
        let err = store
            .submit_job_for(Some(alice), &submit(key, "work"))
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::UnknownLogin), "{err:?}");
        assert_eq!(err.to_string(), ERR_LOGIN_NOT_FOUND);
    }
    assert_eq!(job_count(&pool).await, 0);
}

#[sqlx::test]
async fn submit_refuses_a_login_that_is_not_ready(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    login(&pool, alice, "failed", "auth_failed").await;
    let err = store
        .submit_job_for(Some(alice), &submit("a", "failed"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::LoginNotReady), "{err:?}");
    assert_eq!(err.to_string(), ERR_LOGIN_NOT_READY);
    assert_eq!(job_count(&pool).await, 0);
}

async fn mark_removing(pool: &PgPool, name: &str) {
    sqlx::query("UPDATE credentials SET login_removing_at = now() WHERE label = $1")
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test]
async fn submit_refuses_a_login_that_is_being_removed(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    login(&pool, alice, "work", "ready").await;
    mark_removing(&pool, "work").await;
    let err = store
        .submit_job_for(Some(alice), &submit("a", "work"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::LoginNotReady), "{err:?}");
    assert_eq!(job_count(&pool).await, 0);
}

#[sqlx::test]
async fn a_login_that_is_being_removed_is_not_claimed(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    login(&pool, alice, "work", "ready").await;
    store
        .submit_job_for(Some(alice), &submit("a", "work"))
        .await
        .unwrap();
    let alices = managed_box(&pool, alice).await;
    mark_removing(&pool, "work").await;
    assert!(
        store
            .claim_job_for(&alices, Some(alice))
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test]
async fn only_the_owners_managed_box_claims_a_login_job(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    login(&pool, alice, "work", "ready").await;
    let job = store
        .submit_job_for(Some(alice), &submit("a", "work"))
        .await
        .unwrap();
    assert_eq!(job.claude_login, "work");
    let static_box = BoxName::new(&format!("{}-{}", "box", 1)).unwrap();
    let bobs = managed_box(&pool, bob).await;
    let alices = managed_box(&pool, alice).await;
    assert!(
        store
            .claim_job_for(&static_box, Some(alice))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .claim_job_for(&static_box, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.claim_job(&static_box).await.unwrap().is_none());
    assert!(
        store
            .claim_job_for(&bobs, Some(bob))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .claim_job_for(&bobs, Some(alice))
            .await
            .unwrap()
            .is_none()
    );
    let state: String = sqlx::query_scalar("SELECT state FROM jobs WHERE job_id = $1")
        .bind(&job.job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "QUEUED");
    let got = store
        .claim_job_for(&alices, Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.job_id, job.job_id);
    assert_eq!(got.claude_login, "work");
}

#[sqlx::test]
async fn submit_refuses_a_login_for_an_agent_other_than_claude(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    login(&pool, alice, "work", "ready").await;
    for agent in ["codex", "kimi"] {
        let mut request = submit("a", "work");
        agent.clone_into(&mut request.agent);
        let err = store
            .submit_job_for(Some(alice), &request)
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreError::InvalidJob(JobInvalid::Login)),
            "{err:?}"
        );
    }
    let mut request = submit("a", "work");
    "claude".clone_into(&mut request.agent);
    store.submit_job_for(Some(alice), &request).await.unwrap();
    assert_eq!(job_count(&pool).await, 1);
}

#[sqlx::test]
async fn a_login_resubmit_returns_the_job_and_another_login_conflicts(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    login(&pool, alice, "work", "ready").await;
    login(&pool, alice, "play", "ready").await;
    let first = store
        .submit_job_for(Some(alice), &submit("a", "work"))
        .await
        .unwrap();
    let again = store
        .submit_job_for(Some(alice), &submit("a", "work"))
        .await
        .unwrap();
    assert_eq!(first.job_id, again.job_id);
    assert_eq!(again.claude_login, "work");
    let err = store
        .submit_job_for(Some(alice), &submit("a", "play"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::KeyConflict), "{err:?}");
    let err = store
        .submit_job_for(Some(alice), &submit("a", ""))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::KeyConflict), "{err:?}");
    assert_eq!(job_count(&pool).await, 1);
}
