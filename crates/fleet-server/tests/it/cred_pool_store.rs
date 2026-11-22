//! Credential pool membership tests (ADR-0086). They need a Postgres superuser URL in
//! `DATABASE_URL`, which `#[sqlx::test]` reads to create one database per test.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_core::pool::{CredentialLabel, MAX_POOL_SIZE};
use fleet_proto::v1::{
    CredentialPoolMember, DeleteCredentialRequest, EnableCredentialRequest, LimitReason,
    LimitSource, LimitStatus, LimitWindow, PutCredentialRequest,
};
use fleet_server::cred::api::{
    DEFAULT_PRIORITY, ERR_INVALID_LABEL, ERR_INVALID_PRIORITY, MAX_PRIORITY,
};
use fleet_server::cred::clock::ManualClock;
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
async fn put_credential_refuses_a_priority_above_the_max_without_writing(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    for priority in [MAX_PRIORITY + 1, u32::MAX] {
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
        assert_eq!(err.message(), ERR_INVALID_PRIORITY);
        assert!(!err.message().contains(&priority.to_string()));
        assert_eq!(live(&pool, alice, "anthropic_api_key").await, 0);
    }
    for (n, priority) in [0, MAX_PRIORITY].into_iter().enumerate() {
        let info = service
            .put(
                alice,
                PutCredentialRequest {
                    priority: Some(priority),
                    ..request("anthropic_api_key", &ant(n), Some(&format!("p{n}")))
                },
            )
            .await
            .unwrap();
        assert_eq!(info.priority, Some(priority));
    }
}

fn listed_priority(reply: &fleet_proto::v1::ListCredentialsReply, id: u64) -> Option<u32> {
    reply
        .credentials
        .iter()
        .find(|c| c.id == id)
        .and_then(|c| c.priority)
}

fn pooled(reply: &fleet_proto::v1::ListCredentialPoolsReply, id: u64) -> &CredentialPoolMember {
    reply
        .pools
        .iter()
        .flat_map(|p| p.members.iter())
        .find(|m| m.credential.as_ref().is_some_and(|c| c.id == id))
        .unwrap()
}

#[sqlx::test]
async fn put_credential_round_trips_a_non_default_priority(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    let info = service
        .put(
            alice,
            PutCredentialRequest {
                priority: Some(7),
                ..request("anthropic_api_key", ANT, Some("work"))
            },
        )
        .await
        .unwrap();
    assert_eq!(info.priority, Some(7));
    let listed = service.list(alice).await.unwrap();
    assert_eq!(listed_priority(&listed, info.id), Some(7));
    let pools = service.pools(alice).await.unwrap();
    let member = pooled(&pools, info.id);
    assert_eq!(member.credential.as_ref().unwrap().priority, Some(7));
}

#[sqlx::test]
async fn put_credential_replace_by_label_updates_the_priority(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    let with = |value: &str, priority: Option<u32>| PutCredentialRequest {
        priority,
        ..request("anthropic_api_key", value, Some("work"))
    };
    let first = service.put(alice, with(&ant(1), Some(7))).await.unwrap();
    let second = service.put(alice, with(&ant(2), Some(3))).await.unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(second.priority, Some(3));
    let listed = service.list(alice).await.unwrap();
    assert_eq!(listed_priority(&listed, first.id), Some(3));
    let pools = service.pools(alice).await.unwrap();
    assert_eq!(
        pooled(&pools, first.id)
            .credential
            .as_ref()
            .unwrap()
            .priority,
        Some(3)
    );
    let kept = service.put(alice, with(&ant(3), None)).await.unwrap();
    assert_eq!(kept.priority, Some(3));
    let fresh = service
        .put(alice, request("anthropic_api_key", &ant(4), Some("home")))
        .await
        .unwrap();
    assert_eq!(fresh.priority, Some(DEFAULT_PRIORITY));
}

#[sqlx::test]
async fn put_credential_refuses_every_hostile_label_at_the_boundary(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    let long = "a".repeat(65);
    let multibyte = "\u{e9}".repeat(33);
    let hostile: [&str; 16] = [
        "",
        " lead",
        "trail ",
        "a\rb",
        "a\r\nb",
        "a\nb",
        "a\u{85}b",
        "a\u{2028}b",
        "a\u{200b}b",
        "a\tb",
        "a\u{0}b",
        "caf\u{e9}",
        "\u{ff57}ork",
        "a\u{7f}b",
        &long,
        &multibyte,
    ];
    for label in hostile {
        let err = service
            .put(alice, request("anthropic_api_key", ANT, Some(label)))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{label:?}");
        assert_eq!(err.message(), ERR_INVALID_LABEL, "{label:?}");
    }
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 0);
    let ok = "a".repeat(64);
    for label in ["user@host", "a\\b", "[::1]", "Work Key", "x", ok.as_str()] {
        service
            .put(alice, request("anthropic_api_key", ANT, Some(label)))
            .await
            .unwrap();
    }
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 6);
}

