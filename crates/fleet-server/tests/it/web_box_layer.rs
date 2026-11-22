//! The Box layer editor at `/box-tokens/layer`: a signed-in User reads and edits the Box layer
//! of a Box name they hold an active per-Box token for. Covers no session, CSRF, the hostile
//! Box name table (every miss answers one 404 body), the hostile mode table, CRLF
//! normalisation, the byte cap and the per-route body limit through the real router, and the
//! link from the Box token list. The tests need a Postgres superuser URL in `DATABASE_URL` for
//! `#[sqlx::test]` and live in their own binary because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use fleet_core::BoxName;
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::Users;
use fleet_server::cred::users::{BoxTokenLabel, BoxTokenTtl};
use fleet_server::layers::{
    self, BoxLayerMode, ERR_BOX_LAYER_VERSIONS, MAX_BOX_LAYER_VERSIONS, MAX_LAYER_TEXT_BYTES,
};
use fleet_server::service::serve_with_web;
use fleet_server::store::Store;
use fleet_server::web::{MAX_LAYER_FORM_BYTES, SESSION_COOKIE, Web, WebAuth};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tonic::transport::server::TcpIncoming;

const WAIT: Duration = Duration::from_secs(20);
const ORIGIN: &str = "https://fleet.example.com";
const PATH: &str = "/box-tokens/layer";
const MINE: &str = concat!("box-", "1");
const THEIRS: &str = concat!("box-", "2");
const REVOKED: &str = concat!("box-", "3");
const EXPIRED: &str = concat!("box-", "4");
const UNKNOWN: &str = concat!("box-", "9");
const TOO_LARGE: &str = "The layer text is too large.";
const ERR_MODE: &str = "box layer mode must be append or replace";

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

    async fn hold(&self, who: &Session, name: &str) -> i64 {
        let label = BoxTokenLabel::new("lab").unwrap();
        self.users
            .issue_box_token(
                who.user_id,
                &name.parse::<BoxName>().unwrap(),
                &label,
                BoxTokenTtl::default(),
            )
            .await
            .unwrap();
        sqlx::query_scalar("SELECT id FROM box_tokens WHERE box_name = $1 ORDER BY id DESC LIMIT 1")
            .bind(name)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn versions(&self) -> Vec<(i64, String, i32, String, String)> {
        sqlx::query_as(
            "SELECT user_id, box_name, version, mode, hash FROM box_layer_versions \
             ORDER BY user_id, box_name, version",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn send(&self, method: &str, path: &str, cookie: Option<&str>, body: &str) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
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

    async fn get(&self, who: &Session, query: &str) -> Reply {
        self.send("GET", &format!("{PATH}{query}"), Some(&who.cookie), "")
            .await
    }

    async fn post(&self, who: &Session, body: &str) -> Reply {
        self.send("POST", PATH, Some(&who.cookie), body).await
    }

    async fn refused(&self, who: &Session, body: &str, status: u16) -> Reply {
        let before = self.versions().await;
        let reply = self.post(who, body).await;
        assert_eq!((reply.status, reply.location.as_str()), (status, ""));
        assert_eq!(self.versions().await, before);
        reply
    }

    async fn control(&self, who: &Session, mode: &str, text: &str) {
        let reply = self.post(who, &edit(&who.csrf, MINE, mode, text)).await;
        assert_eq!(
            (reply.status, reply.location.as_str()),
            (303, format!("{PATH}?box={MINE}&saved=1").as_str())
        );
        let newest = layers::latest_box(&self.pool, who.user_id, &named(MINE))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(newest.hash, layers::layer_hash(text));
        assert_eq!(newest.mode.as_str(), mode);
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

fn named(raw: &str) -> BoxName {
    raw.parse().unwrap()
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

fn edit(csrf: &str, name: &str, mode: &str, text: &str) -> String {
    format!(
        "csrf={}&box={}&mode={}&text={}",
        encode(csrf),
        encode(name),
        encode(mode),
        encode(text)
    )
}

async fn owner_with_layers(h: &Harness) -> (Session, Session) {
    let alice = h.session("alice", 'a').await;
    let bob = h.session("bob", 'b').await;
    h.hold(&alice, MINE).await;
    h.hold(&bob, THEIRS).await;
    layers::set_box(
        &h.pool,
        bob.user_id,
        &named(THEIRS),
        BoxLayerMode::Append,
        "bob secret rules",
        MAX_BOX_LAYER_VERSIONS,
    )
    .await
    .unwrap();
    let revoked = h.hold(&alice, REVOKED).await;
    layers::set_box(
        &h.pool,
        alice.user_id,
        &named(REVOKED),
        BoxLayerMode::Append,
        "old revoked rules",
        MAX_BOX_LAYER_VERSIONS,
    )
    .await
    .unwrap();
    h.users
        .revoke_box_token(alice.user_id, revoked)
        .await
        .unwrap();
    h.hold(&alice, EXPIRED).await;
    layers::set_box(
        &h.pool,
        alice.user_id,
        &named(EXPIRED),
        BoxLayerMode::Replace,
        "old expired rules",
        MAX_BOX_LAYER_VERSIONS,
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE box_tokens SET expires_at = now() - interval '1 hour', \
         created_at = now() - interval '2 hours' WHERE box_name = $1",
    )
    .bind(EXPIRED)
    .execute(&h.pool)
    .await
    .unwrap();
    (alice, bob)
}

fn hostile_names() -> Vec<(&'static str, String)> {
    vec![
        ("another user's box", THEIRS.to_owned()),
        ("revoked token", REVOKED.to_owned()),
        ("expired token", EXPIRED.to_owned()),
        ("unknown valid name", UNKNOWN.to_owned()),
        ("empty", String::new()),
        ("upper case", MINE.to_uppercase()),
        ("trailing space", format!("{MINE} ")),
        ("leading space", format!(" {MINE}")),
        ("trailing CR", format!("{MINE}\r")),
        ("trailing CRLF", format!("{MINE}\r\n")),
        ("trailing NEL", format!("{MINE}\u{85}")),
        ("trailing U+2028", format!("{MINE}\u{2028}")),
        ("trailing NUL", format!("{MINE}\0")),
        ("path traversal", format!("{MINE}/../{THEIRS}")),
        ("backslash", format!("{MINE}\\x")),
        ("userinfo", format!("user@{MINE}")),
        ("colon", format!("{MINE}:1")),
        ("ipv6 literal", "[::1]".to_owned()),
        ("dot label", format!("{MINE}.")),
        ("non-ascii digit", "box-\u{661}".to_owned()),
        ("fullwidth digit", "box-\u{ff11}".to_owned()),
        ("over-long", format!("box-{}", "1".repeat(4096))),
        ("prefix only", "box-".to_owned()),
        ("sql quote", format!("{MINE}' OR '1'='1")),
    ]
}

#[sqlx::test]
async fn without_a_session_get_redirects_to_login_and_post_is_forbidden(pool: PgPool) {
    let h = Harness::start(pool).await;
    let get = h.send("GET", &format!("{PATH}?box={MINE}"), None, "").await;
    assert_eq!((get.status, get.location.as_str()), (303, "/login"));
    let post = h
        .send("POST", PATH, None, &edit("x", MINE, "append", "t"))
        .await;
    assert_eq!((post.status, post.location.as_str()), (403, ""));
    assert_eq!(h.versions().await.len(), 0);
    h.finish().await;
}

#[sqlx::test]
async fn the_owner_sees_mode_hash_text_escaped_and_the_edit_form(pool: PgPool) {
    let h = Harness::start(pool).await;
    let (alice, _) = owner_with_layers(&h).await;
    let text = "<script>alert(1)</script> rules";
    layers::set_box(
        &h.pool,
        alice.user_id,
        &named(MINE),
        BoxLayerMode::Replace,
        text,
        MAX_BOX_LAYER_VERSIONS,
    )
    .await
    .unwrap();
    let reply = h.get(&alice, &format!("?box={MINE}")).await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains("&lt;script&gt;alert(1)"));
    assert!(!reply.body.contains("<script>alert(1)"));
    assert!(reply.body.contains(&layers::layer_hash(text)));
    assert!(
        reply
            .body
            .contains("method=\"post\" action=\"/box-tokens/layer\"")
    );
    assert!(reply.body.contains(&format!("value=\"{}\"", alice.csrf)));
    assert!(reply.body.contains("name=\"text\""));
    assert!(reply.body.contains("value=\"replace\" selected"));
    assert!(!reply.body.contains("bob secret rules"));
    h.finish().await;
}

#[sqlx::test]
async fn the_owner_without_a_layer_sees_none_set_and_the_form(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let reply = h.get(&alice, &format!("?box={MINE}")).await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains("No Box layer is set."));
    assert!(reply.body.contains("name=\"text\""));
    h.finish().await;
}

#[sqlx::test]
async fn the_box_token_list_links_the_editor_for_active_tokens_only(pool: PgPool) {
    let h = Harness::start(pool).await;
    let (alice, _) = owner_with_layers(&h).await;
    let reply = h.send("GET", "/box-tokens", Some(&alice.cookie), "").await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains(&format!("href=\"{PATH}?box={MINE}\"")));
    assert!(
        !reply
            .body
            .contains(&format!("href=\"{PATH}?box={REVOKED}\""))
    );
    assert!(
        !reply
            .body
            .contains(&format!("href=\"{PATH}?box={EXPIRED}\""))
    );
    assert!(
        !reply
            .body
            .contains(&format!("href=\"{PATH}?box={THEIRS}\""))
    );
    h.finish().await;
}

#[sqlx::test]
async fn every_hostile_box_name_gets_the_same_404_on_get_and_post_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let (alice, _) = owner_with_layers(&h).await;
    let reference = h.get(&alice, &format!("?box={UNKNOWN}")).await;
    assert_eq!(reference.status, 404);
    let mut rows: Vec<(String, String)> = hostile_names()
        .into_iter()
        .map(|(label, name)| (label.to_owned(), format!("?box={}", encode(&name))))
        .collect();
    rows.push(("missing parameter".to_owned(), String::new()));
    rows.push(("no value".to_owned(), "?box".to_owned()));
    rows.push((
        "raw CRLF smuggle".to_owned(),
        format!("?box={MINE}%0D%0AX:1"),
    ));
    rows.push((
        "first of two wins".to_owned(),
        format!("?box={UNKNOWN}&box={MINE}"),
    ));
    for (label, query) in &rows {
        let reply = h.get(&alice, query).await;
        assert_eq!(reply.status, 404, "GET {label}");
        assert_eq!(reply.body, reference.body, "GET body {label}");
        assert!(!reply.body.contains("rules"), "GET leak {label}");
    }
    for (label, name) in hostile_names() {
        let reply = h
            .refused(&alice, &edit(&alice.csrf, &name, "append", "hijack"), 404)
            .await;
        assert_eq!(reply.body, reference.body, "POST body {label}");
    }
    let missing = format!("csrf={}&mode=append&text=hijack", encode(&alice.csrf));
    let reply = h.refused(&alice, &missing, 404).await;
    assert_eq!(reply.body, reference.body);
    let owned = h.get(&alice, &format!("?box={MINE}")).await;
    assert_eq!(owned.status, 200);
    h.control(&alice, "append", "control").await;
    h.finish().await;
}

#[sqlx::test]
async fn every_hostile_mode_is_refused_with_a_fixed_message(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let modes = [
        "",
        "Append",
        "APPEND",
        "Replace",
        "append ",
        " append",
        "append\r\n",
        "append\r",
        "append\u{85}",
        "append\u{2028}",
        "replace\0",
        "unspecified",
        "0",
        "1",
        "2",
        "append,replace",
        "appendreplace",
        "\u{430}ppend",
        "marker-echo-me-not",
    ];
    for mode in modes {
        let reply = h
            .refused(&alice, &edit(&alice.csrf, MINE, mode, "rules"), 400)
            .await;
        assert!(reply.body.contains(ERR_MODE), "mode {mode:?}");
        assert!(!reply.body.contains("marker-echo-me-not"));
    }
    let missing = format!("csrf={}&box={MINE}&text=rules", encode(&alice.csrf));
    let reply = h.refused(&alice, &missing, 400).await;
    assert!(reply.body.contains(ERR_MODE));
    h.control(&alice, "append", "control").await;
    h.control(&alice, "replace", "control").await;
    h.finish().await;
}

#[sqlx::test]
async fn a_post_without_or_with_a_wrong_csrf_is_forbidden_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let bob = h.session("bob", 'b').await;
    h.hold(&alice, MINE).await;
    h.refused(&alice, &format!("box={MINE}&mode=append&text=x"), 403)
        .await;
    h.refused(&alice, &edit(&bob.csrf, MINE, "append", "x"), 403)
        .await;
    h.control(&alice, "append", "control").await;
    h.finish().await;
}

