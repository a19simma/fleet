//! Extra web origins from `FLEET_WEB_EXTRA_ORIGINS`: passkey login from a listed origin, refusal
//! of near-miss origins, the per-route scope of the trust and `/.well-known/webauthn`. They need
//! a Postgres superuser URL in `DATABASE_URL` for `#[sqlx::test]`.

#![expect(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test code asserts by panicking"
)]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use fleet_server::auth::BearerAuth;
use fleet_server::config::{ExtraOrigins, Token};
use fleet_server::cred::users::Users;
use fleet_server::service::serve_with_web;
use fleet_server::store::Store;
use fleet_server::web::{Web, WebAuth};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tonic::transport::server::TcpIncoming;
use webauthn_authenticator_rs::WebauthnAuthenticator;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::Url;

const WAIT: Duration = Duration::from_secs(20);
const ORIGIN: &str = "https://fleet.example.com";
const EXTRA: &str = "https://poc.example.com";
const SECOND: &str = "https://poc-kit.example.com";
const HOSTILE: [&str; 4] = [
    "https://other.example.com",
    "http://poc.example.com",
    "https://poc.example.com.",
    "https://poc.example.com:8443",
];
const SIGNED_HOSTILE: [&str; 2] = ["https://other.example.com", "https://poc.example.com:8443"];
const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
const SESSIONS: &str = "SELECT count(*) FROM web_sessions";

type Authenticator = WebauthnAuthenticator<SoftPasskey>;

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Vec<String> {
        self.head
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_owned())
            })
            .collect()
    }

    fn cookie(&self) -> Option<String> {
        self.header("set-cookie").into_iter().next()
    }
}

