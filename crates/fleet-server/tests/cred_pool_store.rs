//! Credential pool membership tests (ADR-0086). They need a Postgres superuser URL in
//! `DATABASE_URL`, which `#[sqlx::test]` reads to create one database per test.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_core::pool::{CredentialLabel, MAX_POOL_SIZE};
use fleet_proto::v1::PutCredentialRequest;
use fleet_server::cred::api::{DEFAULT_PRIORITY, ERR_PRIORITY_UNSUPPORTED};
use fleet_server::cred::github::{GithubApi, GithubError, GithubUser};
use fleet_server::cred::store::{
    CredentialStore, CredentialSummary, ERR_FORGE_LABEL, ERR_POOL_FULL, StoreError,
};
use fleet_server::cred::{CredentialService, FileSealer};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::Code;

const ANT: &str = "sk-ant-api03-abcdefghijklmnopqrstuv";
const CODEX: &str = "sk-abcdefghijklmnopqrstuvwxyz0123";
const PAT: &str = "github_pat_11ABCDEFG0abcdefghijklmnop";
const FGJ: &str = "0123456789abcdef0123456789abcdef01234567";
const FGJ_HOST: &str = "git.example.com";
const FGJ_REPO: &str = "https://git.example.com/org/repo.git";
const STATIC: CredentialShape = CredentialShape::StaticSecret;
const ANTHROPIC: CredentialKind = CredentialKind::AnthropicApiKey;

static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

fn creds(pool: &PgPool) -> CredentialStore {
    let path = std::env::temp_dir().join(format!(
        "fleet-cred-pool-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap()))
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn label(text: &str) -> CredentialLabel {
    CredentialLabel::new(text).unwrap()
}

fn ant(n: usize) -> String {
    format!("{ANT}{n:04}")
}

async fn put(
    store: &CredentialStore,
    user_id: i64,
    kind: CredentialKind,
    name: &str,
    value: &str,
) -> Result<CredentialSummary, StoreError> {
    store
        .put_labelled(
            user_id,
            "",
            kind,
            Some(&label(name)),
            STATIC,
            Secret::new(value.into()),
            None,
            None,
        )
        .await
}

async fn live(pool: &PgPool, user_id: i64, kind: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM credentials WHERE user_id = $1 AND kind = $2 AND tombstoned_at IS NULL",
    )
    .bind(user_id)
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn fill(store: &CredentialStore, user_id: i64, n: usize) {
    for i in 0..n {
        put(store, user_id, ANTHROPIC, &format!("k{i}"), &ant(i))
            .await
            .unwrap();
    }
}

#[sqlx::test]
async fn put_with_an_existing_label_replaces_the_same_id(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    let first = put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap();
    let second = put(&store, alice, ANTHROPIC, "work", &ant(2))
        .await
        .unwrap();
    assert_eq!(first.id, second.id);
    assert_ne!(first.fingerprint, second.fingerprint);
    assert_eq!(second.label, "work");
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 1);
}

#[sqlx::test]
async fn put_with_a_new_label_adds_a_member(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    let a = put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap();
    let b = put(&store, alice, ANTHROPIC, "home", &ant(2))
        .await
        .unwrap();
    assert_ne!(a.id, b.id);
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 2);
    let labels: Vec<String> = store
        .list(alice)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.label)
        .collect();
    assert_eq!(labels, vec!["work".to_owned(), "home".to_owned()]);
}

#[sqlx::test]
async fn the_ninth_live_member_is_refused_with_a_fixed_error(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    fill(&store, alice, MAX_POOL_SIZE).await;
    let err = put(&store, alice, ANTHROPIC, "ninth", &ant(99))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::PoolFull));
    assert_eq!(err.to_string(), ERR_POOL_FULL);
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(
        live(&pool, alice, "anthropic_api_key").await,
        i64::try_from(MAX_POOL_SIZE).unwrap()
    );
}

#[test]
fn the_pool_full_message_names_the_shared_cap() {
    assert!(ERR_POOL_FULL.contains(&MAX_POOL_SIZE.to_string()));
}

