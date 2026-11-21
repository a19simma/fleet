//! Schema tests for migration 0057: credential pools, limit state, picks and job requeue columns.
//! They need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use sqlx::PgPool;
use sqlx::migrate::Migrator;
use std::borrow::Cow;

const POOLS_VERSION: i64 = 57;

async fn migrate_before(pool: &PgPool) {
    let older: Vec<_> = sqlx::migrate!("./migrations")
        .migrations
        .iter()
        .filter(|m| m.version < POOLS_VERSION)
        .cloned()
        .collect();
    let partial = Migrator {
        migrations: Cow::Owned(older),
        ..Migrator::DEFAULT
    };
    partial.run(pool).await.unwrap();
}

async fn migrate_all(pool: &PgPool) {
    sqlx::migrate!("./migrations").run(pool).await.unwrap();
}

fn constraint(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(sqlx::error::DatabaseError::constraint)
        .map(str::to_owned)
}

fn sqlstate(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .map(Cow::into_owned)
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn credential(pool: &PgPool, user_id: i64, kind: &str, host: &str, tombstoned: bool) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO credentials \
         (user_id, kind, shape, ciphertext, key_id, fingerprint, host, tombstoned_at) \
         VALUES ($1, $2, 'static_secret', convert_to($2 || $3, 'UTF8'), 'k1', 'fp-' || $2, $3, \
                 CASE WHEN $4 THEN now() END) \
         RETURNING id",
    )
    .bind(user_id)
    .bind(kind)
    .bind(host)
    .bind(tombstoned)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn job(pool: &PgPool, id: &str) {
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr) \
         VALUES ($1, 'p', 'r', 'main', 'b', false)",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

struct Seed {
    alice: i64,
    bob: i64,
    claude: i64,
    app: i64,
}

async fn seed(pool: &PgPool) -> Seed {
    migrate_before(pool).await;
    let alice = user(pool, "alice").await;
    let bob = user(pool, "bob").await;
    let claude = credential(
        pool,
        alice,
        "claude_subscription_token",
        "github.com",
        false,
    )
    .await;
    credential(pool, alice, "anthropic_api_key", "github.com", false).await;
    credential(pool, alice, "anthropic_api_key", "old.example", true).await;
    credential(pool, bob, "codex_api_key", "github.com", true).await;
    credential(pool, bob, "github_pat", "github.com", false).await;
    let app = credential(pool, bob, "github_app", "github.com", false).await;
    sqlx::query("INSERT INTO credential_use (credential_id, job_id) VALUES ($1, 'j1'), ($2, 'j2')")
        .bind(claude)
        .bind(app)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO credential_audit (user_id, host, kind, action, outcome) \
         VALUES ($1, 'github.com', 'claude_subscription_token', 'put', 'stored')",
    )
    .bind(alice)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_app_mint \
         (mint_id, attempt_id, credential_id, job_id, repo, installation_id, requested_permissions, outcome) \
         VALUES (gen_random_uuid(), gen_random_uuid(), $1, 'j2', 'o/r', '42', 'contents:read', 'attempt')",
    )
    .bind(app)
    .execute(pool)
    .await
    .unwrap();
    Seed {
        alice,
        bob,
        claude,
        app,
    }
}

const SNAPSHOT: &str = "SELECT \
    (SELECT jsonb_agg(jsonb_build_array(id, user_id, kind, host, ciphertext, key_id, fingerprint, \
        tombstoned_at, created_at) ORDER BY id) FROM credentials)::text, \
    (SELECT jsonb_agg(to_jsonb(u) ORDER BY id) FROM credential_use u)::text, \
    (SELECT jsonb_agg(to_jsonb(a) ORDER BY id) FROM credential_audit a)::text, \
    (SELECT jsonb_agg(to_jsonb(m) ORDER BY id) FROM github_app_mint m)::text";

async fn snapshot(pool: &PgPool) -> (String, String, String, String) {
    sqlx::query_as(SNAPSHOT).fetch_one(pool).await.unwrap()
}