struct Harness {
    addr: SocketAddr,
    pool: PgPool,
    users: Users,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Harness {
    async fn start(pool: PgPool, extra: &str) -> Self {
        let users = Users::new(pool.clone());
        let extra = ExtraOrigins::parse(extra, Some(ORIGIN)).unwrap();
        let auth = WebAuth::with_extra_origins(
            pool.clone(),
            users.clone(),
            ORIGIN,
            Some("example.com"),
            &extra,
        )
        .unwrap();
        let web = Web::with_auth(auth);
        let store = Store::new(pool.clone());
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
            users,
            stop: Some(stop),
            task,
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

    async fn post(&self, path: &str, extra: &[(&str, &str)], body: &Value) -> Reply {
        let mut headers = vec![("Content-Type", "application/json")];
        headers.extend_from_slice(extra);
        self.send("POST", path, &headers, body.to_string().as_bytes())
            .await
    }

    async fn setup(&self, authn: &mut Authenticator, name: &str) -> Reply {
        let code = self.users.issue_setup_code().await.unwrap().unwrap();
        let code = String::from_utf8(code.expose().to_vec()).unwrap();
        let start = self
            .post(
                "/passkey/setup/start",
                &[],
                &json!({ "code": code, "username": name }),
            )
            .await;
        assert_eq!(start.status, 200, "{}", start.body);
        let start: Value = serde_json::from_str(&start.body).unwrap();
        let options = serde_json::from_value(start["options"].clone()).unwrap();
        let credential = authn
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        self.post(
            "/passkey/setup/finish",
            &[],
            &json!({ "ceremony": start["ceremony"], "credential": credential }),
        )
        .await
    }

    async fn login(
        &self,
        authn: &mut Authenticator,
        name: &str,
        header_origin: &str,
        client_origin: &str,
    ) -> Reply {
        let origin = [("Origin", header_origin)];
        let start = self
            .post(
                "/passkey/login/start",
                &origin,
                &json!({ "username": name }),
            )
            .await;
        if start.status != 200 {
            return start;
        }
        let start: Value = serde_json::from_str(&start.body).unwrap();
        let credential = authn
            .do_authentication(
                Url::parse(client_origin).unwrap(),
                serde_json::from_value(start["options"].clone()).unwrap(),
            )
            .unwrap();
        self.post(
            "/passkey/login/finish",
            &origin,
            &json!({ "ceremony": start["ceremony"], "credential": credential }),
        )
        .await
    }

    async fn sessions(&self) -> i64 {
        sqlx::query_scalar(SESSIONS)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn csrf(&self) -> String {
        sqlx::query_scalar("SELECT csrf FROM web_sessions")
            .fetch_one(&self.pool)
            .await
            .unwrap()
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

fn authenticator() -> Authenticator {
    WebauthnAuthenticator::new(SoftPasskey::new(true))
}

fn cookie_pair(reply: &Reply) -> String {
    let set = reply.cookie().unwrap();
    set.split(';').next().unwrap().to_owned()
}

#[sqlx::test]
async fn a_listed_extra_origin_logs_in_and_gets_a_session(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    assert_eq!(h.setup(&mut authn, "alice").await.status, 200);
    let before = h.sessions().await;

    let logged = h.login(&mut authn, "alice", EXTRA, EXTRA).await;
    assert_eq!(logged.status, 200, "{}", logged.body);
    assert!(logged.cookie().is_some());
    assert_eq!(h.sessions().await, before + 1);
    h.finish().await;
}

#[sqlx::test]
async fn an_unlisted_origin_variant_gets_403_and_no_session(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    assert_eq!(h.setup(&mut authn, "alice").await.status, 200);
    let before = h.sessions().await;

    for origin in HOSTILE {
        let start = h
            .post(
                "/passkey/login/start",
                &[("Origin", origin)],
                &json!({ "username": "alice" }),
            )
            .await;
        assert_eq!(start.status, 403, "{origin}: {}", start.head);
        let finish = h
            .post(
                "/passkey/login/finish",
                &[("Origin", origin)],
                &json!({ "ceremony": "x", "credential": {} }),
            )
            .await;
        assert_eq!(finish.status, 403, "{origin}: {}", finish.head);
        assert!(finish.cookie().is_none(), "{origin}");
    }
    assert_eq!(h.sessions().await, before);
    h.finish().await;
}

#[sqlx::test]
async fn webauthn_refuses_an_unlisted_client_data_origin(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    assert_eq!(h.setup(&mut authn, "alice").await.status, 200);
    let before = h.sessions().await;

    for origin in SIGNED_HOSTILE {
        let refused = h.login(&mut authn, "alice", EXTRA, origin).await;
        assert_eq!(refused.status, 400, "{origin}: {}", refused.body);
        assert!(refused.cookie().is_none(), "{origin}");
    }
    assert_eq!(h.sessions().await, before);
    h.finish().await;
}

#[sqlx::test]
async fn a_listed_extra_origin_gets_403_on_a_non_passkey_post(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    let cookie = cookie_pair(&h.setup(&mut authn, "alice").await);
    let csrf = h.csrf().await;
    let session = [
        ("Cookie", cookie.as_str()),
        ("X-CSRF-Token", csrf.as_str()),
        ("Origin", EXTRA),
    ];
    for path in ["/account/passkeys/delete", "/account/device-code"] {
        let reply = h.post(path, &session, &json!({})).await;
        assert_eq!(reply.status, 403, "{path}: {}", reply.head);
    }
    assert_eq!(h.sessions().await, 1);

    let body = format!("csrf={csrf}");
    let logout = h
        .send(
            "POST",
            "/logout",
            &[("Cookie", &cookie), FORM, ("Origin", EXTRA)],
            body.as_bytes(),
        )
        .await;
    assert_eq!(logout.status, 303, "{}", logout.head);
    assert_eq!(h.sessions().await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn well_known_webauthn_is_404_without_extra_origins(pool: PgPool) {
    let h = Harness::start(pool, "").await;
    let reply = h.send("GET", "/.well-known/webauthn", &[], b"").await;
    assert_eq!(reply.status, 404, "{}", reply.head);
    h.finish().await;
}

#[sqlx::test]
async fn well_known_webauthn_lists_exactly_the_extra_origins(pool: PgPool) {
    let h = Harness::start(pool, &format!("{EXTRA},{SECOND}")).await;
    let reply = h.send("GET", "/.well-known/webauthn", &[], b"").await;
    assert_eq!(reply.status, 200, "{}", reply.head);
    assert_eq!(reply.header("content-type"), ["application/json"]);
    assert_eq!(reply.header("cache-control"), ["public, max-age=300"]);
    assert_eq!(
        reply.body,
        r#"{"origins":["https://poc.example.com","https://poc-kit.example.com"]}"#
    );
    h.finish().await;
}
