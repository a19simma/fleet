//! The credentials page over HTTP: session and CSRF gates, owner scoping, the write-only
//! value and the fixed rejection of classic GitHub tokens. The tests need a Postgres
//! superuser URL in `DATABASE_URL` for `#[sqlx::test]` and live in their own binary because
//! each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_core::credential::Secret;
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::capability::Capabilities;
use fleet_server::cred::clock::{Clock, ManualClock};
use fleet_server::cred::github::{GithubApi, GithubError, GithubUser};
use fleet_server::cred::store::CredentialStore;
use fleet_server::cred::{CredentialService, FileSealer, Users};
use fleet_server::service::serve_with_web;
use fleet_server::store::Store;
use fleet_server::web::{SESSION_COOKIE, Web, WebAuth};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tonic::transport::server::TcpIncoming;

const WAIT: Duration = Duration::from_secs(20);
const ORIGIN: &str = "https://fleet.example.com";
const EVIL: &str = "https://evil.example.com";
const PAT: &str = "github_pat_11ABCDEFG0abcdefghijklmnop";
const PAT_B: &str = "github_pat_22ZYXWVUT9zyxwvutsrqponmlk";
const CLASSIC: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
const ANT: &str = "sk-ant-api03-abcdefghijklmnopqrstuv";
const ANT_B: &str = "sk-ant-api03-zyxwvutsrqponmlkjihgfe";
const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
const EXPIRY_MS: i64 = 1_900_000_000_000;
static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
struct FakeGithub {
    answer: Arc<Mutex<Result<GithubUser, GithubError>>>,
    calls: Arc<AtomicUsize>,
}