#[sqlx::test]
async fn a_post_without_text_is_a_fixed_bad_request(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let body = format!(
        "csrf={}&box={MINE}&mode=append&note=echo-me-not",
        encode(&alice.csrf)
    );
    let reply = h.refused(&alice, &body, 400).await;
    assert!(reply.body.contains("the layer text is missing"));
    assert!(!reply.body.contains("echo-me-not"));
    h.finish().await;
}

#[sqlx::test]
async fn a_post_stores_lf_text_and_skips_an_unchanged_layer(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    h.control(&alice, "append", "line one\nline two").await;
    let crlf = h
        .post(
            &alice,
            &edit(&alice.csrf, MINE, "append", "line one\r\nline two"),
        )
        .await;
    assert_eq!(crlf.status, 303);
    assert_eq!(h.versions().await.len(), 1);
    h.control(&alice, "replace", "line one\nline two").await;
    let rows = h.versions().await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].2, 2);
    assert_eq!(rows[1].3, "replace");
    h.finish().await;
}

#[sqlx::test]
async fn a_cap_sized_text_that_triples_in_encoding_is_stored(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let text = "!".repeat(MAX_LAYER_TEXT_BYTES);
    let body = edit(&alice.csrf, MINE, "append", &text);
    assert!(body.len() > 3 * MAX_LAYER_TEXT_BYTES);
    assert!(body.len() <= MAX_LAYER_FORM_BYTES);
    h.control(&alice, "append", &text).await;
    h.finish().await;
}

