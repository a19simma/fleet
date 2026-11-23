//! Schema tests for migration 0075, which removes the agent-credential pool (ADR-0118).
//! They need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use sqlx::PgPool;
use sqlx::migrate::Migrator;
use std::borrow::Cow;

const REMOVAL_VERSION: i64 = 75;

const AGENT_KINDS: [&str; 5] = [
    "anthropic_api_key",
    "claude_subscription_token",
    "codex_api_key",
    "kimi_membership_key",
    "kimi_platform_key",
];

async fn migrate_before(pool: &PgPool) {
    let older: Vec<_> = sqlx::migrate!("./migrations")
        .migrations
        .iter()
        .filter(|m| m.version < REMOVAL_VERSION)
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

async fn login(pool: &PgPool, user_id: i64, name: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO credentials \
         (user_id, kind, shape, ciphertext, key_id, fingerprint, host, label, login_state) \
         VALUES ($1, 'claude_login', 'resident', NULL, NULL, 'fp-login', 'claude', $2, 'ready') \
         RETURNING id",
    )
    .bind(user_id)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

struct Seed {
    alice: i64,
    app: i64,
    login: i64,
    pat: i64,
    forgejo: i64,
}

async fn seed(pool: &PgPool) -> Seed {
    migrate_before(pool).await;
    let alice = user(pool, "alice").await;
    let bob = user(pool, "bob").await;
    for kind in AGENT_KINDS {
        credential(pool, alice, kind, "github.com", false).await;
    }
    credential(pool, bob, "anthropic_api_key", "old.example", true).await;
    let pat = credential(pool, alice, "github_pat", "github.com", false).await;
    let forgejo = credential(pool, alice, "forgejo_pat", "git.example", false).await;
    let app = credential(pool, bob, "github_app", "github.com", false).await;
    let login = login(pool, alice, "work").await;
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
        app,
        login,
        pat,
        forgejo,
    }
}

#[sqlx::test(migrations = false)]
async fn agent_rows_are_deleted_and_forge_and_login_rows_survive(pool: PgPool) {
    let s = seed(&pool).await;
    migrate_all(&pool).await;
    let kept: Vec<(i64, String)> = sqlx::query_as("SELECT id, kind FROM credentials ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        kept,
        vec![
            (s.pat, "github_pat".to_owned()),
            (s.forgejo, "forgejo_pat".to_owned()),
            (s.app, "github_app".to_owned()),
            (s.login, "claude_login".to_owned()),
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn pool_tables_and_columns_are_gone_and_the_kept_ones_remain(pool: PgPool) {
    seed(&pool).await;
    migrate_all(&pool).await;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_name = ANY($1)",
    )
    .bind(vec![
        "credential_pools",
        "credential_limits",
        "credential_limit_events",
        "job_credential_pick",
    ])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(tables.len(), 0, "{tables:?}");
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text FROM information_schema.columns \
         WHERE table_schema = 'public' \
         AND ((table_name = 'credentials' AND column_name = ANY($1)) \
              OR (table_name = 'jobs' AND column_name = 'credential_requeues')) \
         ORDER BY 1, 2",
    )
    .bind(vec!["priority", "last_picked_at", "label", "limited_until"])
    .fetch_all(&pool)
    .await
    .unwrap();
    let want = [
        ("credentials", "label"),
        ("credentials", "limited_until"),
        ("jobs", "credential_requeues"),
    ]
    .map(|(table, column)| (table.to_owned(), column.to_owned()));
    assert_eq!(columns, want);
}

#[sqlx::test(migrations = false)]
async fn the_kind_check_refuses_an_agent_kind(pool: PgPool) {
    let s = seed(&pool).await;
    migrate_all(&pool).await;
    for kind in AGENT_KINDS {
        let err = sqlx::query(
            "INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint) \
             VALUES ($1, $2, 'static_secret', '\\x00', 'k1', 'fp')",
        )
        .bind(s.alice)
        .bind(kind)
        .execute(&pool)
        .await
        .unwrap_err();
        assert_eq!(
            constraint(&err).as_deref(),
            Some("credentials_kind_check"),
            "{kind}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn the_unique_key_and_mint_history_guard_still_hold(pool: PgPool) {
    let s = seed(&pool).await;
    migrate_all(&pool).await;
    let err = sqlx::query(
        "INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint) \
         VALUES ($1, 'github_pat', 'static_secret', '\\x00', 'k1', 'fp')",
    )
    .bind(s.alice)
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(
        constraint(&err).as_deref(),
        Some("credentials_user_kind_host_key")
    );
    let err = sqlx::query("DELETE FROM credentials WHERE id = $1")
        .bind(s.app)
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some("23001"));
    assert!(err.to_string().contains("mint history"));
}