const NOW_MS: u64 = 1_800_000_000_000;
const OBSERVED_MS: i64 = 1_799_999_940_000;
const RESET_MS: i64 = 1_800_003_600_000;

async fn seed_window(pool: &PgPool, id: u64, window: &str, status: &str, full: bool) {
    let (remaining, utilization, reset) = if full {
        (Some(42_i64), Some(9_000_i16), Some(RESET_MS))
    } else {
        (None, None, None)
    };
    sqlx::query(
        "INSERT INTO credential_limits (credential_id, \"window\", status, remaining, \"limit\", \
         utilization, reset_at, observed_at, source, reason) VALUES ($1, $2, $3, $4, NULL, $5, \
         to_timestamp($6::bigint / 1000.0), to_timestamp($7::bigint / 1000.0), 'header', $8)",
    )
    .bind(i64::try_from(id).unwrap())
    .bind(window)
    .bind(status)
    .bind(remaining)
    .bind(utilization)
    .bind(reset)
    .bind(OBSERVED_MS)
    .bind(if status == "disabled" {
        "auth_failed"
    } else {
        "none"
    })
    .execute(pool)
    .await
    .unwrap();
}

fn clocked(pool: &PgPool) -> CredentialService {
    let store = creds(pool).with_clock(Arc::new(ManualClock::at_ms(NOW_MS)));
    CredentialService::new(store, Arc::new(NoGithub))
}

#[sqlx::test]
async fn list_credential_pools_groups_members_with_window_state_and_age(pool: PgPool) {
    let service = clocked(&pool);
    let alice = user(&pool, "alice").await;
    let put =
        |kind: &str, value: &str, name: Option<&str>, priority: Option<u32>| PutCredentialRequest {
            priority,
            ..request(kind, value, name)
        };
    let late = service
        .put(
            alice,
            put("anthropic_api_key", &ant(1), Some("late"), Some(50)),
        )
        .await
        .unwrap();
    let early = service
        .put(
            alice,
            put("anthropic_api_key", &ant(2), Some("early"), Some(5)),
        )
        .await
        .unwrap();
    let codex = service
        .put(alice, put("codex_api_key", CODEX, None, None))
        .await
        .unwrap();
    seed_window(&pool, early.id, "five_hour", "warning", true).await;
    seed_window(&pool, early.id, "seven_day", "ok", false).await;
    let reply = service.pools(alice).await.unwrap();
    let kinds: Vec<&str> = reply.pools.iter().map(|p| p.kind.as_str()).collect();
    assert_eq!(kinds, vec!["anthropic_api_key", "codex_api_key"]);
    let ids: Vec<u64> = reply.pools[0]
        .members
        .iter()
        .map(|m| m.credential.as_ref().unwrap().id)
        .collect();
    assert_eq!(ids, vec![early.id, late.id]);
    let member = pooled(&reply, early.id);
    let info = member.credential.as_ref().unwrap();
    assert_eq!(info.label.as_deref(), Some("early"));
    assert_eq!(info.priority, Some(5));
    assert_eq!(info.fingerprint, early.fingerprint);
    assert_eq!(member.windows.len(), 2);
    let full = &member.windows[0];
    assert_eq!(full.window, i32::from(LimitWindow::FiveHour));
    assert_eq!(full.status, i32::from(LimitStatus::Warning));
    assert_eq!(full.remaining, Some(42));
    assert_eq!(full.utilization_bp, Some(9_000));
    assert_eq!(full.reset_at_ms, Some(u64::try_from(RESET_MS).unwrap()));
    assert_eq!(full.observed_at_ms, u64::try_from(OBSERVED_MS).unwrap());
    assert_eq!(full.age_ms, 60_000);
    assert_eq!(full.source, i32::from(LimitSource::Header));
    assert_eq!(full.reason, i32::from(LimitReason::None));
    let bare = &member.windows[1];
    assert_eq!(bare.window, i32::from(LimitWindow::SevenDay));
    assert_eq!(bare.remaining, None);
    assert_eq!(bare.utilization_bp, None);
    assert_eq!(bare.reset_at_ms, None);
    assert_eq!(bare.age_ms, 60_000);
    assert_eq!(pooled(&reply, late.id).windows.len(), 0);
    assert_eq!(pooled(&reply, codex.id).windows.len(), 0);
}

#[sqlx::test]
async fn list_credential_pools_leaves_out_forge_kinds(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    sqlx::query("INSERT INTO git_hosts (host, kind) VALUES ($1, 'forgejo')")
        .bind(FGJ_HOST)
        .execute(&pool)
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
    let service = CredentialService::new(store, Arc::new(NoGithub));
    assert_eq!(service.pools(alice).await.unwrap().pools.len(), 0);
}