#[sqlx::test]
async fn text_one_byte_over_the_cap_is_refused_without_echo(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let text = "!".repeat(MAX_LAYER_TEXT_BYTES + 1);
    let body = edit(&alice.csrf, MINE, "append", &text);
    assert!(body.len() <= MAX_LAYER_FORM_BYTES);
    let reply = h.refused(&alice, &body, 400).await;
    assert_inline_error(&reply, TOO_LARGE, &text, "append");
    h.control(&alice, "append", "control").await;
    h.finish().await;
}

#[sqlx::test]
async fn multibyte_text_under_the_cap_in_chars_but_over_in_bytes_is_refused(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let text = "\u{e9}".repeat(MAX_LAYER_TEXT_BYTES / 2 + 1);
    assert!(text.chars().count() <= MAX_LAYER_TEXT_BYTES);
    assert!(text.len() > MAX_LAYER_TEXT_BYTES);
    let reply = h
        .refused(&alice, &edit(&alice.csrf, MINE, "replace", &text), 400)
        .await;
    assert_inline_error(&reply, TOO_LARGE, &text, "replace");
    h.control(&alice, "append", "control").await;
    h.finish().await;
}

#[sqlx::test]
async fn the_route_body_limit_admits_its_size_and_refuses_one_byte_more(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let head = format!("csrf={}&box={MINE}&mode=append&text=", encode(&alice.csrf));
    let at_limit = format!("{head}{}", "q".repeat(MAX_LAYER_FORM_BYTES - head.len()));
    assert_eq!(at_limit.len(), MAX_LAYER_FORM_BYTES);
    let reply = h.refused(&alice, &at_limit, 400).await;
    assert!(reply.body.contains(TOO_LARGE));
    let over = format!("{at_limit}q");
    let reply = h.refused(&alice, &over, 413).await;
    assert!(!reply.body.contains("qqqqqqqq"));
    h.control(&alice, "append", "control").await;
    h.finish().await;
}