impl FakeGithub {
    fn ok() -> Self {
        Self {
            answer: Arc::new(Mutex::new(Ok(GithubUser {
                login: "octo".to_owned(),
                expires_at_ms: Some(EXPIRY_MS),
            }))),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn set(&self, answer: Result<GithubUser, GithubError>) {
        *self.answer.lock().unwrap() = answer;
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[tonic::async_trait]
impl GithubApi for FakeGithub {
    async fn user(&self, _token: &Secret) -> Result<GithubUser, GithubError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.answer.lock().unwrap().clone()
    }
}

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn location(&self) -> String {
        self.head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("location")
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_default()
    }
}

struct Session {
    cookie: String,
    csrf: String,
    user_id: i64,
}

struct Harness {
    addr: SocketAddr,
    pool: PgPool,
    github: FakeGithub,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

fn sealer() -> FileSealer {
    let path = std::env::temp_dir().join(format!(
        "fleet-web-cred-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    sealer.unwrap()
}

impl Harness {
    async fn start(pool: PgPool) -> Self {
        Self::start_with(pool, true).await
    }

    async fn start_with(pool: PgPool, configured: bool) -> Self {
        Self::start_full(pool, configured, None).await
    }

    async fn start_at(pool: PgPool, now_ms: u64) -> Self {
        Self::start_full(pool, true, Some(Arc::new(ManualClock::at_ms(now_ms)))).await
    }

    async fn start_full(pool: PgPool, configured: bool, clock: Option<Arc<dyn Clock>>) -> Self {
        let store = Store::new(pool.clone());
        store.migrate().await.unwrap();
        let users = Users::new(pool.clone());
        let github = FakeGithub::ok();
        let mut cred_store = CredentialStore::new(pool.clone(), Arc::new(sealer()));
        if let Some(clock) = clock {
            cred_store = cred_store.with_clock(clock);
        }
        let service = CredentialService::new(cred_store, Arc::new(github.clone()));
        let auth = WebAuth::new(pool.clone(), users, ORIGIN, Some("example.com")).unwrap();
        let web = if configured {
            Web::with_console(auth, Some(service), store.clone())
        } else {
            Web::with_auth(auth)
        };
        let bearer = BearerAuth::new(
            &Token::new("box-token-0123456789abcdef0123456789".to_owned()).unwrap(),
            None,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            serve_with_web(&store, &bearer, web, TcpIncoming::from(listener), async {
                let _ = rx.await;
            })
            .await
        });
        Self {
            addr,
            pool,
            github,
            stop: Some(stop),
            task,
        }
    }

    async fn session(&self, name: &str, seed: char) -> Session {
        let user_id: i64 =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
                .bind(name)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        let id = seed.to_string().repeat(64);
        let csrf = format!("csrf-{name}-token");
        sqlx::query(
            "INSERT INTO web_sessions (id_hash, user_id, csrf, expires_at) \
             VALUES (sha256($1::bytea), $2, $3, now() + interval '1 hour')",
        )
        .bind(id.as_bytes())
        .bind(user_id)
        .bind(&csrf)
        .execute(&self.pool)
        .await
        .unwrap();
        Session {
            cookie: format!("{SESSION_COOKIE}={id}"),
            csrf,
            user_id,
        }
    }

    async fn send(&self, method: &str, path: &str, extra: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        if !extra
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("origin"))
        {
            let _ = write!(request, "Origin: {ORIGIN}\r\n");
        }
        for (key, value) in extra {
            let _ = write!(request, "{key}: {value}\r\n");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let _ = stream.write_all(body).await;
        let mut raw = Vec::new();
        let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut raw))
            .await
            .unwrap();
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Reply {
            status,
            head: head.to_owned(),
            body: body.to_owned(),
        }
    }

    async fn page(&self, who: &Session, query: &str) -> Reply {
        self.send(
            "GET",
            &format!("/credentials{query}"),
            &[("Cookie", &who.cookie)],
            b"",
        )
        .await
    }

    async fn act(&self, who: &Session, action: &str, body: &str) -> Reply {
        self.send(
            "POST",
            &format!("/credentials/{action}"),
            &[("Cookie", &who.cookie), FORM],
            body.as_bytes(),
        )
        .await
    }

    async fn put(&self, who: &Session, kind: &str, value: &str) -> Reply {
        let body = format!("csrf={}&kind={kind}&value={value}", who.csrf);
        self.act(who, "put", &body).await
    }

    async fn finish(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(WAIT, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn stored(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM credentials")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn id_of(pool: &PgPool, user_id: i64, kind: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM credentials WHERE user_id = $1 AND kind = $2")
        .bind(user_id)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn the_page_needs_a_session(pool: PgPool) {
    let h = Harness::start(pool).await;
    let reply = h.send("GET", "/credentials", &[], b"").await;
    assert_eq!(reply.status, 303);
    assert_eq!(reply.location(), "/login");
    let forged = Session {
        cookie: format!("{SESSION_COOKIE}={}", "e".repeat(64)),
        csrf: String::new(),
        user_id: 0,
    };
    let reply = h.page(&forged, "").await;
    assert_eq!(reply.status, 303);
    h.finish().await;
}

#[sqlx::test]
async fn the_page_is_off_when_credentials_are_not_configured(pool: PgPool) {
    let h = Harness::start_with(pool, false).await;
    let alice = h.session("alice", 'a').await;
    assert_eq!(h.page(&alice, "").await.status, 404);
    assert_eq!(h.put(&alice, "github_pat", PAT).await.status, 404);
    h.finish().await;
}

#[sqlx::test]
async fn the_page_lists_every_kind_and_no_refreshing_file_option(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let page = h.page(&alice, "").await;
    assert_eq!(page.status, 200);
    for kind in [
        "anthropic_api_key",
        "claude_subscription_token",
        "github_pat",
        "kimi_membership_key",
        "kimi_platform_key",
        "codex_api_key",
    ] {
        assert!(page.body.contains(kind), "{kind}");
    }
    assert!(!page.body.contains("refreshing_file"));
    assert!(page.body.contains("not set"));
    assert!(page.body.contains(&alice.csrf));
    h.finish().await;
}

async fn grant_app(h: &Harness, who: &Session) {
    let admin: i64 = sqlx::query_scalar(
        "INSERT INTO users (username, is_admin) VALUES ('root', true) RETURNING id",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    Capabilities::new(h.pool.clone())
        .grant(admin, who.user_id, "forge:github_app")
        .await
        .unwrap();
}

#[sqlx::test]
async fn the_kind_dropdown_lists_github_app(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let page = h.page(&alice, "").await;
    let start = page.body.find("id=\"credential-kind\"").unwrap();
    let select = &page.body[start..];
    let select = &select[..select.find("</select>").unwrap()];
    assert!(select.contains("github_pat"));
    assert!(select.contains("value=\"github_app\""));
    h.finish().await;
}

#[sqlx::test]
async fn saving_github_app_without_the_capability_is_refused_and_stores_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let put = h.put(&alice, "github_app", "12345678").await;
    assert_eq!(put.location(), "/credentials?notice=capability_required");
    assert_eq!(stored(&h.pool).await, 0);
    let page = h.page(&alice, "?notice=capability_required").await;
    assert!(page.body.contains("forge:github_app"));
    h.finish().await;
}

#[sqlx::test]
async fn saving_github_app_with_the_capability_stores_it_and_shows_a_verify_button(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    grant_app(&h, &alice).await;
    let put = h.put(&alice, "github_app", "12345678").await;
    assert_eq!(put.location(), "/credentials?notice=saved");
    assert_eq!(stored(&h.pool).await, 1);
    assert_eq!(h.github.calls(), 0);
    let page = h.page(&alice, "").await;
    assert_eq!(page.body.matches("/credentials/verify").count(), 1);
    assert!(!page.body.contains("12345678"));
    let id = id_of(&h.pool, alice.user_id, "github_app").await;
    let verify = h
        .act(&alice, "verify", &format!("csrf={}&id={id}", alice.csrf))
        .await;
    assert_eq!(verify.location(), "/credentials?notice=invalid_token");
    h.finish().await;
}

#[sqlx::test]
async fn saving_a_hostile_github_app_id_is_invalid_and_stores_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    grant_app(&h, &alice).await;
    for value in [
        "not-an-id",
        "0123",
        "-1",
        "1%2F2",
        "18446744073709551616",
        "%0D1",
        "1%E2%80%A8",
    ] {
        let put = h.put(&alice, "github_app", value).await;
        assert_eq!(put.location(), "/credentials?notice=invalid", "{value}");
    }
    assert_eq!(stored(&h.pool).await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn put_shows_login_fingerprint_and_expiry_and_never_the_value(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let put = h.put(&alice, "github_pat", PAT).await;
    assert_eq!(put.status, 303, "{}", put.head);
    assert!(!put.head.contains(PAT) && !put.body.contains(PAT));
    assert_eq!(put.location(), "/credentials?notice=saved");
    let page = h.page(&alice, "?notice=saved").await;
    assert!(!page.body.contains(PAT));
    assert!(page.body.contains("octo"));
    assert!(page.body.contains("2030-03-17"));
    assert!(page.body.contains("Saved"));
    assert_eq!(page.body.matches("/credentials/verify").count(), 1);
    let fingerprint: String = sqlx::query_scalar("SELECT fingerprint FROM credentials")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert!(page.body.contains(&fingerprint));
    assert_eq!(h.github.calls(), 1);
    let ant = h.put(&alice, "anthropic_api_key", ANT).await;
    assert_eq!(ant.status, 303);
    let page = h.page(&alice, "").await;
    assert!(!page.body.contains(ANT) && !page.body.contains(PAT));
    assert!(page.body.contains("never"));
    assert_eq!(page.body.matches("/credentials/verify").count(), 1);
    assert_eq!(page.body.matches("/credentials/delete").count(), 1);
    assert_eq!(page.body.matches("/credentials/remove?id=").count(), 1);
    assert!(section(&page.body, "anthropic_api_key").contains(">No data<"));
    h.finish().await;
}

#[sqlx::test]
async fn last_used_shows_the_latest_use(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.put(&alice, "github_pat", PAT).await;
    let id = id_of(&h.pool, alice.user_id, "github_pat").await;
    sqlx::query(
        "INSERT INTO credential_use (credential_id, job_id, used_at) VALUES \
         ($1, 'j1', '2031-01-02 03:04:05+00'), ($1, 'j2', '2032-05-06 07:08:09+00')",
    )
    .bind(id)
    .execute(&h.pool)
    .await
    .unwrap();
    let page = h.page(&alice, "").await;
    assert!(page.body.contains("2032-05-06 07:08 UTC"));
    assert!(!page.body.contains("2031-01-02"));
    h.finish().await;
}

#[sqlx::test]
async fn a_classic_github_token_gets_the_fixed_rejection(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let put = h.put(&alice, "github_pat", CLASSIC).await;
    assert_eq!(put.status, 303);
    assert!(!put.head.contains(CLASSIC));
    assert_eq!(put.location(), "/credentials?notice=github_classic");
    let page = h.page(&alice, "?notice=github_classic").await;
    assert!(
        page.body
            .contains("fine-grained token starting with github_pat_")
    );
    assert!(!page.body.contains(CLASSIC));
    assert_eq!(stored(&h.pool).await, 0);
    assert_eq!(h.github.calls(), 0);
    h.finish().await;
}

#[sqlx::test]
async fn an_unknown_notice_renders_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let page = h.page(&alice, "?notice=%3Cscript%3E").await;
    assert_eq!(page.status, 200);
    assert!(!page.body.contains("<script>"));
    h.finish().await;
}

#[sqlx::test]
async fn a_github_refusal_and_an_outage_store_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.github.set(Err(GithubError::Rejected));
    let put = h.put(&alice, "github_pat", PAT).await;
    assert_eq!(put.location(), "/credentials?notice=github_refused");
    h.github.set(Err(GithubError::Unavailable));
    let put = h.put(&alice, "github_pat", PAT).await;
    assert_eq!(put.location(), "/credentials?notice=unavailable");
    assert_eq!(stored(&h.pool).await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn invalid_and_unknown_input_is_refused_with_a_fixed_notice(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let put = h.put(&alice, "anthropic_api_key", "short").await;
    assert_eq!(
        put.location(),
        "/credentials?notice=invalid#pool-anthropic_api_key"
    );
    let put = h.put(&alice, "gitlab_pat", ANT).await;
    assert_eq!(put.location(), "/credentials?notice=invalid");
    let body = format!("csrf={}&kind=anthropic_api_key", alice.csrf);
    let put = h.act(&alice, "put", &body).await;
    assert_eq!(
        put.location(),
        "/credentials?notice=invalid#pool-anthropic_api_key"
    );
    assert_eq!(stored(&h.pool).await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn a_shape_field_cannot_select_refreshing_file(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let body = format!(
        "csrf={}&kind=anthropic_api_key&shape=refreshing_file&value={ANT}",
        alice.csrf
    );
    let put = h.act(&alice, "put", &body).await;
    assert_eq!(
        put.location(),
        "/credentials?notice=saved#pool-anthropic_api_key"
    );
    let shape: String = sqlx::query_scalar("SELECT shape FROM credentials")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(shape, "static_secret");
    h.finish().await;
}

#[sqlx::test]
async fn every_post_needs_a_session_and_the_csrf_token(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.put(&alice, "anthropic_api_key", ANT).await;
    let id = id_of(&h.pool, alice.user_id, "anthropic_api_key").await;
    let bodies = [
        ("put", format!("kind=github_pat&value={PAT}")),
        ("put", format!("csrf=wrong&kind=github_pat&value={PAT}")),
        ("delete", format!("id={id}")),
        ("delete", format!("csrf=wrong&id={id}")),
        ("verify", format!("id={id}")),
        ("verify", format!("csrf=wrong&id={id}")),
    ];
    for (action, body) in &bodies {
        let reply = h.act(&alice, action, body).await;
        assert_eq!(reply.status, 403, "{action} {body}");
        let anonymous = h
            .send(
                "POST",
                &format!("/credentials/{action}"),
                &[FORM],
                format!("csrf={}&id={id}&kind=github_pat&value={PAT}", alice.csrf).as_bytes(),
            )
            .await;
        assert_eq!(anonymous.status, 403, "{action} anonymous");
    }
    assert_eq!(stored(&h.pool).await, 1);
    assert_eq!(h.github.calls(), 0);
    h.finish().await;
}

#[sqlx::test]
async fn a_foreign_origin_is_refused(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let body = format!("csrf={}&kind=anthropic_api_key&value={ANT}", alice.csrf);
    let reply = h
        .send(
            "POST",
            "/credentials/put",
            &[("Cookie", &alice.cookie), FORM, ("Origin", EVIL)],
            body.as_bytes(),
        )
        .await;
    assert_eq!(reply.status, 403);
    assert_eq!(stored(&h.pool).await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn delete_removes_the_row_and_is_final(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.put(&alice, "anthropic_api_key", ANT).await;
    let id = id_of(&h.pool, alice.user_id, "anthropic_api_key").await;
    let body = format!("csrf={}&id={id}", alice.csrf);
    let gone = h.act(&alice, "delete", &body).await;
    assert_eq!(gone.location(), "/credentials?notice=deleted");
    assert_eq!(stored(&h.pool).await, 0);
    let again = h.act(&alice, "delete", &body).await;
    assert_eq!(again.location(), "/credentials?notice=not_found");
    let junk = h
        .act(&alice, "delete", &format!("csrf={}&id=abc", alice.csrf))
        .await;
    assert_eq!(junk.location(), "/credentials?notice=not_found");
    h.finish().await;
}

#[sqlx::test]
async fn user_b_cannot_see_delete_or_verify_user_a_rows(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let bob = h.session("bob", 'b').await;
    h.put(&alice, "github_pat", PAT).await;
    let id = id_of(&h.pool, alice.user_id, "github_pat").await;
    let fingerprint: String = sqlx::query_scalar("SELECT fingerprint FROM credentials")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    let page = h.page(&bob, "").await;
    assert!(!page.body.contains("octo"));
    assert!(!page.body.contains(&fingerprint));
    let del = h
        .act(&bob, "delete", &format!("csrf={}&id={id}", bob.csrf))
        .await;
    assert_eq!(del.location(), "/credentials?notice=not_found");
    let calls = h.github.calls();
    let verify = h
        .act(&bob, "verify", &format!("csrf={}&id={id}", bob.csrf))
        .await;
    assert_eq!(verify.location(), "/credentials?notice=not_found");
    assert_eq!(h.github.calls(), calls);
    assert_eq!(stored(&h.pool).await, 1);
    h.put(&bob, "github_pat", PAT_B).await;
    assert_eq!(stored(&h.pool).await, 2);
    let alice_page = h.page(&alice, "").await;
    assert!(alice_page.body.contains(&fingerprint));
    h.finish().await;
}

#[sqlx::test]
async fn verify_reports_valid_and_invalid_and_refuses_kinds_without_a_verifier(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.put(&alice, "github_pat", PAT).await;
    h.put(&alice, "anthropic_api_key", ANT).await;
    let gh = id_of(&h.pool, alice.user_id, "github_pat").await;
    let ant = id_of(&h.pool, alice.user_id, "anthropic_api_key").await;
    let body = format!("csrf={}&id={gh}", alice.csrf);
    let ok = h.act(&alice, "verify", &body).await;
    assert_eq!(ok.location(), "/credentials?notice=verified");
    h.github.set(Err(GithubError::Rejected));
    let bad = h.act(&alice, "verify", &body).await;
    assert_eq!(bad.location(), "/credentials?notice=invalid_token");
    h.github.set(Err(GithubError::Unavailable));
    let down = h.act(&alice, "verify", &body).await;
    assert_eq!(down.location(), "/credentials?notice=unavailable");
    let none = h
        .act(&alice, "verify", &format!("csrf={}&id={ant}", alice.csrf))
        .await;
    assert_eq!(none.location(), "/credentials?notice=no_verifier");
    let page = h.page(&alice, "?notice=invalid_token").await;
    assert!(page.body.contains("GitHub refused the stored credential."));
    let page = h.page(&alice, "?notice=verified").await;
    assert!(page.body.contains("GitHub accepted the stored credential."));
    h.finish().await;
}

#[sqlx::test]
async fn the_no_job_notice_tells_the_user_to_submit_a_job(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let page = h.page(&alice, "?notice=no_job").await;
    assert!(page.body.contains(
        "Submit a Job first. A GitHub App check mints a token for the repository of your latest Job."
    ));
    h.finish().await;
}

const FORGEJO: &str = "0123456789abcdef0123456789abcdef01234567";
const FORGEJO_B: &str = "fedcba9876543210fedcba9876543210fedcba98";
const HOST_A: &str = "git.example.com";
const HOST_B: &str = "code.example.org";

fn enc(text: &str) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "%{byte:02X}");
        out
    })
}

async fn add_host(pool: &PgPool, host: &str) {
    sqlx::query("INSERT INTO git_hosts (host, kind) VALUES ($1, 'forgejo')")
        .bind(host)
        .execute(pool)
        .await
        .unwrap();
}

async fn put_for(h: &Harness, who: &Session, kind: &str, value: &str, host: &str) -> Reply {
    let body = format!(
        "csrf={}&kind={kind}&value={value}&host={}",
        who.csrf,
        enc(host)
    );
    h.act(who, "put", &body).await
}

async fn delete_for(h: &Harness, who: &Session, id: i64, host: &str) -> Reply {
    let body = format!("csrf={}&id={id}&host={}", who.csrf, enc(host));
    h.act(who, "delete", &body).await
}

async fn hosts_of(pool: &PgPool, user_id: i64, kind: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT host FROM credentials WHERE user_id = $1 AND kind = $2 ORDER BY host",
    )
    .bind(user_id)
    .bind(kind)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn a_forgejo_token_is_stored_for_the_posted_host_and_never_echoed(pool: PgPool) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, HOST_A).await;
    let alice = h.session("alice", 'a').await;
    let reply = put_for(&h, &alice, "forgejo_pat", FORGEJO, HOST_A).await;
    assert_eq!(reply.location(), "/credentials?notice=saved");
    assert!(!format!("{}{}", reply.head, reply.body).contains(FORGEJO));
    assert_eq!(
        hosts_of(&h.pool, alice.user_id, "forgejo_pat").await,
        [HOST_A]
    );
    let page = h.page(&alice, "?notice=saved").await;
    assert!(!page.body.contains(FORGEJO));
    assert!(page.body.contains(&format!("data-host=\"{HOST_A}\"")));
    h.finish().await;
}

#[sqlx::test]
async fn a_forgejo_token_without_a_host_or_for_an_unregistered_host_is_refused(pool: PgPool) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, HOST_A).await;
    let alice = h.session("alice", 'a').await;
    let none = put_for(&h, &alice, "forgejo_pat", FORGEJO, "").await;
    assert_eq!(none.location(), "/credentials?notice=invalid");
    let legacy = h
        .act(
            &alice,
            "put",
            &format!("csrf={}&kind=forgejo_pat&value={FORGEJO}", alice.csrf),
        )
        .await;
    assert_eq!(legacy.location(), "/credentials?notice=invalid");
    let unknown = put_for(&h, &alice, "forgejo_pat", FORGEJO, "nowhere.example.net").await;
    assert_eq!(unknown.location(), "/credentials?notice=host_unknown");
    assert_eq!(stored(&h.pool).await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn a_github_kind_accepts_only_github_com_as_host(pool: PgPool) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, HOST_A).await;
    let alice = h.session("alice", 'a').await;
    let other = put_for(&h, &alice, "github_pat", PAT, HOST_A).await;
    assert_eq!(other.location(), "/credentials?notice=invalid");
    assert_eq!(stored(&h.pool).await, 0);
    let own = put_for(&h, &alice, "github_pat", PAT, "GitHub.com").await;
    assert_eq!(own.location(), "/credentials?notice=saved");
    assert_eq!(
        hosts_of(&h.pool, alice.user_id, "github_pat").await,
        ["github.com"]
    );
    h.finish().await;
}

#[sqlx::test]
async fn a_hostile_host_is_refused_with_the_fixed_notice_and_never_echoed(pool: PgPool) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, HOST_A).await;
    let alice = h.session("alice", 'a').await;
    let long = format!("{}.example.com", "a".repeat(300));
    let hostile = [
        "git.example.com/path",
        "https://git.example.com",
        "user@git.example.com",
        "user:pw@git.example.com",
        "git.example.com:8080",
        "git example.com",
        " git.example.com",
        "git.example.com ",
        "git.example.com\r\nX-Evil: 1",
        "git.example.com\n",
        "git.example.com\u{85}",
        "git.example.com\u{2028}",
        "git.example.com\\evil",
        "[::1]",
        "127.0.0.1",
        "*.example.com",
        "git..example.com",
        "-git.example.com",
        "localhost",
        "g\u{456}t.example.com",
        "<script>alert(1)</script>",
        "\"><img src=x>",
        long.as_str(),
    ];
    for host in hostile {
        for kind in ["forgejo_pat", "github_pat"] {
            let value = if kind == "github_pat" { PAT } else { FORGEJO };
            let reply = put_for(&h, &alice, kind, value, host).await;
            let location = reply.location();
            assert!(
                location.starts_with("/credentials?notice="),
                "{host:?} {kind}: {location}"
            );
            assert!(
                !location.ends_with("notice=saved"),
                "{host:?} {kind} was stored"
            );
            let page = h.page(&alice, &location["/credentials".len()..]).await;
            let shown = format!("{}{}{}", reply.head, reply.body, page.body);
            assert!(!shown.contains(value), "{host:?} echoed the token");
            for needle in ["X-Evil", "<img src=x>", "<script>alert(1)</script>"] {
                assert!(!shown.contains(needle), "{host:?} echoed {needle}");
            }
        }
    }
    assert_eq!(stored(&h.pool).await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn the_page_lists_one_row_per_stored_host_and_the_host_select_lists_registered_hosts(
    pool: PgPool,
) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, HOST_A).await;
    add_host(&h.pool, HOST_B).await;
    let alice = h.session("alice", 'a').await;
    assert_eq!(
        put_for(&h, &alice, "forgejo_pat", FORGEJO, HOST_A)
            .await
            .location(),
        "/credentials?notice=saved"
    );
    assert_eq!(
        put_for(&h, &alice, "forgejo_pat", FORGEJO_B, HOST_B)
            .await
            .location(),
        "/credentials?notice=saved"
    );
    let page = h.page(&alice, "").await;
    assert_eq!(page.body.matches("data-kind=\"forgejo_pat\"").count(), 2);
    for host in [HOST_A, HOST_B] {
        assert!(
            page.body.contains(&format!("data-host=\"{host}\"")),
            "{host}"
        );
        assert!(
            page.body.contains(&format!("<option value=\"{host}\"")),
            "{host}"
        );
    }
    assert!(page.body.contains("name=\"host\""));
    assert!(page.body.contains("<option value=\"\">"));
    for host in [HOST_A, HOST_B] {
        assert!(page.body.contains(&format!("<td>{host}</td>")), "{host}");
    }
    assert!(!page.body.contains("<option value=\"github.com\""));
    let start = page
        .body
        .find("id=\"credential-host\"")
        .expect("host select");
    let end = page.body[start..].find("</select>").expect("select end");
    assert_eq!(
        page.body[start..start + end].matches("github.com").count(),
        1
    );
    assert!(!page.body.contains(FORGEJO) && !page.body.contains(FORGEJO_B));
    let bob = h.session("bob", 'b').await;
    let bobs = h.page(&bob, "").await;
    assert_eq!(bobs.body.matches("data-kind=\"forgejo_pat\"").count(), 1);
    assert!(!bobs.body.contains("data-host=\"git.example.com\""));
    h.finish().await;
}

