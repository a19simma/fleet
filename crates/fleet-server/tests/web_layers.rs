//! The `/layers/platform` page: any signed-in user reads the newest Platform layer, only an
//! admin sees and posts the edit form. Covers no session, a non-admin, an admin, a demoted
//! admin, missing and wrong CSRF tokens, the byte cap, the per-route body limit that admits a
//! cap-sized text after form encoding, and escaping. The tests need a Postgres
//! superuser URL in `DATABASE_URL` for `#[sqlx::test]` and live in their own binary because
//! each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::Users;
use fleet_server::layers::{self, MAX_LAYER_TEXT_BYTES};
use fleet_server::service::serve_with_web;
use fleet_server::store::Store;
use fleet_server::web::{MAX_BODY_BYTES, MAX_LAYER_FORM_BYTES, SESSION_COOKIE, Web, WebAuth};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tonic::transport::server::TcpIncoming;

const WAIT: Duration = Duration::from_secs(20);
const ORIGIN: &str = "https://fleet.example.com";
const PATH: &str = "/layers/platform";

struct Session {
    cookie: String,
    csrf: String,
    user_id: i64,
}

struct Reply {
    status: u16,
    location: String,
    body: String,
}

struct Harness {
    addr: SocketAddr,
    pool: PgPool,
    users: Users,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Harness {
    async fn start(pool: PgPool) -> Self {
        let store = Store::new(pool.clone());
        store.migrate().await.unwrap();
        let users = Users::new(pool.clone());
        let auth = WebAuth::new(pool.clone(), users.clone(), ORIGIN, Some("example.com")).unwrap();
        let bearer = BearerAuth::new(
            &Token::new("box-token-0123456789abcdef0123456789".to_owned()).unwrap(),
            None,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, rx) = oneshot::channel::<()>();
        let web = Web::with_console(auth, None, store.clone());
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

    async fn session(&self, name: &str, seed: char, admin: bool) -> Session {
        let user_id: i64 =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
                .bind(name)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        if admin {
            self.users.set_admin(user_id, true).await.unwrap();
        }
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

    async fn versions(&self) -> Vec<(i32, String)> {
        sqlx::query_as("SELECT version, hash FROM platform_layer_versions ORDER BY version")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn send(&self, method: &str, cookie: Option<&str>, body: Option<&str>) -> Reply {
        self.send_to(method, PATH, cookie, body).await
    }

    async fn send_to(
        &self,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        body: Option<&str>,
    ) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let body = body.unwrap_or_default();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nOrigin: {ORIGIN}\r\nContent-Length: {}\r\n",
            body.len()
        );
        if method == "POST" {
            request.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
        }
        if let Some(cookie) = cookie {
            let _ = write!(request, "Cookie: {cookie}\r\n");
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
        Reply {
            status,
            location,
            body: page.to_owned(),
        }
    }

    async fn refused(&self, who: Option<&Session>, body: &str, want: (u16, &str)) -> Reply {
        let before = self.versions().await;
        let reply = self
            .send("POST", who.map(|s| s.cookie.as_str()), Some(body))
            .await;
        assert_eq!((reply.status, reply.location.as_str()), want);
        assert_eq!(self.versions().await, before);
        reply
    }

    async fn control(&self, admin: &Session) {
        let reply = self
            .send(
                "POST",
                Some(&admin.cookie),
                Some(&edit_body(&admin.csrf, "control")),
            )
            .await;
        assert_eq!((reply.status, reply.location.as_str()), (303, PATH));
        assert_eq!(
            self.versions().await.last().map(|row| row.1.clone()),
            Some(layers::layer_hash("control"))
        );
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

fn edit_body(csrf: &str, text: &str) -> String {
    format!("csrf={}&text={}", encode(csrf), encode(text))
}

#[sqlx::test]
async fn get_without_a_session_redirects_to_login(pool: PgPool) {
    let h = Harness::start(pool).await;
    let reply = h.send("GET", None, None).await;
    assert_eq!((reply.status, reply.location.as_str()), (303, "/login"));
    h.finish().await;
}

#[sqlx::test]
async fn post_without_a_session_redirects_to_login_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    h.refused(None, &edit_body("anything", "new"), (303, "/login"))
        .await;
    h.finish().await;
}

#[sqlx::test]
async fn a_non_admin_reads_the_layer_without_the_edit_form(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let alice = h.session("alice", 'a', false).await;
    layers::set_platform(&h.pool, root.user_id, "platform rules v1")
        .await
        .unwrap();
    let reply = h.send("GET", Some(&alice.cookie), None).await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains("platform rules v1"));
    assert!(
        reply
            .body
            .contains(&layers::layer_hash("platform rules v1"))
    );
    assert!(!reply.body.contains("name=\"text\""));
    assert!(reply.body.contains("href=\"/layers/platform\""));
    h.finish().await;
}

#[sqlx::test]
async fn an_admin_sees_the_edit_form_with_the_current_text(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    layers::set_platform(&h.pool, root.user_id, "platform rules v1")
        .await
        .unwrap();
    let reply = h.send("GET", Some(&root.cookie), None).await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains("name=\"text\""));
    assert!(reply.body.contains(&format!("value=\"{}\"", root.csrf)));
    assert!(
        reply
            .body
            .contains("method=\"post\" action=\"/layers/platform\"")
    );
    h.finish().await;
}

#[sqlx::test]
async fn the_page_says_when_no_layer_is_set(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a', false).await;
    let reply = h.send("GET", Some(&alice.cookie), None).await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains("No Platform layer is set."));
    h.finish().await;
}

#[sqlx::test]
async fn layer_text_renders_escaped(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    layers::set_platform(&h.pool, root.user_id, "<script>alert(1)</script>")
        .await
        .unwrap();
    let reply = h.send("GET", Some(&root.cookie), None).await;
    assert_eq!(reply.status, 200);
    assert!(!reply.body.contains("<script>alert(1)"));
    assert!(reply.body.contains("&lt;script&gt;alert(1)"));
    h.finish().await;
}

#[sqlx::test]
async fn a_non_admin_post_with_a_valid_csrf_is_forbidden_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a', false).await;
    h.refused(Some(&alice), &edit_body(&alice.csrf, "hijack"), (403, ""))
        .await;
    h.finish().await;
}