fn element<'a>(html: &'a str, id: &str) -> &'a str {
    let at = html.find(&format!("id=\"{id}\"")).unwrap();
    let start = html[..at].rfind('<').unwrap();
    let close = html[start..].find('>').unwrap();
    let name = html[start + 1..].split([' ', '>']).next().unwrap();
    let end = html[start..]
        .find(&format!("</{name}>"))
        .map_or(start + close + 1, |end| start + end);
    &html[start..end]
}

fn opening(html: &str, id: &str) -> String {
    let tag = element(html, id);
    tag[..tag.find('>').unwrap()].to_owned()
}

fn assert_inline_error(reply: &Reply, message: &str, text: &str, mode: &str) {
    assert_eq!(reply.status, 400);
    assert!(reply.body.starts_with("<!DOCTYPE html>"));
    let alert = element(&reply.body, "box-layer-error");
    assert!(alert.contains("role=\"alert\""), "{alert}");
    assert!(alert.contains(message), "{alert}");
    assert!(!alert.contains(&text[..text.len().min(8)]), "{alert}");
    let open = opening(&reply.body, "box-layer-edit");
    assert!(open.contains("aria-invalid=\"true\""), "{open}");
    assert!(open.contains("box-layer-error"), "{open}");
    assert_eq!(textarea_value(&reply.body, "box-layer-edit"), text);
    assert!(reply.body.contains(&format!("value=\"{mode}\" selected")));
}