#[sqlx::test]
async fn list_credential_pools_never_shows_another_users_member(pool: PgPool) {
    let service = clocked(&pool);
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let theirs = service
        .put(alice, request("anthropic_api_key", ANT, Some("work")))
        .await
        .unwrap();
    seed_window(&pool, theirs.id, "five_hour", "ok", true).await;
    let reply = service.pools(bob).await.unwrap();
    assert_eq!(reply.pools.len(), 0);
    assert_eq!(service.pools(alice).await.unwrap().pools.len(), 1);
}

async fn window_status(pool: &PgPool, id: u64) -> String {
    sqlx::query_scalar("SELECT status FROM credential_limits WHERE credential_id = $1")
        .bind(i64::try_from(id).unwrap())
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn events(pool: &PgPool, id: u64) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM credential_limit_events WHERE credential_id = $1")
        .bind(i64::try_from(id).unwrap())
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn enable_credential_clears_disabled_and_answers_the_member(pool: PgPool) {
    let service = clocked(&pool);
    let alice = user(&pool, "alice").await;
    let info = service
        .put(alice, request("anthropic_api_key", ANT, Some("work")))
        .await
        .unwrap();
    seed_window(&pool, info.id, "five_hour", "disabled", false).await;
    let reply = service
        .enable(alice, &EnableCredentialRequest { id: info.id })
        .await
        .unwrap();
    let member = reply.member.unwrap();
    assert_eq!(member.credential.unwrap().id, info.id);
    assert_eq!(member.windows.len(), 1);
    assert_eq!(member.windows[0].status, i32::from(LimitStatus::Ok));
    assert_eq!(member.windows[0].source, i32::from(LimitSource::Manual));
    assert_eq!(member.windows[0].observed_at_ms, NOW_MS);
    assert_eq!(member.windows[0].age_ms, 0);
    assert_eq!(window_status(&pool, info.id).await, "ok");
    assert_eq!(events(&pool, info.id).await, 1);
}

#[sqlx::test]
async fn enable_credential_refuses_another_users_member_without_clearing(pool: PgPool) {
    let service = clocked(&pool);
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let theirs = service
        .put(alice, request("anthropic_api_key", ANT, Some("work")))
        .await
        .unwrap();
    seed_window(&pool, theirs.id, "five_hour", "disabled", false).await;
    let foreign = service
        .enable(bob, &EnableCredentialRequest { id: theirs.id })
        .await
        .unwrap_err();
    let missing = service
        .enable(
            bob,
            &EnableCredentialRequest {
                id: theirs.id + 1000,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(foreign.code(), Code::NotFound);
    assert_eq!(foreign.message(), "credential not found");
    assert_eq!(missing.code(), foreign.code());
    assert_eq!(missing.message(), foreign.message());
    assert_eq!(window_status(&pool, theirs.id).await, "disabled");
    assert_eq!(events(&pool, theirs.id).await, 0);
}

#[sqlx::test]
async fn enable_credential_refuses_a_forge_kind(pool: PgPool) {
    let store = creds(&pool);
    let alice = user(&pool, "alice").await;
    sqlx::query("INSERT INTO git_hosts (host, kind) VALUES ($1, 'forgejo')")
        .bind(FGJ_HOST)
        .execute(&pool)
        .await
        .unwrap();
    let forge = store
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
    let service = CredentialService::new(store, Arc::new(NoGithub));
    let err = service
        .enable(
            alice,
            &EnableCredentialRequest {
                id: u64::try_from(forge.id).unwrap(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(err.message(), "credential not found");
}

#[sqlx::test]
async fn delete_credential_removes_one_labelled_member_and_refuses_another_user(pool: PgPool) {
    let service = CredentialService::new(creds(&pool), Arc::new(NoGithub));
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let work = service
        .put(alice, request("anthropic_api_key", &ant(1), Some("work")))
        .await
        .unwrap();
    let home = service
        .put(alice, request("anthropic_api_key", &ant(2), Some("home")))
        .await
        .unwrap();
    let by = |id: u64| DeleteCredentialRequest {
        id,
        host: String::new(),
    };
    let err = service.delete(bob, &by(work.id)).await.unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(err.message(), "credential not found");
    assert_eq!(live(&pool, alice, "anthropic_api_key").await, 2);
    service.delete(alice, &by(work.id)).await.unwrap();
    let left: Vec<String> = service
        .list(alice)
        .await
        .unwrap()
        .credentials
        .into_iter()
        .filter_map(|c| c.label)
        .collect();
    assert_eq!(left, vec!["home".to_owned()]);
    assert_eq!(
        pooled(&service.pools(alice).await.unwrap(), home.id)
            .windows
            .len(),
        0
    );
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
