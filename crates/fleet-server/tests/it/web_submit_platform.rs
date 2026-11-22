//! The `/submit` form's Platform layer opt-out (ADR-0080): the checkbox and its warning, a
//! checked box records `platform_off`, a missing field keeps the layer on, a hostile value is
//! refused without echo and stores no job, and the CSRF gate holds. The tests need a Postgres
//! superuser URL in `DATABASE_URL` for `#[sqlx::test]` and live in their own binary because
//! each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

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
const HOSTILE: &str = "<script>alert('x')</script>\"'&\r\n\u{2028}";

struct Session {
    cookie: String,
    csrf: String,
}

struct Page {
    status: u16,
    location: String,
    body: String,
}

struct Harness {
    addr: SocketAddr,
    pool: PgPool,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Harness {
    async fn start(pool: PgPool) -> Self {
        let store = Store::new(pool.clone());
        store.migrate().await.unwrap();
        let users = Users::new(pool.clone());
        let auth = WebAuth::new(pool.clone(), users, ORIGIN, Some("example.com")).unwrap();
        let bearer = BearerAuth::new(
            &Token::new("box-token-0123456789abcdef0123456789".to_owned()).unwrap(),
            None,
        );
        let web = Web::with_console(auth, None, store.clone());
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
        }
    }