#[sqlx::test]
async fn a_registered_host_name_is_escaped_in_the_page(pool: PgPool) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, "\"><script>alert(1)</script>.example.com").await;
    let alice = h.session("alice", 'a').await;
    let page = h.page(&alice, "").await;
    assert!(!page.body.contains("\"><script>"));
    assert!(!page.body.contains("<td><script>"));
    assert!(page.body.contains("&lt;script&gt;alert(1)"));
    h.finish().await;
}

#[sqlx::test]
async fn delete_names_the_host_and_a_wrong_or_hostile_host_removes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, HOST_A).await;
    add_host(&h.pool, HOST_B).await;
    let alice = h.session("alice", 'a').await;
    put_for(&h, &alice, "forgejo_pat", FORGEJO, HOST_A).await;
    put_for(&h, &alice, "forgejo_pat", FORGEJO_B, HOST_B).await;
    let id: i64 = sqlx::query_scalar("SELECT id FROM credentials WHERE host = $1")
        .bind(HOST_A)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    let wrong = delete_for(&h, &alice, id, HOST_B).await;
    assert_eq!(wrong.location(), "/credentials?notice=not_found");
    let blank = delete_for(&h, &alice, id, "").await;
    assert_eq!(blank.location(), "/credentials?notice=invalid");
    let hostile = delete_for(&h, &alice, id, "git.example.com/x").await;
    assert_eq!(hostile.location(), "/credentials?notice=invalid");
    assert_eq!(stored(&h.pool).await, 2);
    let gone = delete_for(&h, &alice, id, "GIT.example.com").await;
    assert_eq!(gone.location(), "/credentials?notice=deleted");
    assert_eq!(
        hosts_of(&h.pool, alice.user_id, "forgejo_pat").await,
        [HOST_B]
    );
    h.finish().await;
}