#[sqlx::test]
async fn a_demoted_admin_post_is_forbidden_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    h.users.set_admin(root.user_id, false).await.unwrap();
    h.refused(Some(&root), &edit_body(&root.csrf, "late"), (403, ""))
        .await;
    h.finish().await;
}

#[sqlx::test]
async fn an_admin_post_without_csrf_is_forbidden_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    h.refused(Some(&root), "text=new", (403, "")).await;
    h.finish().await;
}

#[sqlx::test]
async fn an_admin_post_with_a_wrong_csrf_is_forbidden_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let alice = h.session("alice", 'a', false).await;
    h.refused(Some(&root), &edit_body(&alice.csrf, "new"), (403, ""))
        .await;
    h.finish().await;
}

#[sqlx::test]
async fn an_admin_post_without_text_is_a_fixed_bad_request(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let body = format!("csrf={}&note=echo-me-not", encode(&root.csrf));
    let reply = h.refused(Some(&root), &body, (400, "")).await;
    assert!(reply.body.contains("the layer text is missing"));
    assert!(!reply.body.contains("echo-me-not"));
    h.finish().await;
}

#[sqlx::test]
async fn an_admin_post_stores_a_new_version_with_lf_line_ends(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let reply = h
        .send(
            "POST",
            Some(&root.cookie),
            Some(&edit_body(&root.csrf, "line one\r\nline two")),
        )
        .await;
    assert_eq!((reply.status, reply.location.as_str()), (303, PATH));
    assert_eq!(
        h.versions().await,
        vec![(1, layers::layer_hash("line one\nline two"))]
    );
    let same = h
        .send(
            "POST",
            Some(&root.cookie),
            Some(&edit_body(&root.csrf, "line one\nline two")),
        )
        .await;
    assert_eq!(same.status, 303);
    assert_eq!(h.versions().await.len(), 1);
    h.finish().await;
}

#[sqlx::test]
async fn an_admin_post_of_a_cap_sized_text_that_triples_in_encoding_is_stored(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let text = "!".repeat(MAX_LAYER_TEXT_BYTES);
    let body = edit_body(&root.csrf, &text);
    assert!(body.len() > 3 * MAX_LAYER_TEXT_BYTES);
    let reply = h.send("POST", Some(&root.cookie), Some(&body)).await;
    assert_eq!((reply.status, reply.location.as_str()), (303, PATH));
    assert_eq!(h.versions().await, vec![(1, layers::layer_hash(&text))]);
    h.finish().await;
}