    async fn fetch(&self, method: &str, path: &str, cookie: &str, body: &str) -> Page {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nOrigin: {ORIGIN}\r\nContent-Length: {}\r\nCookie: {cookie}\r\n",
            body.len()
        );
        if method == "POST" {
            request.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let _ = stream.write_all(body.as_bytes()).await;
        let mut raw = Vec::new();
        let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut raw))
            .await
            .unwrap();
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (head, page) = raw.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let location = head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("location")
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_default();
        Page {
            status,
            location,
            body: page.to_owned(),
        }
    }

    async fn submit(
        &self,
        who: &Session,
        csrf: Option<&str>,
        key: &str,
        extra: &[(&str, &str)],
    ) -> Page {
        let mut body = String::new();
        if let Some(csrf) = csrf {
            let _ = write!(body, "csrf={}&", encode(csrf));
        }
        let _ = write!(
            body,
            "key={}&prompt=add%20hello&repo={}&base_ref=main&environment=",
            encode(key),
            encode(REPO)
        );
        for (name, value) in extra {
            let _ = write!(body, "&{name}={}", encode(value));
        }
        self.fetch("POST", "/submit", &who.cookie, &body).await
    }

    async fn platform_off(&self, key: &str) -> Option<bool> {
        sqlx::query_scalar("SELECT platform_off FROM jobs WHERE idempotency_key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    async fn jobs(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM jobs")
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

fn encode(value: &str) -> String {
    value.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

#[sqlx::test]
async fn the_submit_form_shows_the_platform_checkbox_and_its_warning(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let page = h.fetch("GET", "/submit", &alice.cookie, "").await;
    assert_eq!(page.status, 200);
    assert!(
        page.body.contains("id=\"job-platform-off\""),
        "{}",
        page.body
    );
    assert!(page.body.contains("name=\"platform_off\""));
    assert!(page.body.contains("id=\"job-platform-warning\""));
    assert!(!page.body.contains("checked"));
    h.finish().await;
}

#[sqlx::test]
async fn a_checked_box_records_platform_off(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let csrf = alice.csrf.clone();
    let page = h
        .submit(&alice, Some(&csrf), "k-off", &[("platform_off", "1")])
        .await;
    assert_eq!(page.status, 303);
    assert!(page.location.starts_with("/jobs/"), "{}", page.location);
    assert_eq!(h.platform_off("k-off").await, Some(true));
    h.finish().await;
}

#[sqlx::test]
async fn a_missing_field_keeps_the_platform_layer_on(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let csrf = alice.csrf.clone();
    let page = h.submit(&alice, Some(&csrf), "k-on", &[]).await;
    assert_eq!(page.status, 303);
    assert!(page.location.starts_with("/jobs/"), "{}", page.location);
    assert_eq!(h.platform_off("k-on").await, Some(false));
    h.finish().await;
}

#[sqlx::test]
async fn a_hostile_platform_value_is_refused_without_echo(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let csrf = alice.csrf.clone();
    for (n, value) in [HOSTILE, "", "0", "on", "true", "off", "1 ", "11"]
        .iter()
        .enumerate()
    {
        let key = format!("k-hostile-{n}");
        let page = h
            .submit(&alice, Some(&csrf), &key, &[("platform_off", value)])
            .await;
        assert_eq!(page.status, 200, "{value:?}");
        assert!(page.body.contains("id=\"notice\""), "{value:?}");
        assert!(!page.body.contains("<script>alert"));
    }
    assert_eq!(h.jobs().await, 0);
    let notice = h
        .fetch("GET", "/submit?notice=platform", &alice.cookie, "")
        .await;
    assert!(notice.body.contains("id=\"notice\""));
    assert!(!notice.body.contains("<script>alert"));
    h.finish().await;
}

#[sqlx::test]
async fn a_bad_platform_value_keeps_the_entered_form(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let csrf = alice.csrf.clone();
    let page = h
        .submit(
            &alice,
            Some(&csrf),
            "k-keep",
            &[("platform_off", "on"), ("open_pr", "1")],
        )
        .await;
    assert_eq!(page.status, 200);
    assert!(
        page.body
            .contains("The Platform layer field was not understood."),
        "{}",
        page.body
    );
    assert!(page.body.contains(">add hello</textarea>"), "{}", page.body);
    assert!(
        page.body.contains(&format!("value=\"{REPO}\"")),
        "{}",
        page.body
    );
    assert!(page.body.contains("name=\"open_pr\" value=\"1\" checked"));
    assert!(
        !page
            .body
            .contains("name=\"platform_off\" value=\"1\" checked")
    );
    assert!(!page.body.contains("value=\"k-keep\""));
    assert_eq!(h.jobs().await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn a_submit_without_the_csrf_token_stores_no_job(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    for csrf in [None, Some(""), Some("wrong")] {
        let page = h
            .submit(&alice, csrf, "k-csrf", &[("platform_off", "1")])
            .await;
        assert_eq!(page.status, 403, "{csrf:?}");
    }
    assert_eq!(h.jobs().await, 0);
    h.finish().await;
}

fn opening_tag(html: &str, marker: &str) -> String {
    let at = html.find(marker).unwrap();
    let start = html[..at].rfind('<').unwrap();
    let end = start + html[start..].find('>').unwrap();
    html[start..end].to_owned()
}

#[sqlx::test]
async fn the_warning_wraps_and_both_checkbox_labels_match(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let page = h.fetch("GET", "/submit", &alice.cookie, "").await;
    assert_eq!(page.status, 200);
    let warning = opening_tag(&page.body, "id=\"job-platform-warning\"");
    assert!(warning.starts_with("<p"), "{warning}");
    assert!(!warning.contains("label"), "{warning}");
    let pr = opening_tag(&page.body, "for=\"job-pr\"");
    let off = opening_tag(&page.body, "for=\"job-platform-off\"");
    let class = |tag: &str| {
        tag[tag.find("class=").unwrap()..]
            .split('"')
            .nth(1)
            .unwrap()
            .to_owned()
    };
    assert_eq!(class(&pr), class(&off), "{pr} vs {off}");
    let before = |marker: &str| {
        let at = page.body.find(marker).unwrap();
        page.body[..at].rfind("<fieldset").unwrap_or(0)
            > page.body[..at].rfind("</fieldset>").unwrap_or(0)
    };
    assert_eq!(before("for=\"job-pr\""), before("for=\"job-platform-off\""));
    h.finish().await;
}

#[sqlx::test]
async fn a_web_submit_takes_the_default_ready_login(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    sqlx::query(
        "INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint, host, \
         label, login_state) SELECT id, 'claude_login', 'resident', NULL, NULL, '', 'claude', \
         'work', 'ready' FROM users WHERE username = 'alice'",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    let csrf = alice.csrf.clone();
    let page = h.submit(&alice, Some(&csrf), "k-login", &[]).await;
    assert_eq!(page.status, 303);
    let login: Option<String> =
        sqlx::query_scalar("SELECT claude_login FROM jobs WHERE idempotency_key = 'k-login'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(login.as_deref(), Some("work"));
    h.finish().await;
}

#[sqlx::test]
async fn a_double_submit_with_one_key_keeps_the_first_login(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    for label in ["work", "home"] {
        sqlx::query(
            "INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint, \
             host, label, login_state) SELECT id, 'claude_login', 'resident', NULL, NULL, '', \
             'claude', $1, 'ready' FROM users WHERE username = 'alice'",
        )
        .bind(label)
        .execute(&h.pool)
        .await
        .unwrap();
    }
    let csrf = alice.csrf.clone();
    let first = h.submit(&alice, Some(&csrf), "k-twice", &[]).await;
    let second = h.submit(&alice, Some(&csrf), "k-twice", &[]).await;
    assert_eq!(first.status, 303);
    assert_eq!(second.status, 303);
    assert_eq!(second.location, first.location);
    assert!(second.location.starts_with("/jobs/"));
    assert_eq!(h.jobs().await, 1);
    h.finish().await;
}