#[sqlx::test]
async fn the_delete_form_of_a_row_carries_its_host(pool: PgPool) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, HOST_A).await;
    let alice = h.session("alice", 'a').await;
    put_for(&h, &alice, "forgejo_pat", FORGEJO, HOST_A).await;
    let page = h.page(&alice, "").await;
    let form = page
        .body
        .split("action=\"/credentials/delete\"")
        .nth(1)
        .unwrap();
    assert!(form.contains(&format!("name=\"host\" value=\"{HOST_A}\"")));
    h.finish().await;
}

#[sqlx::test]
async fn the_host_actions_need_a_session_and_the_csrf_token(pool: PgPool) {
    let h = Harness::start(pool).await;
    add_host(&h.pool, HOST_A).await;
    let alice = h.session("alice", 'a').await;
    let host = enc(HOST_A);
    let forged = h
        .act(
            &alice,
            "put",
            &format!("csrf=wrong&kind=forgejo_pat&value={FORGEJO}&host={host}"),
        )
        .await;
    assert_eq!(forged.status, 403);
    let anonymous = h
        .send(
            "POST",
            "/credentials/put",
            &[FORM],
            format!(
                "csrf={}&kind=forgejo_pat&value={FORGEJO}&host={host}",
                alice.csrf
            )
            .as_bytes(),
        )
        .await;
    assert_ne!(anonymous.status, 303);
    assert_eq!(stored(&h.pool).await, 0);
    h.finish().await;
}