#[sqlx::test(migrations = false)]
async fn existing_rows_survive_as_default_members(pool: PgPool) {
    seed(&pool).await;
    let before = snapshot(&pool).await;
    migrate_all(&pool).await;
    assert_eq!(snapshot(&pool).await, before);
    let shape: Vec<(String, i16, Option<String>)> =
        sqlx::query_as("SELECT label, priority, last_picked_at::text FROM credentials ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(shape.len(), 6);
    for row in shape {
        assert_eq!(row, ("default".to_owned(), 100, None));
    }
}

#[sqlx::test(migrations = false)]
async fn pools_cover_live_agent_kinds_only(pool: PgPool) {
    let s = seed(&pool).await;
    migrate_all(&pool).await;
    let pools: Vec<(i64, String)> =
        sqlx::query_as("SELECT user_id, kind FROM credential_pools ORDER BY user_id, kind")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        pools,
        vec![
            (s.alice, "anthropic_api_key".to_owned()),
            (s.alice, "claude_subscription_token".to_owned()),
        ]
    );
    let err = sqlx::query("INSERT INTO credential_pools (user_id, kind) VALUES ($1, 'github_pat')")
        .bind(s.bob)
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        constraint(&err).as_deref(),
        Some("credential_pools_kind_check")
    );
}

#[sqlx::test(migrations = false)]
async fn label_is_unique_per_user_kind_host(pool: PgPool) {
    let s = seed(&pool).await;
    migrate_all(&pool).await;
    let insert = "INSERT INTO credentials \
        (user_id, kind, shape, ciphertext, key_id, fingerprint, label) \
        VALUES ($1, 'claude_subscription_token', 'static_secret', '\\x00', 'k1', 'fp', $2)";
    sqlx::query(insert)
        .bind(s.alice)
        .bind("second")
        .execute(&pool)
        .await
        .unwrap();
    let err = sqlx::query(insert)
        .bind(s.alice)
        .bind("default")
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        constraint(&err).as_deref(),
        Some("credentials_user_kind_host_key")
    );
}

const LIMIT_INSERT: &str = "INSERT INTO credential_limits \
    (credential_id, \"window\", status, utilization, observed_at, source, reason) \
    VALUES ($1, $2, $3, $4, now(), $5, $6)";

async fn limit(
    pool: &PgPool,
    id: i64,
    fields: (&str, &str, Option<i16>, &str, &str),
) -> Result<(), sqlx::Error> {
    let (window, status, utilization, source, reason) = fields;
    sqlx::query(LIMIT_INSERT)
        .bind(id)
        .bind(window)
        .bind(status)
        .bind(utilization)
        .bind(source)
        .bind(reason)
        .execute(pool)
        .await
        .map(drop)
}

#[sqlx::test(migrations = false)]
async fn limit_checks_refuse_out_of_set_values(pool: PgPool) {
    let s = seed(&pool).await;
    migrate_all(&pool).await;
    let cases = [
        (
            ("hourly", "ok", None, "header", "none"),
            "credential_limits_window_check",
        ),
        (
            ("five_hour", "paused", None, "header", "none"),
            "credential_limits_status_check",
        ),
        (
            ("five_hour", "ok", None, "guess", "none"),
            "credential_limits_source_check",
        ),
        (
            ("five_hour", "ok", None, "header", "busy"),
            "credential_limits_reason_check",
        ),
        (
            ("five_hour", "ok", Some(-1), "header", "none"),
            "credential_limits_utilization_check",
        ),
        (
            ("five_hour", "ok", Some(10001), "header", "none"),
            "credential_limits_utilization_check",
        ),
    ];
    for (fields, name) in cases {
        let err = limit(&pool, s.claude, fields).await.unwrap_err();
        assert_eq!(constraint(&err).as_deref(), Some(name));
    }
    limit(
        &pool,
        s.claude,
        ("five_hour", "ok", Some(0), "header", "none"),
    )
    .await
    .unwrap();
    limit(
        &pool,
        s.claude,
        ("seven_day", "exhausted", Some(10000), "manual", "cooldown"),
    )
    .await
    .unwrap();
}

#[sqlx::test(migrations = false)]
async fn jobs_gain_requeue_columns(pool: PgPool) {
    seed(&pool).await;
    job(&pool, "j-old").await;
    migrate_all(&pool).await;
    job(&pool, "j-new").await;
    let rows: Vec<(String, i16, Option<String>)> = sqlx::query_as(
        "SELECT job_id, credential_requeues, not_before::text FROM jobs ORDER BY job_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![("j-new".to_owned(), 0, None), ("j-old".to_owned(), 0, None)]
    );
}

#[sqlx::test(migrations = false)]
async fn tombstone_and_mint_history_triggers_still_fire(pool: PgPool) {
    let s = seed(&pool).await;
    migrate_all(&pool).await;
    let err = sqlx::query("DELETE FROM credentials WHERE id = $1")
        .bind(s.app)
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some("23001"));
    assert!(err.to_string().contains("mint history"));
    let err = sqlx::query(
        "UPDATE credentials SET tombstoned_at = NULL WHERE tombstoned_at IS NOT NULL AND kind = 'codex_api_key'",
    )
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some("23001"));
    assert!(err.to_string().contains("cannot be restored"));
}