fn textarea_value(page: &str, id: &str) -> String {
    let start = page.find(&format!("id=\"{id}\"")).unwrap();
    let rest = &page[start..];
    let rest = &rest[rest.find('>').unwrap() + 1..];
    let raw = &rest[..rest.find("</textarea>").unwrap()];
    raw.strip_prefix('\n').unwrap_or(raw).to_owned()
}

#[sqlx::test]
async fn an_unedited_save_of_text_starting_with_a_newline_stores_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let text = "\nline one\nline two";
    h.control(&alice, "append", text).await;
    let page = h.get(&alice, &format!("?box={MINE}")).await;
    assert_eq!(page.status, 200);
    let submitted = textarea_value(&page.body, "box-layer-edit");
    assert_eq!(submitted, text);
    let reply = h
        .post(&alice, &edit(&alice.csrf, MINE, "append", &submitted))
        .await;
    assert_eq!(reply.status, 303);
    assert_eq!(h.versions().await.len(), 1);
    h.finish().await;
}

#[sqlx::test]
async fn the_get_percent_decodes_the_box_query(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    h.control(&alice, "append", "decoded rules").await;
    let reply = h
        .get(&alice, &format!("?box={}", MINE.replace('-', "%2D")))
        .await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains("decoded rules"));
    h.finish().await;
}

#[sqlx::test]
async fn a_bad_box_name_gets_404_before_any_layer_query(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let mut lock = h.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE box_tokens, box_layer_versions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let quick = Duration::from_secs(5);
    for bad in [
        String::new(),
        "box-".to_owned(),
        MINE.to_uppercase(),
        format!("{MINE}x"),
    ] {
        let get = tokio::time::timeout(quick, h.get(&alice, &format!("?box={}", encode(&bad))))
            .await
            .unwrap();
        assert_eq!(get.status, 404, "get {bad:?}");
        let post = tokio::time::timeout(
            quick,
            h.post(&alice, &edit(&alice.csrf, &bad, "append", "x")),
        )
        .await
        .unwrap();
        assert_eq!(
            (post.status, post.location.as_str()),
            (404, ""),
            "post {bad:?}"
        );
    }
    let query = format!("?box={MINE}");
    {
        let control = h.get(&alice, &query);
        tokio::pin!(control);
        assert!(
            tokio::time::timeout(Duration::from_millis(500), &mut control)
                .await
                .is_err()
        );
        lock.rollback().await.unwrap();
        let control = tokio::time::timeout(quick, control).await.unwrap();
        assert_eq!(control.status, 200);
    }
    assert_eq!(h.versions().await, Vec::new());
    h.finish().await;
}