#[sqlx::test]
async fn an_admin_post_one_byte_over_the_cap_is_refused_without_echo(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let text = "!".repeat(MAX_LAYER_TEXT_BYTES + 1);
    let body = edit_body(&root.csrf, &text);
    assert!(body.len() <= MAX_LAYER_FORM_BYTES);
    let before = h.versions().await;
    let reply = h.send("POST", Some(&root.cookie), Some(&body)).await;
    assert_eq!(reply.status, 400);
    assert!(reply.body.contains(fleet_proto::ERR_LAYER_TOO_LARGE));
    assert!(!reply.body.contains("!!!!!!!!"));
    assert_eq!(h.versions().await, before);
    h.control(&root).await;
    h.finish().await;
}

#[sqlx::test]
async fn multibyte_text_under_the_cap_in_chars_but_over_in_bytes_is_refused(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let text = "\u{e9}".repeat(MAX_LAYER_TEXT_BYTES / 2 + 1);
    assert!(text.chars().count() <= MAX_LAYER_TEXT_BYTES);
    assert!(text.len() > MAX_LAYER_TEXT_BYTES);
    let before = h.versions().await;
    let reply = h
        .send(
            "POST",
            Some(&root.cookie),
            Some(&edit_body(&root.csrf, &text)),
        )
        .await;
    assert_eq!(reply.status, 400);
    assert!(reply.body.contains(fleet_proto::ERR_LAYER_TOO_LARGE));
    assert!(!reply.body.contains("\u{e9}\u{e9}\u{e9}\u{e9}"));
    assert_eq!(h.versions().await, before);
    h.control(&root).await;
    h.finish().await;
}

#[sqlx::test]
async fn a_layer_body_over_the_route_limit_is_too_large_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let head = format!("csrf={}&text=", encode(&root.csrf));
    let body = format!(
        "{head}{}",
        "q".repeat(MAX_LAYER_FORM_BYTES + 1 - head.len())
    );
    assert_eq!(body.len(), MAX_LAYER_FORM_BYTES + 1);
    let reply = h.refused(Some(&root), &body, (413, "")).await;
    assert!(!reply.body.contains("qqqqqqqq"));
    h.control(&root).await;
    h.finish().await;
}

#[sqlx::test]
async fn another_admin_post_route_keeps_the_router_body_limit(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let head = format!("csrf={}&url=", encode(&root.csrf));
    let at_limit = format!("{head}{}", "q".repeat(MAX_BODY_BYTES - head.len()));
    let control = h
        .send_to("POST", "/repos/add", Some(&root.cookie), Some(&at_limit))
        .await;
    assert_ne!(control.status, 413);
    let over = format!("{at_limit}q");
    assert_eq!(over.len(), MAX_BODY_BYTES + 1);
    let reply = h
        .send_to("POST", "/repos/add", Some(&root.cookie), Some(&over))
        .await;
    assert_eq!(reply.status, 413);
    h.finish().await;
}

#[sqlx::test]
async fn an_unedited_save_of_text_starting_with_a_newline_stores_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let root = h.session("root", 'b', true).await;
    let text = "\nline one\nline two";
    layers::set_platform(&h.pool, root.user_id, text)
        .await
        .unwrap();
    let page = h.send("GET", Some(&root.cookie), None).await;
    assert_eq!(page.status, 200);
    let start = page.body.find("id=\"platform-layer-edit\"").unwrap();
    let rest = &page.body[start..];
    let rest = &rest[rest.find('>').unwrap() + 1..];
    let raw = &rest[..rest.find("</textarea>").unwrap()];
    let submitted = raw.strip_prefix('\n').unwrap_or(raw);
    assert_eq!(submitted, text);
    let reply = h
        .send(
            "POST",
            Some(&root.cookie),
            Some(&edit_body(&root.csrf, submitted)),
        )
        .await;
    assert_eq!((reply.status, reply.location.as_str()), (303, PATH));
    assert_eq!(h.versions().await.len(), 1);
    h.finish().await;
}