#[sqlx::test]
async fn a_shrunk_cap_takes_cap_members_and_refuses_one_more(pool: PgPool) {
    let store = creds(&pool).with_pool_cap(3);
    let alice = user(&pool, "alice").await;
    fill(&store, alice, 2).await;
    put(&store, alice, ANTHROPIC, "third", &ant(3))
        .await
        .unwrap();
    let err = put(&store, alice, ANTHROPIC, "fourth", &ant(4))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::PoolFull));
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 3);
}

#[sqlx::test]
async fn a_full_pool_still_replaces_an_existing_label(pool: PgPool) {
    let store = creds(&pool).with_pool_cap(2);
    let alice = user(&pool, "alice").await;
    fill(&store, alice, 2).await;
    put(&store, alice, ANTHROPIC, "k1", &ant(7)).await.unwrap();
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 2);
}

#[sqlx::test]
async fn the_cap_counts_one_user_and_kind(pool: PgPool) {
    let store = creds(&pool).with_pool_cap(1);
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap();
    put(&store, bob, ANTHROPIC, "work", &ant(2)).await.unwrap();
    put(&store, alice, CredentialKind::CodexApiKey, "work", CODEX)
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_tombstone_frees_a_slot(pool: PgPool) {
    let store = creds(&pool).with_pool_cap(2);
    let alice = user(&pool, "alice").await;
    fill(&store, alice, 2).await;
    sqlx::query("UPDATE credentials SET tombstoned_at = now() WHERE label = 'k0'")
        .execute(&pool)
        .await
        .unwrap();
    put(&store, alice, ANTHROPIC, "fresh", &ant(5))
        .await
        .unwrap();
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 2);
}

#[sqlx::test]
async fn a_delete_frees_a_slot(pool: PgPool) {
    let store = creds(&pool).with_pool_cap(2);
    let alice = user(&pool, "alice").await;
    fill(&store, alice, 2).await;
    let first = store.list(alice).await.unwrap()[0].id;
    store.delete(alice, first).await.unwrap();
    put(&store, alice, ANTHROPIC, "fresh", &ant(5))
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_forge_kind_refuses_a_non_default_label(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    let err = put(&store, alice, CredentialKind::GithubPat, "work", PAT)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::ForgeLabel));
    assert_eq!(err.to_string(), ERR_FORGE_LABEL);
    assert_eq!(err.code(), Code::InvalidArgument);
    assert_eq!(live(&pool, alice, "github_pat").await, 0);
}