const NOW: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
const ANT_KIND: &str = "anthropic_api_key";
const POOL_ANCHOR: &str = "#pool-anthropic_api_key";

#[derive(Clone, Copy)]
struct Lim {
    window: &'static str,
    status: &'static str,
    remaining: Option<i64>,
    limit: Option<i64>,
    util: Option<i16>,
    reset_ms: Option<i64>,
    observed_ms: i64,
    reason: &'static str,
}

impl Lim {
    const fn new(window: &'static str, status: &'static str) -> Self {
        Self {
            window,
            status,
            remaining: None,
            limit: None,
            util: None,
            reset_ms: None,
            observed_ms: NOW - 4 * MINUTE,
            reason: "none",
        }
    }
}

async fn seed(pool: &PgPool, id: i64, lim: Lim) {
    sqlx::query(
        "INSERT INTO credential_limits (credential_id, \"window\", status, remaining, \"limit\", \
         utilization, reset_at, observed_at, source, reason) VALUES ($1, $2, $3, $4, $5, $6, \
         to_timestamp($7::bigint / 1000.0), to_timestamp($8::bigint / 1000.0), 'header', $9)",
    )
    .bind(id)
    .bind(lim.window)
    .bind(lim.status)
    .bind(lim.remaining)
    .bind(lim.limit)
    .bind(lim.util)
    .bind(lim.reset_ms)
    .bind(lim.observed_ms)
    .bind(lim.reason)
    .execute(pool)
    .await
    .unwrap();
}

async fn put_member(h: &Harness, who: &Session, label: &str, priority: &str, value: &str) -> Reply {
    let body = format!(
        "csrf={}&kind={ANT_KIND}&label={}&priority={}&value={value}",
        who.csrf,
        enc(label),
        enc(priority)
    );
    h.act(who, "put", &body).await
}

async fn member_id(pool: &PgPool, user_id: i64, label: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM credentials WHERE user_id = $1 AND label = $2")
        .bind(user_id)
        .bind(label)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn section<'a>(body: &'a str, kind: &str) -> &'a str {
    let start = body.find(&format!("id=\"pool-{kind}\"")).unwrap();
    let rest = &body[start..];
    let end = rest[1..].find("<h2").map_or(rest.len(), |e| e + 1);
    &rest[..end]
}

fn stamp(ms: i64) -> String {
    fleet_core::stamp::utc_stamp(u64::try_from(ms).unwrap())
}

async fn disabled_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM credential_limits WHERE status = 'disabled'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn an_ok_member_shows_its_value_countdown_and_age(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    seed(
        &h.pool,
        id,
        Lim {
            remaining: Some(1200),
            limit: Some(5000),
            reset_ms: Some(NOW + 134 * MINUTE),
            ..Lim::new("five_hour", "ok")
        },
    )
    .await;
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(ant.contains("Anthropic API key"), "{ant}");
    assert!(ant.contains("1 of 8"));
    assert!(ant.contains("1 of 1 usable"));
    assert!(ant.contains("status-done"));
    assert!(ant.contains(">OK<"));
    assert!(ant.contains("5-hour"));
    assert!(ant.contains("1,200 of 5,000 left"));
    assert!(ant.contains("in 2h 14m"));
    assert!(ant.contains(&stamp(NOW + 134 * MINUTE)));
    assert!(ant.contains("4m ago"));
    assert!(ant.contains(">work<"));
    assert!(ant.contains("aria-labelledby=\"pool-anthropic_api_key\""));
    assert!(!ant.contains("/credentials/enable"));
    assert!(ant.contains(&format!("/credentials/remove?id={id}")));
    h.finish().await;
}

#[sqlx::test]
async fn a_warning_window_shows_near_limit(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    seed(
        &h.pool,
        id,
        Lim {
            util: Some(6250),
            ..Lim::new("seven_day", "warning")
        },
    )
    .await;
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(ant.contains("status-pool-near"), "{ant}");
    assert!(ant.contains(">Near limit<"));
    assert!(ant.contains("Weekly"));
    assert!(ant.contains("62% used"));
    assert!(ant.contains("1 of 1 usable"));
    h.finish().await;
}

