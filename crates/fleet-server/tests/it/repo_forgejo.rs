//! A Forgejo repository added through `RepoService`: the stored `forgejo_pat` is opened for the
//! exact `(user, host)`, an expired one is ignored, the host row decides the forge and the
//! address flags, and the request reaches the forge with the token. The tests need a Postgres
//! superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_proto::v1::{AddRepoRequest, RepoInfo};
use fleet_server::config::{Forge, RepoHosts};
use fleet_server::cred::forge_verify::{ForgejoVerifier, PgHostDirectory};
use fleet_server::cred::https::{FetchError, ForgeGet, ForgeReply, ForgeTransport};
use fleet_server::cred::repo_store::RepoStore;
use fleet_server::cred::repo_verify::RepoVerifiers;
use fleet_server::cred::store::CredentialStore;
use fleet_server::cred::{FileSealer, RepoService};
use fleet_server::store::Store;
use sqlx::PgPool;

const TOKEN: &str = "0123456789abcdef0123456789abcdef01234567";
const HOST: &str = "git.example.org";
const OTHER: &str = "git.other.org";

static FILES: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    host: String,
    path: String,
    allow_private: bool,
    approved_ips: Vec<IpAddr>,
    authorization: String,
    sensitive: bool,
}

struct Echo {
    seen: Mutex<Vec<Seen>>,
}

#[tonic::async_trait]
impl ForgeTransport for Echo {
    async fn get(&self, request: &ForgeGet<'_>) -> Result<ForgeReply, FetchError> {
        self.seen.lock().unwrap().push(Seen {
            host: request.host.to_owned(),
            path: request.path.to_owned(),
            allow_private: request.allow_private,
            approved_ips: request.approved_ips.to_vec(),
            authorization: request.authorization.map_or_else(String::new, |value| {
                String::from_utf8_lossy(value.as_bytes()).into_owned()
            }),
            sensitive: request
                .authorization
                .is_some_and(hyper::header::HeaderValue::is_sensitive),
        });
        Ok(ForgeReply {
            status: hyper::StatusCode::OK,
            body: br#"{"permissions":{"push":true}}"#.to_vec(),
            location: None,
        })
    }
}

struct World {
    pool: PgPool,
    creds: CredentialStore,
    repos: RepoService,
    echo: Arc<Echo>,
    user: i64,
}

async fn world(pool: PgPool, operator_hosts: &str) -> World {
    Store::new(pool.clone()).migrate().await.unwrap();
    let path = std::env::temp_dir().join(format!(
        "fleet-repo-forgejo-{}-{}.keys",
        std::process::id(),
        FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    let creds = CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap()));
    for host in [HOST, OTHER] {
        sqlx::query("INSERT INTO git_hosts (host, kind) VALUES ($1, 'forgejo')")
            .bind(host)
            .execute(&pool)
            .await
            .unwrap();
    }
    let user: i64 = sqlx::query_scalar("SELECT bootstrap_user_id()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let echo = Arc::new(Echo {
        seen: Mutex::new(Vec::new()),
    });
    let directory = Arc::new(PgHostDirectory::new(pool.clone()));
    let forgejo = ForgejoVerifier::new(echo.clone(), directory.clone());
    let verifiers = RepoVerifiers::new(RepoHosts::parse(operator_hosts).unwrap())
        .with(Forge::Forgejo, Arc::new(forgejo))
        .with_directory(directory);
    let repos = RepoService::new(
        RepoStore::new(pool.clone(), creds.clone()),
        Arc::new(verifiers),
    );
    World {
        pool,
        creds,
        repos,
        echo,
        user,
    }
}

async fn put(w: &World, host: &str) {
    w.creds
        .put_for_host(
            w.user,
            host,
            CredentialKind::ForgejoPat,
            CredentialShape::StaticSecret,
            Secret::new(TOKEN.to_owned()),
            None,
            None,
        )
        .await
        .unwrap();
}