#[sqlx::test]
async fn a_forge_kind_keeps_one_credential_per_host(pool: PgPool) {
    let store = creds(&pool).with_pool_cap(1);
    let alice = user(&pool, "alice").await;
    let a = put(&store, alice, CredentialKind::GithubPat, "default", PAT)
        .await
        .unwrap();
    let b = store
        .put(
            alice,
            CredentialKind::GithubPat,
            STATIC,
            Secret::new(PAT.into()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(a.id, b.id);
    assert_eq!(b.label, "default");
    assert_eq!(live(&pool, alice, "github_pat").await, 1);
    let pools: i64 = sqlx::query_scalar("SELECT count(*) FROM credential_pools")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pools, 0);
}

#[sqlx::test]
async fn the_first_add_creates_the_pool_row(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap();
    let kinds: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM credential_pools WHERE user_id = $1")
            .bind(alice)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(kinds, vec!["anthropic_api_key".to_owned()]);
}

#[sqlx::test]
async fn a_duplicate_label_for_one_user_and_kind_is_refused(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap();
    let dup = sqlx::query(
        "INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint, host, label) \
         VALUES ($1, 'anthropic_api_key', 'static_secret', '\\x'::bytea, 'k1', 'fp', 'github.com', 'work')",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(
        dup.as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref(),
        Some("23505")
    );
    put(&store, bob, ANTHROPIC, "work", &ant(2)).await.unwrap();
    put(&store, alice, CredentialKind::CodexApiKey, "work", CODEX)
        .await
        .unwrap();
}

async fn waits_for_pool_lock<F>(pool: &PgPool, user_id: i64, work: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    sqlx::query("INSERT INTO credential_pools (user_id, kind) VALUES ($1, 'anthropic_api_key') ON CONFLICT DO NOTHING")
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    let mut hold = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT 1 FROM credential_pools WHERE user_id = $1 AND kind = 'anthropic_api_key' FOR UPDATE",
    )
    .bind(user_id)
    .execute(&mut *hold)
    .await
    .unwrap();
    let task = tokio::spawn(work);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !task.is_finished(),
        "the write did not wait for the pool row"
    );
    hold.rollback().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[sqlx::test]
async fn an_add_waits_for_the_pool_row_lock(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    waits_for_pool_lock(&pool, alice, async move {
        put(&store, alice, ANTHROPIC, "work", &ant(1))
            .await
            .unwrap();
    })
    .await;
}

#[sqlx::test]
async fn a_delete_waits_for_the_pool_row_lock(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    let id = put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap()
        .id;
    waits_for_pool_lock(&pool, alice, async move {
        store.delete(alice, id).await.unwrap();
    })
    .await;
}

#[sqlx::test]
async fn the_user_cap_counts_each_label_of_an_agent_pool(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let store = CredentialStore::with_limit(pool.clone(), creds_sealer(), 2);
    put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap();
    put(&store, alice, ANTHROPIC, "home", &ant(2))
        .await
        .unwrap();
    put(&store, alice, ANTHROPIC, "home", &ant(3))
        .await
        .unwrap();
    let err = put(&store, alice, ANTHROPIC, "third", &ant(4))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::TooMany));
}

#[sqlx::test]
async fn the_user_cap_lets_a_forge_kind_replace_itself(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let store = CredentialStore::with_limit(pool.clone(), creds_sealer(), 2);
    put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap();
    put(&store, alice, CredentialKind::GithubPat, "default", PAT)
        .await
        .unwrap();
    put(&store, alice, CredentialKind::GithubPat, "default", PAT)
        .await
        .unwrap();
    let err = put(&store, alice, ANTHROPIC, "home", &ant(2))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::TooMany));
}