#[sqlx::test]
async fn an_exhausted_pool_shows_the_reset_and_a_passed_reset_counts_as_usable(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    put_member(&h, &alice, "personal", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "personal").await;
    seed(
        &h.pool,
        id,
        Lim {
            remaining: Some(0),
            reset_ms: Some(NOW + 72 * MINUTE),
            reason: "usage_limit",
            ..Lim::new("five_hour", "exhausted")
        },
    )
    .await;
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(ant.contains("status-pool-exhausted"), "{ant}");
    assert!(ant.contains(">Exhausted<"));
    assert!(ant.contains("0 left"));
    assert!(ant.contains("in 1h 12m"));
    assert!(ant.contains("Usage limit reached"));
    assert!(ant.contains("0 of 1 usable"));
    assert!(ant.contains("next reset in 1h 12m"));
    assert!(ant.contains(&format!(
        "No usable credential. Jobs of this kind wait until {}, in 1h 12m.",
        stamp(NOW + 72 * MINUTE)
    )));
    assert!(ant.contains("notice-warning"));
    assert!(!ant.contains("/credentials/enable"));
    put_member(&h, &alice, "work", "", ANT_B).await;
    let work = member_id(&h.pool, alice.user_id, "work").await;
    seed(
        &h.pool,
        work,
        Lim {
            remaining: Some(0),
            reset_ms: Some(NOW - 12 * MINUTE),
            reason: "usage_limit",
            ..Lim::new("five_hour", "exhausted")
        },
    )
    .await;
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(ant.contains("reset 12m ago"), "{ant}");
    assert!(ant.contains("1 of 2 usable"));
    assert!(!ant.contains("No usable credential."));
    h.finish().await;
}

#[sqlx::test]
async fn a_disabled_member_offers_enable_and_an_all_disabled_pool_says_it_needs_you(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    seed(
        &h.pool,
        id,
        Lim {
            reason: "auth_failed",
            ..Lim::new("five_hour", "disabled")
        },
    )
    .await;
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(ant.contains("status-pool-disabled"), "{ant}");
    assert!(ant.contains(">Disabled<"));
    assert!(ant.contains("Provider refused the key"));
    assert!(ant.contains("action=\"/credentials/enable\""));
    assert!(ant.contains(&format!("name=\"id\" value=\"{id}\"")));
    assert!(ant.contains("Enable<span class=\"sr-only\"> work</span>"));
    assert!(ant.contains("Remove<span class=\"sr-only\"> work</span>"));
    assert!(ant.contains("notice-error"));
    assert!(ant.contains(
        "Every credential in this pool needs you. Jobs of this kind fail until you enable or replace one."
    ));
    assert!(ant.contains("0 of 1 usable"));
    h.finish().await;
}

#[sqlx::test]
async fn an_empty_pool_shows_one_line_and_no_table(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(
        ant.contains("No Anthropic API keys. Add one below."),
        "{ant}"
    );
    assert!(ant.contains("empty-state"));
    assert!(ant.contains("0 of 8"));
    assert!(!ant.contains("<table"));
    assert!(!ant.contains("usable"));
    let claude = section(&page.body, "claude_subscription_token");
    assert!(claude.contains("No Claude subscriptions. Add one below."));
    assert!(page.body.contains("Forge credentials"));
    h.finish().await;
}

#[sqlx::test]
async fn a_member_without_observations_shows_no_data(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(ant.contains("status-inactive"), "{ant}");
    assert!(ant.contains(">No data<"));
    assert!(ant.contains("No observations yet"));
    assert!(ant.contains("1 of 1 usable"));
    h.finish().await;
}

#[sqlx::test]
async fn a_full_pool_marks_its_kind_option_and_the_server_refuses_a_ninth(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    for n in 0..fleet_core::pool::MAX_POOL_SIZE {
        let put = put_member(&h, &alice, &format!("key {n}"), "", &format!("{ANT}{n}")).await;
        assert_eq!(
            put.location(),
            format!("/credentials?notice=saved{POOL_ANCHOR}")
        );
    }
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(ant.contains("8 of 8, full"), "{ant}");
    let start = page.body.find("id=\"credential-kind\"").unwrap();
    let select = &page.body[start..];
    let select = &select[..select.find("</select>").unwrap()];
    assert!(
        select.contains("<option value=\"anthropic_api_key\">Anthropic API key (full)</option>"),
        "{select}"
    );
    assert!(!select.contains("disabled"), "{select}");
    assert!(select.contains("<option value=\"codex_api_key\">Codex API key</option>"));
    let ninth = put_member(&h, &alice, "ninth", "", ANT_B).await;
    assert_eq!(
        ninth.location(),
        format!("/credentials?notice=pool_full{POOL_ANCHOR}")
    );
    assert_eq!(stored(&h.pool).await, 8);
    let page = h.page(&alice, "?notice=pool_full").await;
    assert!(
        page.body
            .contains("This pool already holds 8 credentials. Remove one first.")
    );
    h.finish().await;
}

