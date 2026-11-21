//! Layer pins on the job detail page: the Platform and Box layer versions and hashes, the
//! platform-off warning, the Batch mismatch flag, escaping, the read-only view and owner
//! scoping. The tests need a Postgres superuser URL in `DATABASE_URL` for `#[sqlx::test]`
//! and live in their own binary because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use fleet_proto::v1::SubmitJobRequest;
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::Users;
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
const REPO: &str = "https://example.com/org/repo.git";
const PLATFORM_HASH: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const BOX_HASH: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const HOSTILE: &str = "<script>alert('pin-xss')</script>";

struct Reply {
    status: u16,
    body: String,
}

struct Session {
    cookie: String,
    user_id: i64,
}

struct Harness {
    addr: SocketAddr,
    pool: PgPool,
    store: Store,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Harness {
    async fn start(pool: PgPool) -> Self {
        Self::start_with(pool, true).await
    }

    async fn start_with(pool: PgPool, configured: bool) -> Self {
        let store = Store::new(pool.clone());
        store.migrate().await.unwrap();
        let users = Users::new(pool.clone());
        let auth = WebAuth::new(pool.clone(), users.clone(), ORIGIN, Some("example.com")).unwrap();
        let web = if configured {
            Web::with_console(auth, None, store.clone())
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
        let serving = store.clone();
        let task = tokio::spawn(async move {
            serve_with_web(&serving, &bearer, web, TcpIncoming::from(listener), async {
                let _ = rx.await;
            })
            .await
        });
        Self {
            addr,
            pool,
            store,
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
        sqlx::query(
            "INSERT INTO web_sessions (id_hash, user_id, csrf, expires_at) \
             VALUES (sha256($1::bytea), $2, 'csrf', now() + interval '1 hour')",
        )
        .bind(id.as_bytes())
        .bind(user_id)
        .execute(&self.pool)
        .await
        .unwrap();
        Session {
            cookie: format!("{SESSION_COOKIE}={id}"),
            user_id,
        }
    }

    async fn job(&self, who: &Session, key: &str, prompt: &str) -> String {
        let request = SubmitJobRequest {
            idempotency_key: key.to_owned(),
            prompt: prompt.to_owned(),
            repo: REPO.to_owned(),
            base_ref: "main".to_owned(),
            open_pr: false,
            agent: String::new(),
            profile: String::new(),
            environment: String::new(),
            platform_off: false,
            claude_login: String::new(),
        };
        self.store
            .submit_job_for(Some(who.user_id), &request)
            .await
            .unwrap()
            .job_id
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
            body: body.to_owned(),
        }
    }

    async fn get(&self, who: &Session, path: &str) -> Reply {
        self.send("GET", path, &[("Cookie", &who.cookie)], b"")
            .await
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

fn layers(body: &str) -> &str {
    let start = body.find("id=\"job-layers\"").unwrap();
    let rest = &body[start..];
    &rest[..rest.find("</dl>").unwrap()]
}

#[derive(Default)]
struct Pins<'a> {
    platform: Option<(i32, &'a str)>,
    platform_off: bool,
    box_layer: Option<(i32, &'a str)>,
    mismatch: bool,
}

async fn pin(h: &Harness, job_id: &str, pins: Pins<'_>) {
    sqlx::query(
        "UPDATE jobs SET platform_layer_version = $2, platform_layer_hash = $3, platform_off = $4, \
         box_layer_version = $5, box_layer_hash = $6, box_layer_mismatch = $7 WHERE job_id = $1",
    )
    .bind(job_id)
    .bind(pins.platform.map(|(v, _)| v))
    .bind(pins.platform.map(|(_, hash)| hash))
    .bind(pins.platform_off)
    .bind(pins.box_layer.map(|(v, _)| v))
    .bind(pins.box_layer.map(|(_, hash)| hash))
    .bind(pins.mismatch)
    .execute(&h.pool)
    .await
    .unwrap();
}

fn platform() -> Pins<'static> {
    Pins {
        platform: Some((7, PLATFORM_HASH)),
        ..Pins::default()
    }
}

fn box_layer() -> Pins<'static> {
    Pins {
        box_layer: Some((3, BOX_HASH)),
        ..Pins::default()
    }
}

#[sqlx::test]
async fn a_pinned_platform_layer_shows_its_version_and_hash(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let job = h.job(&alice, "k1", "p").await;
    pin(&h, &job, platform()).await;
    let reply = h.get(&alice, &format!("/jobs/{job}")).await;
    assert_eq!(reply.status, 200);
    let section = layers(&reply.body);
    assert!(section.contains("v7"));
    assert!(section.contains(PLATFORM_HASH));
    assert!(!section.contains("platform layer off"));
    h.finish().await;
}

#[sqlx::test]
async fn a_platform_off_job_shows_a_warning(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let job = h.job(&alice, "k1", "p").await;
    pin(
        &h,
        &job,
        Pins {
            platform_off: true,
            ..Pins::default()
        },
    )
    .await;
    let reply = h.get(&alice, &format!("/jobs/{job}")).await;
    let section = layers(&reply.body);
    assert!(section.contains("id=\"platform-off\""));
    assert!(section.contains("platform layer off"));
    h.finish().await;
}

#[sqlx::test]
async fn a_pinned_box_layer_shows_its_version_and_hash(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let job = h.job(&alice, "k1", "p").await;
    pin(&h, &job, box_layer()).await;
    let reply = h.get(&alice, &format!("/jobs/{job}")).await;
    let section = layers(&reply.body);
    assert!(section.contains("v3"));
    assert!(section.contains(BOX_HASH));
    assert!(!section.contains("id=\"box-layer-none\""));
    h.finish().await;
}

#[sqlx::test]
async fn a_job_without_a_box_layer_says_none(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let job = h.job(&alice, "k1", "p").await;
    let reply = h.get(&alice, &format!("/jobs/{job}")).await;
    let section = layers(&reply.body);
    assert!(section.contains("id=\"box-layer-none\""));
    assert!(!section.contains(BOX_HASH));
    h.finish().await;
}

#[sqlx::test]
async fn a_box_layer_mismatch_is_flagged(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let job = h.job(&alice, "k1", "p").await;
    pin(
        &h,
        &job,
        Pins {
            mismatch: true,
            ..box_layer()
        },
    )
    .await;
    let reply = h.get(&alice, &format!("/jobs/{job}")).await;
    let section = layers(&reply.body);
    assert!(section.contains("id=\"box-layer-mismatch\""));
    h.finish().await;
}

#[sqlx::test]
async fn a_matching_box_layer_has_no_mismatch_flag(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let job = h.job(&alice, "k1", "p").await;
    pin(&h, &job, box_layer()).await;
    let reply = h.get(&alice, &format!("/jobs/{job}")).await;
    let section = layers(&reply.body);
    assert!(section.contains(BOX_HASH));
    assert!(!section.contains("box-layer-mismatch"));
    h.finish().await;
}

#[sqlx::test]
async fn a_hostile_pin_hash_is_escaped(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let job = h.job(&alice, "k1", "p").await;
    sqlx::query(
        "ALTER TABLE jobs DROP CONSTRAINT jobs_platform_layer_hash_check, \
         DROP CONSTRAINT jobs_box_layer_hash_check",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    let hostile = Pins {
        platform: Some((1, HOSTILE)),
        box_layer: Some((1, HOSTILE)),
        ..Pins::default()
    };
    pin(&h, &job, hostile).await;
    let reply = h.get(&alice, &format!("/jobs/{job}")).await;
    assert_eq!(reply.status, 200);
    assert!(!reply.body.contains(HOSTILE));
    assert_eq!(layers(&reply.body).matches("&lt;script&gt;").count(), 2);
    h.finish().await;
}

#[sqlx::test]
async fn the_layer_view_is_read_only(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let job = h.job(&alice, "k1", "p").await;
    pin(&h, &job, platform()).await;
    let reply = h.get(&alice, &format!("/jobs/{job}")).await;
    let section = layers(&reply.body);
    for tag in ["<form", "<input", "<button", "<select", "<textarea"] {
        assert!(!section.contains(tag), "{tag}");
    }
    h.finish().await;
}

#[sqlx::test]
async fn another_users_job_pins_are_not_found(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let bob = h.session("bob", 'b').await;
    let theirs = h.job(&bob, "b1", "p").await;
    pin(&h, &theirs, platform()).await;
    let foreign = h.get(&alice, &format!("/jobs/{theirs}")).await;
    let unknown = h.get(&alice, "/jobs/job-does-not-exist").await;
    assert_eq!(foreign.status, 404);
    assert_eq!(foreign.body, unknown.body);
    assert!(!foreign.body.contains(PLATFORM_HASH));
    let own = h.get(&bob, &format!("/jobs/{theirs}")).await;
    assert_eq!(own.status, 200);
    assert!(layers(&own.body).contains(PLATFORM_HASH));
    h.finish().await;
}