fn creds_sealer() -> Arc<dyn fleet_server::cred::seal::Sealer> {
    let path = std::env::temp_dir().join(format!(
        "fleet-cred-pool-s-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    Arc::new(sealer.unwrap())
}

async fn running_forgejo_job(pool: &PgPool, user_id: i64) {
    Store::new(pool.clone()).migrate().await.unwrap();
    sqlx::query(
        "INSERT INTO jobs (job_id, idempotency_key, prompt, repo, base_ref, branch, open_pr, user_id, agent) \
         VALUES ('j1', 'k1', 'p', $1, 'main', 'swarm/x', false, $2, 'claude')",
    )
    .bind(FGJ_REPO)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE jobs SET state = 'RUNNING', attempt = 1, box = 'alpha', \
         lease_expires_at = now() + interval '1 hour' WHERE job_id = 'j1'",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn forgejo_world(pool: &PgPool) -> (CredentialStore, i64) {
    let store = creds(pool);
    let alice = user(pool, "alice").await;
    sqlx::query("INSERT INTO git_hosts (host, kind) VALUES ($1, 'forgejo')")
        .bind(FGJ_HOST)
        .execute(pool)
        .await
        .unwrap();
    put(&store, alice, ANTHROPIC, "work", &ant(1))
        .await
        .unwrap();
    put(&store, alice, ANTHROPIC, "home", &ant(2))
        .await
        .unwrap();
    store
        .put_for_host(
            alice,
            FGJ_HOST,
            CredentialKind::ForgejoPat,
            STATIC,
            Secret::new(FGJ.into()),
            None,
            None,
        )
        .await
        .unwrap();
    running_forgejo_job(pool, alice).await;
    (store, alice)
}

#[sqlx::test]
async fn a_forgejo_release_finds_the_default_pat_beside_a_two_label_pool(pool: PgPool) {
    let (store, _) = forgejo_world(&pool).await;
    let release = store.release_for_job("j1", 1, "alpha").await.unwrap();
    assert!(
        release
            .host
            .forgejo
            .is_some_and(|c| c.value.expose() == FGJ.as_bytes())
    );
}

#[sqlx::test]
async fn a_forgejo_release_ignores_a_pat_row_with_another_label(pool: PgPool) {
    let (store, _) = forgejo_world(&pool).await;
    sqlx::query("UPDATE credentials SET label = 'stray' WHERE kind = 'forgejo_pat'")
        .execute(&pool)
        .await
        .unwrap();
    let err = store.release_for_job("j1", 1, "alpha").await.unwrap_err();
    assert!(matches!(err, StoreError::NoHostCredential));
}

struct NoGithub;

#[tonic::async_trait]
impl GithubApi for NoGithub {
    async fn user(&self, _token: &Secret) -> Result<GithubUser, GithubError> {
        Err(GithubError::Unavailable)
    }
}

fn request(kind: &str, value: &str, name: Option<&str>) -> PutCredentialRequest {
    PutCredentialRequest {
        kind: kind.to_owned(),
        shape: STATIC.wire_name().to_owned(),
        value: value.to_owned(),
        label: name.map(str::to_owned),
        ..PutCredentialRequest::default()
    }
}

#[sqlx::test]
async fn list_credentials_shows_a_non_default_label_and_the_priority(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    let put = service
        .put(alice, request("anthropic_api_key", ANT, Some("work")))
        .await
        .unwrap();
    assert_eq!(put.label.as_deref(), Some("work"));
    service
        .put(alice, request("codex_api_key", CODEX, None))
        .await
        .unwrap();
    let listed = service.list(alice).await.unwrap().credentials;
    let shown: Vec<(Option<String>, Option<u32>)> =
        listed.into_iter().map(|c| (c.label, c.priority)).collect();
    assert_eq!(
        shown,
        vec![
            (Some("work".to_owned()), Some(100)),
            (Some("default".to_owned()), Some(100)),
        ]
    );
}

#[sqlx::test]
async fn put_credential_refuses_a_bad_label_without_echoing_it(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    let err = service
        .put(alice, request("anthropic_api_key", ANT, Some(" evil\u{7}")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(!err.message().contains("evil"));
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 0);
}

#[sqlx::test]
async fn put_credential_refuses_a_non_default_priority_without_writing(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    for priority in [0, 99, 101, u32::MAX] {
        let err = service
            .put(
                alice,
                PutCredentialRequest {
                    priority: Some(priority),
                    ..request("anthropic_api_key", ANT, Some("work"))
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
        assert_eq!(err.message(), ERR_PRIORITY_UNSUPPORTED);
        assert_eq!(live(&pool, alice, "anthropic_api_key").await, 0);
    }
}

#[sqlx::test]
async fn put_credential_accepts_no_priority_and_the_default(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    service
        .put(alice, request("anthropic_api_key", &ant(1), Some("a")))
        .await
        .unwrap();
    service
        .put(
            alice,
            PutCredentialRequest {
                priority: Some(DEFAULT_PRIORITY),
                ..request("anthropic_api_key", &ant(2), Some("b"))
            },
        )
        .await
        .unwrap();
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 2);
}

#[test]
fn the_default_priority_matches_the_column_default() {
    assert_eq!(DEFAULT_PRIORITY, 100);
}

#[sqlx::test]
async fn put_credential_answers_a_full_pool_with_the_fixed_message(pool: PgPool) {
    let service = CredentialService::new(creds(&pool).with_pool_cap(1), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    service
        .put(alice, request("anthropic_api_key", &ant(1), Some("a")))
        .await
        .unwrap();
    let err = service
        .put(alice, request("anthropic_api_key", &ant(2), Some("b")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(err.message(), ERR_POOL_FULL);
}