#[sqlx::test]
async fn a_post_past_the_version_cap_is_refused_and_writes_nothing(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    sqlx::query(
        "INSERT INTO box_layer_versions (user_id, box_name, version, mode, text, hash) \
         SELECT $1, $2, g, 'append', 'seed ' || g, \
         encode(sha256(convert_to('seed ' || g, 'UTF8')), 'hex') \
         FROM generate_series(1, $3) g",
    )
    .bind(alice.user_id)
    .bind(MINE)
    .bind(MAX_BOX_LAYER_VERSIONS - 1)
    .execute(&h.pool)
    .await
    .unwrap();
    h.control(&alice, "append", "the last allowed version")
        .await;
    assert_eq!(
        i64::try_from(h.versions().await.len()).unwrap(),
        MAX_BOX_LAYER_VERSIONS
    );
    let reply = h
        .refused(
            &alice,
            &edit(&alice.csrf, MINE, "append", "echo-me-not"),
            400,
        )
        .await;
    assert!(reply.body.contains(ERR_BOX_LAYER_VERSIONS));
    assert!(!reply.body.contains("echo-me-not"));
    h.finish().await;
}

#[sqlx::test]
async fn the_editor_caps_the_textarea_and_explains_the_modes(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let page = h.get(&alice, &format!("?box={MINE}")).await;
    assert_eq!(page.status, 200);
    let edit = opening(&page.body, "box-layer-edit");
    assert!(
        edit.contains(&format!("maxlength=\"{MAX_LAYER_TEXT_BYTES}\"")),
        "{edit}"
    );
    let select = opening(&page.body, "box-layer-mode");
    assert!(
        select.contains("aria-describedby=\"box-layer-mode-hint\""),
        "{select}"
    );
    let hint = element(&page.body, "box-layer-mode-hint");
    for want in [
        "append",
        "after the Profile text",
        "replace",
        "takes the place of the Profile text",
        "Platform layer stays",
    ] {
        assert!(hint.contains(want), "{want}: {hint}");
    }
    h.finish().await;
}

#[sqlx::test]
async fn an_empty_box_layer_shows_an_empty_state_line(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    h.control(&alice, "replace", "").await;
    let page = h.get(&alice, &format!("?box={MINE}")).await;
    assert_eq!(page.status, 200);
    assert!(!page.body.contains("id=\"box-layer-text\""));
    assert!(element(&page.body, "box-layer-empty").contains("The Box layer is empty."));
    h.finish().await;
}

#[sqlx::test]
async fn the_box_layer_text_wraps_long_unbroken_lines(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    h.control(&alice, "append", &"x".repeat(500)).await;
    let page = h.get(&alice, &format!("?box={MINE}")).await;
    assert!(opening(&page.body, "box-layer-text").contains("wrap-anywhere"));
    h.finish().await;
}

#[sqlx::test]
async fn a_save_shows_a_status_line_naming_the_saved_version(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    h.control(&alice, "append", "rules").await;
    let page = h.get(&alice, &format!("?box={MINE}&saved=1")).await;
    assert_eq!(page.status, 200);
    let status = element(&page.body, "box-layer-saved");
    assert!(status.contains("role=\"status\""), "{status}");
    assert!(status.contains("Saved Box layer version 1."), "{status}");
    for query in [
        format!("?box={MINE}"),
        format!("?box={MINE}&saved=echo-me-not"),
    ] {
        let plain = h.get(&alice, &query).await;
        assert_eq!(plain.status, 200, "{query}");
        assert!(!plain.body.contains("role=\"status\""), "{query}");
        assert!(!plain.body.contains("echo-me-not"), "{query}");
    }
    h.finish().await;
}

#[sqlx::test]
async fn an_invalid_mode_and_an_unknown_box_render_the_html_error_page(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let mode = h
        .refused(
            &alice,
            &edit(&alice.csrf, MINE, "echo-me-not", "rules"),
            400,
        )
        .await;
    let unknown = h.get(&alice, &format!("?box={UNKNOWN}")).await;
    for (reply, status) in [(&mode, 400), (&unknown, 404)] {
        assert_eq!(reply.status, status);
        assert!(reply.body.starts_with("<!DOCTYPE html>"), "{}", reply.body);
        assert!(reply.body.contains("<html lang=\"en\""));
        assert!(reply.body.contains("<title>"));
        assert_eq!(reply.body.matches("<h1").count(), 1);
        assert!(reply.body.contains("href=\"/\""));
        assert!(!reply.body.contains("echo-me-not"));
    }
    assert!(mode.body.contains(">Bad request</h1>"), "{}", mode.body);
    assert!(!mode.body.contains("bad request:"), "{}", mode.body);
    assert!(
        mode.body.contains(&format!(">{ERR_MODE}</p>")),
        "{}",
        mode.body
    );
    h.finish().await;
}