#[sqlx::test]
async fn replacing_a_label_in_a_full_pool_succeeds(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    for n in 0..fleet_core::pool::MAX_POOL_SIZE {
        put_member(&h, &alice, &format!("key {n}"), "", &format!("{ANT}{n}")).await;
    }
    let before: String =
        sqlx::query_scalar("SELECT fingerprint FROM credentials WHERE label = 'key 0'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    let replace = put_member(&h, &alice, "key 0", "", ANT_B).await;
    assert_eq!(
        replace.location(),
        format!("/credentials?notice=saved{POOL_ANCHOR}")
    );
    assert_eq!(stored(&h.pool).await, 8);
    let after: String =
        sqlx::query_scalar("SELECT fingerprint FROM credentials WHERE label = 'key 0'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_ne!(before, after);
    h.finish().await;
}

#[sqlx::test]
async fn the_priority_field_has_no_default_and_an_empty_replace_keeps_the_priority(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    let page = h.page(&alice, "").await;
    let start = page.body.find("id=\"credential-priority\"").unwrap();
    let input = &page.body[start..];
    let input = &input[..input.find('>').unwrap()];
    assert!(!input.contains("value="), "{input}");
    assert!(input.contains("placeholder=\"100\""), "{input}");
    put_member(&h, &alice, "work", "7", ANT).await;
    let replace = put_member(&h, &alice, "work", "", ANT_B).await;
    assert_eq!(
        replace.location(),
        format!("/credentials?notice=saved{POOL_ANCHOR}")
    );
    let priority: i32 =
        sqlx::query_scalar("SELECT priority::int4 FROM credentials WHERE label = 'work'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(priority, 7);
    h.finish().await;
}

#[sqlx::test]
async fn an_enable_failure_returns_to_the_member_pool(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    seed(&h.pool, id, Lim::new("five_hour", "disabled")).await;
    let page = h.page(&alice, "").await;
    let ant = section(&page.body, ANT_KIND);
    assert!(
        ant.contains(&format!("name=\"kind\" value=\"{ANT_KIND}\"")),
        "{ant}"
    );
    let gone = h
        .act(
            &alice,
            "delete",
            &format!("csrf={}&id={id}&kind={ANT_KIND}", alice.csrf),
        )
        .await;
    assert_eq!(
        gone.location(),
        format!("/credentials?notice=deleted{POOL_ANCHOR}")
    );
    let reply = h
        .act(
            &alice,
            "enable",
            &format!("csrf={}&id={id}&kind={ANT_KIND}", alice.csrf),
        )
        .await;
    assert_eq!(
        reply.location(),
        format!("/credentials?notice=not_found{POOL_ANCHOR}")
    );
    let forge = h
        .act(
            &alice,
            "enable",
            &format!("csrf={}&id={id}&kind=github_pat", alice.csrf),
        )
        .await;
    assert_eq!(forge.location(), "/credentials?notice=not_found");
    let hostile = h
        .act(
            &alice,
            "enable",
            &format!("csrf={}&id={id}&kind=%0D%0Aevil", alice.csrf),
        )
        .await;
    assert_eq!(hostile.location(), "/credentials?notice=not_found");
    h.finish().await;
}

#[sqlx::test]
async fn enable_clears_the_disabled_window(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    seed(&h.pool, id, Lim::new("five_hour", "disabled")).await;
    let reply = h
        .act(&alice, "enable", &format!("csrf={}&id={id}", alice.csrf))
        .await;
    assert_eq!(
        reply.location(),
        format!("/credentials?notice=enabled{POOL_ANCHOR}")
    );
    assert_eq!(disabled_rows(&h.pool).await, 0);
    let page = h.page(&alice, "?notice=enabled").await;
    assert!(
        page.body
            .contains("Credential enabled. It is picked again from the next job.")
    );
    h.finish().await;
}

#[sqlx::test]
async fn enable_needs_the_csrf_token_and_refuses_another_users_credential(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    let bob = h.session("bob", 'b').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    seed(&h.pool, id, Lim::new("five_hour", "disabled")).await;
    for body in [format!("id={id}"), format!("csrf=wrong&id={id}")] {
        let reply = h.act(&alice, "enable", &body).await;
        assert_eq!(reply.status, 403, "{body}");
    }
    let foreign = h
        .act(&bob, "enable", &format!("csrf={}&id={id}", bob.csrf))
        .await;
    assert_eq!(foreign.location(), "/credentials?notice=not_found");
    let junk = h
        .act(&alice, "enable", &format!("csrf={}&id=x{id}", alice.csrf))
        .await;
    assert_eq!(junk.location(), "/credentials?notice=not_found");
    assert_eq!(disabled_rows(&h.pool).await, 1);
    h.finish().await;
}

#[sqlx::test]
async fn the_remove_page_confirms_and_refuses_another_users_credential(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    let bob = h.session("bob", 'b').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    let fingerprint: String = sqlx::query_scalar("SELECT fingerprint FROM credentials")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    let path = format!("/credentials/remove?id={id}");
    let page = h
        .send("GET", &path, &[("Cookie", &alice.cookie)], b"")
        .await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Remove work?"), "{}", page.body);
    assert!(page.body.contains(&fingerprint));
    assert!(page.body.contains("This cannot be undone."));
    assert!(
        page.body
            .contains("This is the last usable credential of this kind.")
    );
    assert!(page.body.contains("action=\"/credentials/delete\""));
    assert!(page.body.contains(&format!("name=\"id\" value=\"{id}\"")));
    assert!(
        page.body
            .contains("href=\"/credentials#pool-anthropic_api_key\"")
    );
    assert!(!page.body.contains(ANT));
    let foreign = h.send("GET", &path, &[("Cookie", &bob.cookie)], b"").await;
    assert_eq!(foreign.status, 404);
    assert!(!foreign.body.contains("work") && !foreign.body.contains(&fingerprint));
    for bad in [
        "/credentials/remove?id=abc",
        "/credentials/remove",
        "/credentials/remove?id=999999",
    ] {
        let reply = h.send("GET", bad, &[("Cookie", &alice.cookie)], b"").await;
        assert_eq!(reply.status, 404, "{bad}");
    }
    let anonymous = h.send("GET", &path, &[], b"").await;
    assert_eq!(anonymous.status, 303);
    let foreign = h
        .act(
            &bob,
            "delete",
            &format!("csrf={}&id={id}&kind={ANT_KIND}", bob.csrf),
        )
        .await;
    assert_eq!(
        foreign.location(),
        format!("/credentials?notice=not_found{POOL_ANCHOR}")
    );
    for body in [
        format!("id={id}&kind={ANT_KIND}"),
        format!("csrf=wrong&id={id}&kind={ANT_KIND}"),
    ] {
        assert_eq!(h.act(&alice, "delete", &body).await.status, 403);
    }
    assert_eq!(stored(&h.pool).await, 1);
    let gone = h
        .act(
            &alice,
            "delete",
            &format!("csrf={}&id={id}&kind={ANT_KIND}", alice.csrf),
        )
        .await;
    assert_eq!(
        gone.location(),
        format!("/credentials?notice=deleted{POOL_ANCHOR}")
    );
    assert_eq!(stored(&h.pool).await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn add_needs_the_csrf_token_and_never_touches_another_users_member(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    let bob = h.session("bob", 'b').await;
    for csrf in ["", "csrf=wrong&"] {
        let body = format!("{csrf}kind={ANT_KIND}&label=work&priority=5&value={ANT}");
        assert_eq!(h.act(&alice, "put", &body).await.status, 403, "{csrf}");
    }
    assert_eq!(stored(&h.pool).await, 0);
    put_member(&h, &alice, "work", "7", ANT).await;
    let before: (String, i16) =
        sqlx::query_as("SELECT fingerprint, priority FROM credentials WHERE user_id = $1")
            .bind(alice.user_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    let put = put_member(&h, &bob, "work", "1", ANT_B).await;
    assert_eq!(
        put.location(),
        format!("/credentials?notice=saved{POOL_ANCHOR}")
    );
    let after: (String, i16) =
        sqlx::query_as("SELECT fingerprint, priority FROM credentials WHERE user_id = $1")
            .bind(alice.user_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(before, after);
    assert_eq!(after.1, 7);
    h.finish().await;
}

#[sqlx::test]
async fn a_hostile_label_is_refused_with_the_fixed_notice_and_never_echoed(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    let long = "a".repeat(65);
    for label in [
        " lead",
        "trail ",
        long.as_str(),
        "a\rb",
        "a\r\nb",
        "a\nb",
        "a\u{85}b",
        "a\u{2028}b",
        "a\u{200b}b",
        "a\tb",
        "a\0b",
        "caf\u{e9}",
        "\u{ff57}ork",
    ] {
        let put = put_member(&h, &alice, label, "", ANT).await;
        assert_eq!(
            put.location(),
            format!("/credentials?notice=label_invalid{POOL_ANCHOR}"),
            "{label:?}"
        );
        assert!(!put.head.contains(&enc(label)));
    }
    assert_eq!(stored(&h.pool).await, 0);
    let page = h.page(&alice, "?notice=label_invalid").await;
    assert!(
        page.body
            .contains("Labels are 1 to 64 printable ASCII characters")
    );
    let max = "b".repeat(64);
    for label in ["work", "my key-2", max.as_str(), "<i>x</i>"] {
        let put = put_member(&h, &alice, label, "", ANT).await;
        assert_eq!(
            put.location(),
            format!("/credentials?notice=saved{POOL_ANCHOR}"),
            "{label}"
        );
    }
    let page = h.page(&alice, "").await;
    assert!(!page.body.contains("<i>x</i>"));
    assert!(page.body.contains("&lt;i&gt;x&lt;/i&gt;"));
    h.finish().await;
}

#[sqlx::test]
async fn a_hostile_priority_is_refused_and_the_bounds_come_from_the_server(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    let over = (fleet_server::cred::api::MAX_PRIORITY + 1).to_string();
    for priority in [
        "-1",
        over.as_str(),
        "99999999999999999999",
        "+5",
        " 5",
        "5 ",
        "1.5",
        "1e3",
        "0x10",
        "abc",
        "\u{0665}",
        "5\r\n",
    ] {
        let put = put_member(&h, &alice, "work", priority, ANT).await;
        assert_eq!(
            put.location(),
            format!("/credentials?notice=priority_invalid{POOL_ANCHOR}"),
            "{priority:?}"
        );
    }
    assert_eq!(stored(&h.pool).await, 0);
    let page = h.page(&alice, "?notice=priority_invalid").await;
    assert!(page.body.contains(&format!(
        "Priority is a whole number from 0 to {}.",
        fleet_server::cred::api::MAX_PRIORITY
    )));
    assert!(page.body.contains(&format!(
        "max=\"{}\"",
        fleet_server::cred::api::MAX_PRIORITY
    )));
    let max = fleet_server::cred::api::MAX_PRIORITY.to_string();
    for (label, priority, want) in [
        ("a", "0", 0_i16),
        ("b", max.as_str(), i16::MAX),
        ("c", "", 100),
    ] {
        let put = put_member(&h, &alice, label, priority, ANT).await;
        assert_eq!(
            put.location(),
            format!("/credentials?notice=saved{POOL_ANCHOR}")
        );
        let stored_priority: i16 =
            sqlx::query_scalar("SELECT priority FROM credentials WHERE label = $1")
                .bind(label)
                .fetch_one(&h.pool)
                .await
                .unwrap();
        assert_eq!(stored_priority, want, "{priority}");
    }
    h.finish().await;
}

#[sqlx::test]
async fn a_posted_token_appears_in_no_response(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    let put = put_member(&h, &alice, "work", "3", ANT).await;
    let bad = put_member(&h, &alice, " bad", "3", ANT_B).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    let page = h.page(&alice, "?notice=saved").await;
    let remove = h
        .send(
            "GET",
            &format!("/credentials/remove?id={id}"),
            &[("Cookie", &alice.cookie)],
            b"",
        )
        .await;
    for reply in [&put, &bad, &page, &remove] {
        for secret in [ANT, ANT_B] {
            assert!(!reply.head.contains(secret) && !reply.body.contains(secret));
        }
    }
    h.finish().await;
}

#[sqlx::test]
async fn a_removed_label_can_be_added_again(pool: PgPool) {
    let h = Harness::start_at(pool, NOW.unsigned_abs()).await;
    let alice = h.session("alice", 'a').await;
    put_member(&h, &alice, "work", "", ANT).await;
    let id = member_id(&h.pool, alice.user_id, "work").await;
    let gone = h
        .act(
            &alice,
            "delete",
            &format!("csrf={}&id={id}&kind={ANT_KIND}", alice.csrf),
        )
        .await;
    assert_eq!(
        gone.location(),
        format!("/credentials?notice=deleted{POOL_ANCHOR}")
    );
    let again = put_member(&h, &alice, "work", "", ANT_B).await;
    assert_eq!(
        again.location(),
        format!("/credentials?notice=saved{POOL_ANCHOR}")
    );
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM credentials WHERE label = 'work' AND tombstoned_at IS NULL",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(live, 1);
    let page = h.page(&alice, "").await;
    assert!(page.body.contains("A removed label can be reused."));
    assert!(page.body.contains("Forge kinds only."));
    h.finish().await;
}

fn pool_section_of<'a>(body: &'a str, kind: &str) -> &'a str {
    let anchor = body
        .find(&format!("id=\"pool-{kind}\""))
        .unwrap_or(body.len());
    let start = body[..anchor].rfind("<section").unwrap_or(anchor);
    let end = body[start..]
        .find("</section>")
        .map_or(body.len(), |e| start + e);
    &body[start..end]
}

#[sqlx::test]
async fn an_agent_redirect_notice_renders_inside_the_target_pool_section(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let put = h.put(&alice, "anthropic_api_key", ANT).await;
    assert_eq!(
        put.location(),
        "/credentials?notice=saved#pool-anthropic_api_key"
    );
    let cases = [
        ("saved", "notice-success", "Saved."),
        ("label_invalid", "notice-error", "Labels are 1 to 64"),
    ];
    for (code, tone, text) in cases {
        let page = h.page(&alice, &format!("?notice={code}")).await;
        let section = pool_section_of(&page.body, "anthropic_api_key");
        assert!(section.contains("pool-notice"), "{code}: {section}");
        let at = section.find("pool-notice").unwrap();
        let tag = &section[section[..at].rfind('<').unwrap_or(0)..];
        let tag = &tag[..tag.find("</p>").unwrap_or(tag.len())];
        assert!(tag.contains(&format!("notice {tone} ")), "{tag}");
        assert!(tag.contains("role=\"status\""), "{tag}");
        assert!(tag.contains(text), "{tag}");
    }
    let plain = h.page(&alice, "").await;
    assert!(!plain.body.contains("pool-notice"));
    h.finish().await;
}

#[sqlx::test]
async fn the_page_notice_uses_the_design_tone_classes(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    for (code, tone) in [
        ("saved", "notice-success"),
        ("deleted", "notice-success"),
        ("enabled", "notice-success"),
        ("verified", "notice-success"),
        ("invalid", "notice-error"),
        ("pool_full", "notice-error"),
    ] {
        let page = h.page(&alice, &format!("?notice={code}")).await;
        assert!(
            page.body.contains(&format!(
                "<p id=\"notice\" role=\"status\" class=\"notice {tone} text-small mb-2\">"
            )),
            "{code}"
        );
    }
    h.finish().await;
}

#[test]
fn the_pool_stylesheet_carries_the_audit_rules() {
    let css = include_str!("../../ui/input.css");
    for rule in [
        "content: attr(data-label) / \"\";",
        ".pool-credential span:first-child { overflow-wrap: anywhere; }",
        ".pool-window { white-space: nowrap; }",
        "main form a.link { display: inline-flex; align-items: center; min-block-size: 24px; }",
        ".put-form :where(fieldset, button) { inline-size: 100%; }",
        "section:has(:target) .pool-notice { display: block; }",
    ] {
        assert!(css.contains(rule), "{rule}");
    }
}
