//! The CLI approval pages (ADR-0097) over real HTTP with a software passkey login: approve
//! and deny in both flows, the refusals, the `next` grammar and the one answer for every dead
//! code. The tests need a Postgres superuser URL in `DATABASE_URL` for `#[sqlx::test]`.

#![expect(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test code asserts by panicking"
)]

use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::cli_login::{
    AuthCode, Challenge, CliLabel, CliLogins, ClientKey, LoginState, Port, Verifier,
};
use fleet_server::cred::clock::ManualClock;
use fleet_server::cred::users::Users;
use fleet_server::service::serve_with_web;
use fleet_server::store::Store;
use fleet_server::web::{Web, WebAuth};
use serde_json::json;
use sha2::{Digest, Sha256};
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
const EVIL: &str = "https://evil.example.com";
const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const HANDLE: &str = "0123456789abcdef0123456789abcdef";

type Authenticator = WebauthnAuthenticator<SoftPasskey>;

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    }

    fn without_cookie(&self) -> String {
        self.head
            .lines()
            .filter(|line| {
                let line = line.to_ascii_lowercase();
                !line.starts_with("set-cookie") && !line.starts_with("date:")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

struct Harness {
    addr: SocketAddr,
    pool: PgPool,
    clock: Arc<ManualClock>,
    logins: CliLogins,
    cookie: String,
    csrf: String,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

fn challenge() -> Challenge {
    Challenge::new(&URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()))).unwrap()
}

fn key(n: u8) -> ClientKey {
    ClientKey::new(Some(IpAddr::from([10, 0, 0, n])))
}

fn form_body(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

impl Harness {
    async fn start(pool: PgPool) -> Self {
        let users = Users::new(pool.clone());
        let clock = Arc::new(ManualClock::new(SystemTime::now()));
        let logins = CliLogins::new(pool.clone(), clock.clone());
        let web_auth = WebAuth::new(pool.clone(), users.clone(), ORIGIN, Some("example.com"))
            .unwrap()
            .with_cli_logins(logins.clone());
        let store = Store::new(pool.clone());
        let web = Web::with_console(web_auth, None, store.clone());
        let auth = BearerAuth::new(
            &Token::new("box-token-0123456789abcdef0123456789".to_owned()).unwrap(),
            None,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            serve_with_web(&store, &auth, web, TcpIncoming::from(listener), async {
                let _ = rx.await;
            })
            .await
        });
        let mut harness = Self {
            addr,
            pool,
            clock,
            logins,
            cookie: String::new(),
            csrf: String::new(),
            stop: Some(stop),
            task,
        };
        harness.sign_in(&users).await;
        harness
    }

    async fn sign_in(&mut self, users: &Users) {
        let mut authn: Authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
        let code = users.issue_setup_code().await.unwrap().unwrap();
        let code = String::from_utf8(code.expose().to_vec()).unwrap();
        let start = self
            .json(
                "/passkey/setup/start",
                &json!({ "code": code, "username": "alice" }),
            )
            .await;
        assert_eq!(start.status, 200, "{}", start.body);
        let start: serde_json::Value = serde_json::from_str(&start.body).unwrap();
        let options = serde_json::from_value(start["options"].clone()).unwrap();
        let credential = authn
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        let done = self
            .json(
                "/passkey/setup/finish",
                &json!({ "ceremony": start["ceremony"], "credential": credential }),
            )
            .await;
        assert_eq!(done.status, 200, "{}", done.body);
        let set = done.header("set-cookie").unwrap();
        set.split(';').next().unwrap().clone_into(&mut self.cookie);
        self.csrf = sqlx::query_scalar("SELECT csrf FROM web_sessions")
            .fetch_one(&self.pool)
            .await
            .unwrap();
    }

    async fn send(&self, method: &str, path: &str, extra: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        if !extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("origin")) {
            let _ = write!(request, "Origin: {ORIGIN}\r\n");
        }
        for (k, v) in extra {
            let _ = write!(request, "{k}: {v}\r\n");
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
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_owned(),
            body: body.to_owned(),
        }
    }

    async fn json(&self, path: &str, body: &serde_json::Value) -> Reply {
        self.send(
            "POST",
            path,
            &[("Content-Type", "application/json")],
            body.to_string().as_bytes(),
        )
        .await
    }

    async fn get(&self, path: &str) -> Reply {
        self.send("GET", path, &[("Cookie", &self.cookie)], b"")
            .await
    }

    async fn get_anonymous(&self, path: &str) -> Reply {
        self.send("GET", path, &[], b"").await
    }

    async fn form(&self, path: &str, fields: &[(&str, &str)], extra: &[(&str, &str)]) -> Reply {
        let mut headers = vec![FORM, ("Cookie", self.cookie.as_str())];
        headers.extend_from_slice(extra);
        self.send("POST", path, &headers, form_body(fields).as_bytes())
            .await
    }

    async fn loopback(&self, label: &str, ip: u8) -> String {
        let started = self
            .logins
            .start_loopback(
                &challenge(),
                &LoginState::new("st_ate-1").unwrap(),
                Port::new(40_000).unwrap(),
                &CliLabel::sanitize(label),
                &key(ip),
            )
            .await
            .unwrap();
        String::from_utf8(started.handle.expose().to_vec()).unwrap()
    }

    async fn device(&self, ip: u8) -> String {
        let started = self
            .logins
            .start_device(&CliLabel::sanitize("laptop"), &key(ip))
            .await
            .unwrap();
        started.sign_in_code.display()
    }

    async fn status_of(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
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

const PENDING: &str = "SELECT count(*) FROM cli_login_request WHERE status = 'pending'";
const APPROVED: &str = "SELECT count(*) FROM cli_login_request WHERE status = 'approved'";

#[sqlx::test]
async fn a_loopback_request_is_approved_with_a_plain_page_and_the_token_is_listed(pool: PgPool) {
    let h = Harness::start(pool).await;
    let handle = h.loopback("laptop", 1).await;
    let page = h.get(&format!("/cli/confirm/{handle}")).await;
    assert_eq!(page.status, 200, "{}", page.head);
    assert!(page.body.contains("Approve CLI sign-in?"));
    assert!(page.body.contains("laptop"));
    assert!(page.body.contains("10.0.0.1"));
    assert!(page.head.to_ascii_lowercase().contains("no-store"));

    let done = h
        .form(
            &format!("/cli/confirm/{handle}"),
            &[("csrf", &h.csrf), ("decision", "approve")],
            &[],
        )
        .await;
    assert_eq!(done.status, 200, "{}", done.head);
    assert!(done.header("location").is_none());
    assert!(done.head.to_ascii_lowercase().contains("no-store"));
    let marker = "href=\"http://127.0.0.1:40000/callback?code=";
    let start = done.body.find(marker).unwrap() + marker.len();
    let code = &done.body[start..start + 32];
    assert!(done.body.contains("state=st_ate-1"));
    assert!(done.body.contains("/static/cli.js"));
    assert_eq!(h.status_of(APPROVED).await, 1);

    h.logins
        .exchange(
            &AuthCode::new(code).unwrap(),
            &Verifier::new(VERIFIER).unwrap(),
        )
        .await
        .unwrap();
    let tokens = h.get("/tokens").await;
    assert!(tokens.body.contains("CLI sign-in"), "{}", tokens.body);
    assert!(!tokens.body.contains(">never<"));
    h.finish().await;
}

#[sqlx::test]
async fn a_device_request_is_claimed_by_a_typed_code_then_approved_or_denied(pool: PgPool) {
    let h = Harness::start(pool).await;
    let code = h.device(1).await;
    let typed = code.to_ascii_lowercase().replace('-', " ");
    let claimed = h
        .form("/cli", &[("csrf", &h.csrf), ("code", &typed)], &[])
        .await;
    assert_eq!(claimed.status, 303, "{}", claimed.head);
    let to = claimed.header("location").unwrap();
    assert!(to.starts_with("/cli/confirm/"), "{to}");
    let page = h.get(&to).await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Code typed in this browser"));

    let denied = h
        .form(&to, &[("csrf", &h.csrf), ("decision", "deny")], &[])
        .await;
    assert_eq!(denied.status, 200);
    assert!(denied.body.contains("No token was issued"));
    assert_eq!(h.status_of(APPROVED).await, 0);
    assert_eq!(
        h.status_of("SELECT count(*) FROM cli_login_request WHERE status = 'denied'")
            .await,
        1
    );

    let again = h.device(2).await;
    let claimed = h
        .form("/cli", &[("csrf", &h.csrf), ("code", &again)], &[])
        .await;
    let to = claimed.header("location").unwrap();
    let approved = h
        .form(&to, &[("csrf", &h.csrf), ("decision", "approve")], &[])
        .await;
    assert_eq!(approved.status, 200);
    assert!(approved.body.contains("Return to your terminal"));
    assert!(!approved.body.contains("callback"));
    assert_eq!(h.status_of(APPROVED).await, 1);
    h.finish().await;
}

#[sqlx::test]
async fn a_decision_without_the_csrf_token_or_from_a_foreign_origin_changes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let handle = h.loopback("laptop", 1).await;
    let path = format!("/cli/confirm/{handle}");
    for fields in [
        vec![("decision", "approve")],
        vec![("csrf", "nope"), ("decision", "approve")],
    ] {
        let refused = h.form(&path, &fields, &[]).await;
        assert_eq!(refused.status, 403, "{}", refused.head);
    }
    let foreign = h
        .form(
            &path,
            &[("csrf", &h.csrf), ("decision", "approve")],
            &[("Origin", EVIL)],
        )
        .await;
    assert_eq!(foreign.status, 403, "{}", foreign.head);
    let code = h.form("/cli", &[("code", "BCDFGHJK")], &[]).await;
    assert_eq!(code.status, 403);
    assert_eq!(h.status_of(PENDING).await, 1);
    assert_eq!(h.status_of(APPROVED).await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn a_signed_out_request_goes_to_login_and_carries_no_decision(pool: PgPool) {
    let h = Harness::start(pool).await;
    let handle = h.loopback("laptop", 1).await;
    let body = form_body(&[("csrf", &h.csrf), ("decision", "approve")]);
    let post = h
        .send(
            "POST",
            &format!("/cli/confirm/{handle}"),
            &[FORM],
            body.as_bytes(),
        )
        .await;
    assert_eq!(post.status, 303, "{}", post.head);
    assert_eq!(post.header("location").unwrap(), "/login?next=/cli");
    let get = h.get_anonymous(&format!("/cli/confirm/{handle}")).await;
    assert_eq!(get.status, 303);
    assert_eq!(
        get.header("location").unwrap(),
        format!("/login?next=%2Fcli%2Fconfirm%2F{handle}")
    );
    let code = h.get_anonymous("/cli").await;
    assert_eq!(code.header("location").unwrap(), "/login?next=%2Fcli");
    assert_eq!(h.status_of(PENDING).await, 1);
    h.finish().await;
}

#[sqlx::test]
async fn the_login_page_keeps_only_a_next_value_from_the_closed_grammar(pool: PgPool) {
    let h = Harness::start(pool).await;
    let long = format!("/cli/confirm/{}", "a".repeat(200));
    let upper = format!("/cli/confirm/{}", HANDLE.to_ascii_uppercase());
    let hostile = [
        "//evil.example".to_owned(),
        "/\\evil.example".to_owned(),
        "/cli/../account".to_owned(),
        "/cli/".to_owned(),
        "/clix".to_owned(),
        "/cli?x=1".to_owned(),
        "/cli%0d%0aSet-Cookie:x=1".to_owned(),
        "/cli\r\nX: y".to_owned(),
        "%2F%2Fevil.example".to_owned(),
        "/cli/confirm/zz".to_owned(),
        "/cli/confirm/".to_owned(),
        long,
        upper,
        String::new(),
        "javascript:alert(1)".to_owned(),
        "https://evil.example".to_owned(),
        " /cli".to_owned(),
        "/cli\u{85}".to_owned(),
        "/cli\u{2028}".to_owned(),
    ];
    for next in &hostile {
        let query = form_body(&[("next", next)]);
        let reply = h.get_anonymous(&format!("/login?{query}")).await;
        assert_eq!(reply.status, 200, "{next:?}");
        assert!(reply.body.contains("data-next=\"\""), "{next:?}");
        assert!(!reply.body.contains("Sign in to approve"), "{next:?}");
        let signed = h
            .send(
                "GET",
                &format!("/login?{query}"),
                &[("Cookie", &h.cookie)],
                b"",
            )
            .await;
        assert_eq!(signed.status, 200, "{next:?}");
    }
    let valid = format!("/cli/confirm/{HANDLE}");
    for next in ["/cli", valid.as_str()] {
        let query = form_body(&[("next", next)]);
        let reply = h.get_anonymous(&format!("/login?{query}")).await;
        assert!(
            reply.body.contains(&format!("data-next=\"{next}\"")),
            "{next}"
        );
        assert!(reply.body.contains("Sign in to approve the CLI request."));
        let signed = h
            .send(
                "GET",
                &format!("/login?{query}"),
                &[("Cookie", &h.cookie)],
                b"",
            )
            .await;
        assert_eq!(signed.status, 303);
        assert_eq!(signed.header("location").unwrap(), next);
    }
    h.finish().await;
}

#[sqlx::test]
async fn wrong_codes_lock_the_user_out_with_a_retry_after_and_the_right_code_stays_refused(
    pool: PgPool,
) {
    let h = Harness::start(pool).await;
    let code = h.device(1).await;
    let wrong = ["BBBBBBBB", "CCCCCCCC", "DDDDDDDD", "FFFFFFFF", "GGGGGGGG"];
    for attempt in wrong {
        let reply = h
            .form("/cli", &[("csrf", &h.csrf), ("code", attempt)], &[])
            .await;
        assert_eq!(reply.status, 400, "{attempt}");
        assert!(!reply.body.contains(attempt));
    }
    let locked = h
        .form("/cli", &[("csrf", &h.csrf), ("code", &code)], &[])
        .await;
    assert_eq!(locked.status, 429, "{}", locked.head);
    assert_eq!(locked.header("retry-after").unwrap(), "900");
    assert!(locked.body.contains("Wait 15 minutes"));
    assert!(!locked.body.contains(&code));
    assert_eq!(
        h.status_of("SELECT count(*) FROM cli_login_request WHERE claimed_by IS NOT NULL")
            .await,
        0
    );
    h.finish().await;
}

#[sqlx::test]
async fn unknown_expired_and_used_codes_get_one_answer(pool: PgPool) {
    let h = Harness::start(pool).await;
    let expired = h.device(1).await;
    let used = h.device(2).await;
    let claimed = h
        .form("/cli", &[("csrf", &h.csrf), ("code", &used)], &[])
        .await;
    let to = claimed.header("location").unwrap();
    h.form(&to, &[("csrf", &h.csrf), ("decision", "approve")], &[])
        .await;
    h.clock.set(SystemTime::now() + Duration::from_mins(11));
    let unknown = h
        .form("/cli", &[("csrf", &h.csrf), ("code", "BCDFGHJK")], &[])
        .await;
    let gone = h
        .form("/cli", &[("csrf", &h.csrf), ("code", &expired)], &[])
        .await;
    let spent = h
        .form("/cli", &[("csrf", &h.csrf), ("code", &used)], &[])
        .await;
    assert_eq!(unknown.status, 400);
    for other in [&gone, &spent] {
        assert_eq!(other.status, unknown.status);
        assert_eq!(other.body, unknown.body);
        assert_eq!(other.without_cookie(), unknown.without_cookie());
    }
    assert!(unknown.body.contains("That code did not work."));
    let dead = h.get(&format!("/cli/confirm/{HANDLE}")).await;
    assert_eq!(dead.status, 400);
    assert!(dead.body.contains("Sign-in request ended"));
    h.finish().await;
}

#[sqlx::test]
async fn a_hostile_host_label_is_escaped_or_dropped_on_the_confirm_page(pool: PgPool) {
    let h = Harness::start(pool).await;
    let handle = h.loopback("<script>alert(1)</script>", 1).await;
    let page = h.get(&format!("/cli/confirm/{handle}")).await;
    assert_eq!(page.status, 200);
    assert!(!page.body.contains("<script>alert"));
    assert!(page.body.contains("&lt;script&gt;"));
    assert!(page.body.contains("<bdi"));
    for (ip, label) in [(2, "\u{202e}x"), (3, "")] {
        let other = h.loopback(label, ip).await;
        let page = h.get(&format!("/cli/confirm/{other}")).await;
        assert!(page.body.contains("No host name sent"), "{label:?}");
        assert!(!page.body.contains('\u{202e}'));
    }
    h.finish().await;
}