async fn add(w: &World, repo: &str) -> Result<RepoInfo, tonic::Status> {
    w.repos
        .add(
            w.user,
            &AddRepoRequest {
                repo: repo.to_owned(),
            },
        )
        .await
}

async fn stored(w: &World) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM user_repos")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_forgejo_repo_is_verified_with_the_users_pat_on_the_row_host(pool: PgPool) {
    let w = world(pool, "").await;
    put(&w, HOST).await;
    let info = add(&w, "git.example.org/Octo/Hello").await.unwrap();
    assert_eq!(info.forge_kind, "forgejo");
    assert_eq!(info.path, "octo/hello");
    assert_eq!(info.push, Some(true));
    assert_eq!(
        *w.echo.seen.lock().unwrap(),
        vec![Seen {
            host: HOST.to_owned(),
            path: "/api/v1/repos/octo/hello".to_owned(),
            allow_private: false,
            approved_ips: Vec::new(),
            authorization: format!("token {TOKEN}"),
            sensitive: true,
        }]
    );
    assert_eq!(stored(&w).await, 1);
}

#[sqlx::test]
async fn a_pat_for_another_host_is_never_sent(pool: PgPool) {
    let w = world(pool, "").await;
    put(&w, OTHER).await;
    let err = add(&w, "git.example.org/o/r").await.unwrap_err();
    assert_eq!(err.message(), fleet_proto::PRECONDITION_REPO_NO_CREDENTIAL);
    assert!(w.echo.seen.lock().unwrap().is_empty());
    assert_eq!(stored(&w).await, 0);
}

#[sqlx::test]
async fn an_expired_pat_is_no_credential_without_a_request(pool: PgPool) {
    let w = world(pool, "").await;
    put(&w, HOST).await;
    sqlx::query("UPDATE credentials SET expires_at = now() - interval '1 minute' WHERE host = $1")
        .bind(HOST)
        .execute(&w.pool)
        .await
        .unwrap();
    let err = add(&w, "git.example.org/o/r").await.unwrap_err();
    assert_eq!(err.message(), fleet_proto::PRECONDITION_REPO_NO_CREDENTIAL);
    assert!(w.echo.seen.lock().unwrap().is_empty());
    assert_eq!(stored(&w).await, 0);
}

#[sqlx::test]
async fn a_host_without_a_row_is_not_allowed_host(pool: PgPool) {
    let w = world(pool, "").await;
    put(&w, HOST).await;
    let err = add(&w, "git.unlisted.org/o/r").await.unwrap_err();
    assert_eq!(
        err.message(),
        fleet_proto::PRECONDITION_REPO_NOT_ALLOWED_HOST
    );
    assert!(w.echo.seen.lock().unwrap().is_empty());
    assert_eq!(stored(&w).await, 0);
}

#[sqlx::test]
async fn the_row_kind_and_flags_win_over_the_operator_entry(pool: PgPool) {
    let operator = format!("host={HOST},forge=github,api=https://{HOST}/api/v3,allow_private=true");
    let plain = world(pool.clone(), &operator).await;
    put(&plain, HOST).await;
    add(&plain, "git.example.org/o/r").await.unwrap();
    let seen = plain.echo.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/api/v1/repos/o/r");
    assert!(!seen[0].allow_private);
    assert_eq!(seen[0].approved_ips.len(), 0);
}

#[sqlx::test]
async fn the_approved_addresses_of_the_row_reach_the_transport(pool: PgPool) {
    let w = world(pool, "").await;
    put(&w, HOST).await;
    sqlx::query(
        "UPDATE git_hosts SET allow_private = true, approved_ips = ARRAY['192.168.3.1'::inet] \
         WHERE host = $1",
    )
    .bind(HOST)
    .execute(&w.pool)
    .await
    .unwrap();
    add(&w, "git.example.org/o/r").await.unwrap();
    let ip: IpAddr = "192.168.3.1".parse().unwrap();
    let seen = w.echo.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].allow_private);
    assert_eq!(seen[0].approved_ips, vec![ip]);
}