#[sqlx::test]
async fn the_box_token_list_puts_the_actions_beside_the_box_name(pool: PgPool) {
    let h = Harness::start(pool).await;
    let (alice, _) = owner_with_layers(&h).await;
    let reply = h.send("GET", "/box-tokens", Some(&alice.cookie), "").await;
    assert_eq!(reply.status, 200);
    let head =
        &reply.body[reply.body.find("<thead>").unwrap()..reply.body.find("</thead>").unwrap()];
    let names: Vec<&str> = head
        .split("<th")
        .skip(2)
        .map(|cell| {
            let inner = &cell[cell.find('>').unwrap() + 1..];
            &inner[..inner.find("</th>").unwrap()]
        })
        .collect();
    assert_eq!(
        names,
        [
            "Box",
            "Actions",
            "Label",
            "Created",
            "Expires",
            "Last used",
            "Status"
        ]
    );
    assert_eq!(head.matches("scope=\"col\"").count(), 7, "{head}");
    let row_start = reply.body.find(&format!("<td>{MINE}</td>")).unwrap();
    let row = &reply.body[row_start..];
    let row = &row[..row.find("</tr>").unwrap()];
    let second = row.split("<td").nth(2).unwrap();
    assert!(second.contains("Layer"), "{row}");
    assert!(second.contains("Revoke"), "{row}");
    h.finish().await;
}

fn row_of<'a>(body: &'a str, name: &str) -> &'a str {
    let start = body.find(&format!("<td>{name}</td>")).unwrap_or_default();
    let row = &body[start..];
    &row[..row.find("</tr>").unwrap_or_default()]
}

#[sqlx::test]
async fn each_token_row_names_its_box_in_the_layer_and_revoke_labels(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    h.hold(&alice, UNKNOWN).await;
    let reply = h.send("GET", "/box-tokens", Some(&alice.cookie), "").await;
    assert_eq!(reply.status, 200);
    for name in [MINE, UNKNOWN] {
        let row = row_of(&reply.body, name);
        assert!(
            row.contains(&format!("aria-label=\"Layer for {name}\"")),
            "{row}"
        );
        assert!(
            row.contains(&format!("aria-label=\"Revoke {name}\"")),
            "{row}"
        );
    }
    h.finish().await;
}

#[sqlx::test]
async fn the_token_table_scroller_is_a_focusable_labelled_region(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    h.hold(&alice, MINE).await;
    let reply = h.send("GET", "/box-tokens", Some(&alice.cookie), "").await;
    let at = reply.body.find("<table").unwrap_or_default();
    let before = &reply.body[..at];
    let open = &before[before.rfind("<div").unwrap_or_default()..];
    assert!(open.contains("overflow-x-auto"), "{open}");
    assert!(open.contains("tabindex=\"0\""), "{open}");
    assert!(open.contains("role=\"region\""), "{open}");
    assert!(open.contains("aria-label=\"Box tokens\""), "{open}");
    h.finish().await;
}

#[sqlx::test]
async fn the_issue_form_explains_the_box_name_format(pool: PgPool) {
    let h = Harness::start(pool).await;
    let alice = h.session("alice", 'a').await;
    let reply = h.send("GET", "/box-tokens", Some(&alice.cookie), "").await;
    let input = &reply.body[reply.body.find("id=\"box-name\"").unwrap_or_default()..];
    let input = &input[..input.find('>').unwrap_or_default()];
    assert!(
        input.contains("aria-describedby=\"box-name-hint\""),
        "{input}"
    );
    let hint = element(&reply.body, "box-name-hint");
    assert!(hint.contains("box- followed by digits"), "{hint}");
    h.finish().await;
}
