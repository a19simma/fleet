//! F7, F9, F10, F11: the path proxy to the fleet-server web router, over real sockets.

#[path = "fake/web.rs"]
mod fake_web;

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use fake_web::{Answer, FakeWeb};
use s4_prerender_stream::{
    BAD_REQUEST, LogLimits, MAX_NEXT_LENGTH, MAX_PROXY_BODY, MAX_PROXY_PATH, RESPONSE_HEAD_TIMEOUT,
    UPSTREAM_DOWN, Upstream, WebProxy,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use url::Url;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const OUTER: Duration = Duration::from_secs(5);
const MAX_READ: u64 = 1 << 20;
const ORIGIN: &str = "https://fleet.example";

struct Bff {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Bff {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn bff(web: &str) -> Result<Bff, Box<dyn std::error::Error + Send + Sync>> {
    serve(WebProxy::new(&Url::parse(ORIGIN)?, &Url::parse(web)?)?).await
}

async fn serve(proxy: WebProxy) -> Result<Bff, Box<dyn std::error::Error + Send + Sync>> {
    let stream = LogLimits::default();
    let upstream = Upstream::lazy(
        "http://127.0.0.1:1",
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    )?;
    let app = s4_prerender_stream::app(stream, upstream, proxy);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    Ok(Bff { addr, task })
}

struct Raw {
    status: u16,
    head: String,
    body: String,
}

impl Raw {
    fn header(&self, name: &str) -> Vec<String> {
        let prefix = format!("{name}:");
        self.head
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with(&prefix))
            .map(|l| l[prefix.len()..].trim().to_owned())
            .collect()
    }
}

fn parse(bytes: &[u8]) -> Raw {
    let text = String::from_utf8_lossy(bytes).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Raw {
        status,
        head: head.to_owned(),
        body: body.to_owned(),
    }
}

async fn send(
    addr: SocketAddr,
    request: &[u8],
) -> Result<Raw, Box<dyn std::error::Error + Send + Sync>> {
    let mut socket = TcpStream::connect(addr).await?;
    socket.write_all(request).await?;
    let mut out = Vec::new();
    tokio::time::timeout(OUTER, (&mut socket).take(MAX_READ).read_to_end(&mut out)).await??;
    Ok(parse(&out))
}

async fn get(
    addr: SocketAddr,
    target: &str,
    extra: &str,
) -> Result<Raw, Box<dyn std::error::Error + Send + Sync>> {
    let req =
        format!("GET {target} HTTP/1.1\r\nHost: fleet.example\r\n{extra}Connection: close\r\n\r\n");
    send(addr, req.as_bytes()).await
}

struct Probe {
    row: &'static str,
    hostile: String,
    control: String,
}

fn probe(row: &'static str, hostile: &str, control: &str) -> Probe {
    Probe {
        row,
        hostile: hostile.to_owned(),
        control: control.to_owned(),
    }
}

fn hostile() -> Vec<Probe> {
    let over = format!("/work/{}", "a".repeat(MAX_PROXY_PATH + 1 - "/work/".len()));
    let at = format!("/work/{}", "a".repeat(MAX_PROXY_PATH - "/work/".len()));
    let over_query = format!("/work?{}", "a".repeat(MAX_PROXY_PATH + 1 - "/work?".len()));
    let at_query = format!("/work?{}", "a".repeat(MAX_PROXY_PATH - "/work?".len()));
    vec![
        probe("CR", "/work/a%0db", "/work/ab"),
        probe("LF", "/work/a%0ab", "/work/ab"),
        probe(
            "CRLF",
            "/work/%0d%0aSet-Cookie:%20x=1",
            "/work/Set-Cookie:x=1",
        ),
        probe("NEL", "/work/a%c2%85b", "/work/ab"),
        probe("U+2028", "/work/a%e2%80%a8b", "/work/ab"),
        probe("U+2029", "/work/a%e2%80%a9b", "/work/ab"),
        probe("%2f", "/work/a%2fb", "/work/a%41b"),
        probe("%2F", "/work/a%2Fb", "/work/a%41b"),
        probe("%5c", "/work/a%5cb", "/work/a%41b"),
        probe("%5C", "/work/a%5Cb", "/work/a%41b"),
        probe("// leading", "//evil.example/work", "/work/evil.example"),
        probe("empty segment", "/work//x", "/work/x"),
        probe("NUL", "/work/a%00b", "/work/ab"),
        probe("%00 alone", "/work/%00", "/work/0"),
        probe("non-ASCII", "/work/%c3%a9", "/work/e"),
        probe("space", "/work/a%20b", "/work/ab"),
        probe("lone %", "/work/%", "/work/x"),
        probe("bad escape", "/work/%zz", "/work/zz"),
        probe("%252e%252e", "/work/%252e%252e/api", "/work/252e252e/api"),
        probe("%252f", "/work/%252fx", "/work/252fx"),
        probe("..", "/work/../api/session", "/work/x/api/session"),
        probe("../ before root", "/x/../work", "/work/x/work"),
        probe("%2e%2e", "/work/%2e%2e/api", "/work/%2e%2ex/api"),
        probe("%2E%2e", "/work/%2E%2e/api", "/work/%2E%2ex/api"),
        probe(".%2e", "/work/.%2e/api", "/work/.%2ex/api"),
        probe("%2e%2e in enroll", "/enroll/%2e%2e", "/enroll/%2e%2ex"),
        probe(
            "%2e%2e in passkey",
            "/passkey/login/%2e%2e/setup/start",
            "/passkey/setup/start",
        ),
        probe(".", "/work/./x", "/work/.x"),
        probe("absolute form", "http://evil.example/work", "/work"),
        probe(
            "absolute form to upstream",
            "http://127.0.0.1:1/work",
            "/work",
        ),
        probe("path 4097 bytes", &over, &at),
        probe("query 4097 bytes", &over_query, &at_query),
    ]
}

#[tokio::test]
async fn hostile_paths_get_400_with_fixed_text_and_no_upstream_request() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let mut failed = Vec::new();
    for p in hostile() {
        let before = fake.seen().len();
        let res = get(bff.addr, &p.hostile, "").await?;
        if res.status != 400 || res.body != BAD_REQUEST || fake.seen().len() != before {
            failed.push(p.row);
            continue;
        }
        let res = get(bff.addr, &p.control, "").await?;
        assert_eq!(res.status, 200, "control {}", p.row);
        assert_eq!(res.body, "ok", "control {}", p.row);
        let seen = fake.seen();
        assert_eq!(seen.len(), before + 1, "control {}", p.row);
        assert_eq!(
            seen.last().map(|s| s.target.as_str()),
            Some(p.control.as_str()),
            "control {}",
            p.row
        );
    }
    assert!(failed.is_empty(), "{failed:?}");
    Ok(())
}

#[test]
fn length_rows_sit_one_byte_either_side_of_the_cap() {
    let rows = hostile();
    for name in ["path 4097 bytes", "query 4097 bytes"] {
        let p = rows.iter().find(|p| p.row == name);
        assert_eq!(
            p.map(|p| p.hostile.len()),
            Some(MAX_PROXY_PATH + 1),
            "{name}"
        );
        assert_eq!(p.map(|p| p.control.len()), Some(MAX_PROXY_PATH), "{name}");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Ours,
    Hyper,
    Other(u16),
}

async fn outcome(
    addr: SocketAddr,
    raw: &[u8],
) -> Result<Outcome, Box<dyn std::error::Error + Send + Sync>> {
    match send(addr, raw).await {
        Ok(res) if res.status == 400 && res.body == BAD_REQUEST => Ok(Outcome::Ours),
        Ok(res) if res.status == 0 || (res.status == 400 && res.body.is_empty()) => {
            Ok(Outcome::Hyper)
        }
        Ok(res) => Ok(Outcome::Other(res.status)),
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionReset) =>
        {
            Ok(Outcome::Hyper)
        }
        Err(e) => Err(e),
    }
}

type RawRow = (
    &'static str,
    &'static str,
    &'static [u8],
    Outcome,
    &'static [u8],
);

fn raw_request(method: &str, target: &[u8]) -> Vec<u8> {
    let mut out = format!("{method} ").into_bytes();
    out.extend_from_slice(target);
    out.extend_from_slice(b" HTTP/1.1\r\nHost: fleet.example\r\nConnection: close\r\n\r\n");
    out
}

#[tokio::test]
async fn raw_bytes_in_the_target_never_reach_upstream() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let rows: [RawRow; 11] = [
        ("raw CR", "GET", b"/work\r/x", Outcome::Hyper, b"/work/x"),
        ("raw LF", "GET", b"/work\n/x", Outcome::Hyper, b"/work/x"),
        (
            "raw CRLF",
            "GET",
            b"/work\r\n/x",
            Outcome::Hyper,
            b"/work/x",
        ),
        ("raw NUL", "GET", b"/work/a\0b", Outcome::Hyper, b"/work/ab"),
        (
            "raw NEL",
            "GET",
            b"/work/a\xc2\x85b",
            Outcome::Ours,
            b"/work/ab",
        ),
        (
            "raw U+2028",
            "GET",
            b"/work/\xe2\x80\xa8",
            Outcome::Ours,
            b"/work/x",
        ),
        (
            "raw U+2029",
            "GET",
            b"/work/\xe2\x80\xa9",
            Outcome::Ours,
            b"/work/x",
        ),
        (
            "raw non-ASCII",
            "GET",
            b"/work/\xc3\xa9",
            Outcome::Ours,
            b"/work/e",
        ),
        (
            "raw backslash",
            "GET",
            b"/work/a\\b",
            Outcome::Ours,
            b"/work/ab",
        ),
        (
            "raw backslash dots",
            "GET",
            b"/work\\..\\api",
            Outcome::Ours,
            b"/work/api",
        ),
        ("asterisk form", "OPTIONS", b"*", Outcome::Ours, b"/work"),
    ];
    let mut failed = Vec::new();
    for (row, method, target, expected, control) in rows {
        let before = fake.seen().len();
        let got = outcome(bff.addr, &raw_request(method, target)).await?;
        if got != expected || fake.seen().len() != before {
            failed.push((row, got));
            continue;
        }
        let res = send(bff.addr, &raw_request(method, control)).await?;
        assert_eq!(res.status, 200, "control {row}");
        assert_eq!(fake.seen().len(), before + 1, "control {row}");
    }
    assert!(failed.is_empty(), "{failed:?}");
    Ok(())
}

#[tokio::test]
async fn case_variants_of_allowlisted_prefixes_fall_to_the_shell_unproxied() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for (variant, control) in [
        ("/WORK", "/work"),
        ("/Work/acme", "/work/acme"),
        ("/Pitfalls", "/pitfalls"),
        ("/BOX-TOKENS", "/box-tokens"),
        ("/passkey/LOGIN/start", "/passkey/login/start"),
        ("/Passkey/login/start", "/passkey/login/start"),
        ("/passkey/login/START", "/passkey/login/start"),
        ("/static/PASSKEY.js", "/static/passkey.js"),
        ("/Static/passkey.js", "/static/passkey.js"),
        ("/static/STYLE.css", "/static/style.css"),
        ("/Logout", "/logout"),
        ("/ENROLL/ABCD", "/enroll/ABCD"),
        ("/SUBMIT", "/submit"),
        ("/Layers/platform", "/layers/platform"),
        ("/layers/PLATFORM", "/layers/platform"),
        ("/Edits/decide", "/edits/decide"),
        ("/edits/DECIDE", "/edits/decide"),
        ("/UseRs/7/capabilities", "/users/7/capabilities"),
        ("/USERS/7/capabilities", "/users/7/capabilities"),
        ("/users/7/Capabilities", "/users/7/capabilities"),
        ("/users/7/CAPABILITIES", "/users/7/capabilities"),
    ] {
        let before = fake.seen().len();
        let res = get(bff.addr, variant, "").await?;
        assert_ne!(res.status, 400, "{variant}");
        assert_ne!(res.body, "ok", "{variant}");
        assert_eq!(fake.seen().len(), before, "{variant}");
        let res = get(bff.addr, control, "").await?;
        assert_eq!(res.body, "ok", "control {control}");
        assert_eq!(fake.seen().len(), before + 1, "control {control}");
    }
    Ok(())
}

#[tokio::test]
async fn near_misses_of_the_allowlist_are_not_proxied() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for target in [
        "/workx",
        "/work-other",
        "/catalog",
        "/catalog?after=abc",
        "/capabilities",
        "/submitx",
        "/layersx",
        "/users",
        "/users/",
        "/users/7",
        "/users/7/",
        "/userss/7/capabilities",
        "/users/7/tokens",
        "/users/7/capabilitiesx",
        "/users/7/capabilities/",
        "/users/7/capabilities/x",
        "/users/x/capabilities",
        "/users/0/capabilities",
        "/users/07/capabilities",
        "/users/-1/capabilities",
        "/users/+1/capabilities",
        "/users/9223372036854775808/capabilities",
        "/users/%37/capabilities",
        "/users/7%2Fcapabilities",
        "/users/7%2fcapabilities",
        "/users/7/%63apabilities",
        "/users/7%5Ccapabilities",
        "/users/7/./capabilities",
        "/users/../users/7/capabilities",
        "/users//7/capabilities",
        "/users/%D9%A7/capabilities",
        "/users/7/capabilities%00",
        "/users/7/capabilities%20",
        "/passkey/login/startx",
        "/passkey/login",
        "/passkey/login/start/x",
        "/passkey/add/start",
        "/passkey/login/begin",
        "/static/passkey.jsx",
        "/static/other.js",
        "/static/style.cssx",
        "/static/tasklog.js",
        "/static/tasklog.js?v=1",
        "/jobs/7/shell/3/log",
        "/tokens/create",
        "/tokens/revoke",
        "/logoutx",
        "/logout/x",
        "/enroll",
        "/enroll/",
        "/enroll/ABCD/x",
        "/jobs",
        "/boxes",
        "/account",
    ] {
        let res = get(bff.addr, target, "").await?;
        assert_ne!(res.body, "ok", "{target}");
    }
    assert!(fake.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn every_allowlisted_path_is_forwarded_verbatim() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let targets = [
        "/work",
        "/work/acme/items/a-1?tab=log&x=%2F",
        "/pitfalls",
        "/profiles",
        "/profiles/p-1",
        "/environments",
        "/environments/prod/secrets/put",
        "/repos",
        "/remotes",
        "/credentials",
        "/submit",
        "/submit?repo=a",
        "/layers/platform",
        "/layers/platform?saved=1",
        "/box-tokens",
        "/users/7/capabilities",
        "/users/9223372036854775807/capabilities",
        "/users/7/capabilities?tab=x",
        "/work/",
        "/passkey/login/start",
        "/passkey/login/finish",
        "/passkey/setup/start",
        "/passkey/setup/finish",
        "/passkey/enroll/start",
        "/passkey/enroll/finish",
        "/static/passkey.js",
        "/static/style.css",
        "/logout",
        "/enroll/ABCD-1234",
        "/edits/decide",
    ];
    for target in targets {
        let res = get(bff.addr, target, "").await?;
        assert_eq!(res.status, 200, "{target}");
        assert_eq!(res.body, "ok", "{target}");
    }
    let seen: Vec<String> = fake.seen().into_iter().map(|s| s.target).collect();
    assert_eq!(seen, targets);
    Ok(())
}

#[tokio::test]
async fn client_forwarding_and_hop_by_hop_headers_are_replaced_or_dropped() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let extra = "X-Forwarded-For: 6.6.6.6\r\n\
                 X-Forwarded-For: 7.7.7.7\r\n\
                 X-Forwarded-Host: evil.example\r\n\
                 X-Forwarded-Proto: http\r\n\
                 Forwarded: for=6.6.6.6;host=evil.example\r\n\
                 X-Real-IP: 6.6.6.6\r\n\
                 Accept-Encoding: gzip, br\r\n\
                 Keep-Alive: timeout=5\r\n\
                 TE: trailers\r\n\
                 Trailer: x-t\r\n\
                 Upgrade: websocket\r\n\
                 Proxy-Authorization: Basic eA==\r\n\
                 X-Secret: s\r\n\
                 X-Other-Secret: s\r\n\
                 X-Kept: k\r\n\
                 Cookie: __Host-fleet_session=abc\r\n";
    let req = format!(
        "GET /work HTTP/1.1\r\nHost: evil.example\r\n{extra}Connection: close, x-secret, X-Other-Secret\r\n\r\n"
    );
    let res = send(bff.addr, req.as_bytes()).await?;
    assert_eq!(res.status, 200);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    let s = &seen[0];
    assert_eq!(s.all("x-forwarded-for"), ["127.0.0.1"]);
    assert_eq!(s.all("x-forwarded-host"), ["fleet.example"]);
    assert_eq!(s.all("x-forwarded-proto"), ["https"]);
    assert_eq!(s.all("accept-encoding"), ["identity"]);
    assert_eq!(s.all("host"), [fake.url().trim_start_matches("http://")]);
    assert_eq!(s.all("x-kept"), ["k"]);
    assert_eq!(s.all("cookie"), ["__Host-fleet_session=abc"]);
    for gone in [
        "forwarded",
        "x-real-ip",
        "keep-alive",
        "te",
        "trailer",
        "upgrade",
        "proxy-authorization",
        "x-secret",
        "x-other-secret",
    ] {
        assert!(s.all(gone).is_empty(), "{gone}");
    }
    Ok(())
}

#[tokio::test]
async fn response_headers_named_in_connection_are_dropped() -> TestResult {
    let fake = FakeWeb::start().await?;
    fake.answer(Answer::new(
        200,
        &[
            ("connection", "x-internal"),
            ("x-internal", "1"),
            ("x-kept", "k"),
            ("proxy-authenticate", "Basic"),
        ],
        "ok",
    ));
    let bff = bff(&fake.url()).await?;
    let res = get(bff.addr, "/work", "").await?;
    assert_eq!(res.status, 200);
    assert_eq!(res.header("x-internal"), Vec::<String>::new());
    assert_eq!(res.header("proxy-authenticate"), Vec::<String>::new());
    assert_eq!(res.header("x-kept"), ["k"]);
    Ok(())
}

#[tokio::test]
async fn redirect_and_both_set_cookies_pass_through_unfollowed() -> TestResult {
    let fake = FakeWeb::start().await?;
    fake.answer(Answer::new(
        303,
        &[
            ("location", "/work?x=1"),
            (
                "set-cookie",
                "__Host-fleet_session=abc; Path=/; Secure; HttpOnly; SameSite=Strict",
            ),
            ("set-cookie", "b=2; Path=/"),
        ],
        "",
    ));
    let bff = bff(&fake.url()).await?;
    let res = send(
        bff.addr,
        b"POST /passkey/login/finish HTTP/1.1\r\nHost: fleet.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await?;
    assert_eq!(res.status, 303);
    assert_eq!(res.header("location"), ["/work?x=1"]);
    assert_eq!(
        res.header("set-cookie"),
        [
            "__Host-fleet_session=abc; Path=/; Secure; HttpOnly; SameSite=Strict",
            "b=2; Path=/"
        ]
    );
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].body, b"{}");
    Ok(())
}

#[tokio::test]
async fn logout_form_body_reaches_upstream_unchanged() -> TestResult {
    let fake = FakeWeb::start().await?;
    fake.answer(Answer::new(303, &[("location", "/login")], ""));
    let bff = bff(&fake.url()).await?;
    let body = "csrf=t0k%2Ben";
    let req = format!(
        "POST /logout HTTP/1.1\r\nHost: fleet.example\r\nOrigin: https://fleet.example\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let res = send(bff.addr, req.as_bytes()).await?;
    assert_eq!(res.status, 303);
    assert_eq!(res.header("location"), ["/login"]);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].target, "/logout");
    assert_eq!(seen[0].body, body.as_bytes());
    assert_eq!(
        seen[0].all("content-type"),
        ["application/x-www-form-urlencoded"]
    );
    assert_eq!(seen[0].all("origin"), ["https://fleet.example"]);
    Ok(())
}

const LAYER_AND_DECIDE_NEAR_MISSES: [&str; 40] = [
    "/layers",
    "/layers/",
    "/layers?x=1",
    "/layers/platformx",
    "/layers/platform/",
    "/layers/platform/x",
    "/layers/other",
    "/layers//platform",
    "/layers/./platform",
    "/layers/x/../platform",
    "/layers%2Fplatform",
    "/layers%2fplatform",
    "/layers/%70latform",
    "/layers%5Cplatform",
    "/layers/platform%00",
    "/layers/platform%20",
    "/layers/pl%C3%A4tform",
    "/LAYERS/platform",
    "/layersx/platform",
    "/edits",
    "/edits/",
    "/edits?x=1",
    "/edits/decidex",
    "/edits/decide/",
    "/edits/decide/x",
    "/edits/7",
    "/edits/7/decide",
    "/edits//decide",
    "/edits/./decide",
    "/edits/x/../decide",
    "/edits%2Fdecide",
    "/edits%2fdecide",
    "/edits/%64ecide",
    "/edits%5Cdecide",
    "/edits/decide%00",
    "/edits/decide%20",
    "/edits/d%C3%A9cide",
    "/EDITS/decide",
    "/editsx/decide",
    "/work/acme/edits/decide/x/../..",
];

#[tokio::test]
async fn layer_and_decide_near_misses_are_not_proxied_on_get_or_post() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for target in LAYER_AND_DECIDE_NEAR_MISSES.into_iter().chain([
        "/tokens/create",
        "/tokens/revoke",
        "/jobs/7/shell/3/log",
    ]) {
        let res = get(bff.addr, target, "").await?;
        assert_ne!(res.body, "ok", "GET {target}");
        let body = "csrf=t0k";
        let req = format!(
            "POST {target} HTTP/1.1\r\nHost: fleet.example\r\nOrigin: https://fleet.example\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let res = send(bff.addr, req.as_bytes()).await?;
        assert!(res.status == 400 || res.status == 405, "POST {target}");
        assert_ne!(res.body, "ok", "POST {target}");
    }
    assert!(fake.seen().is_empty());
    for control in ["/layers/platform", "/edits/decide"] {
        let res = get(bff.addr, control, "").await?;
        assert_eq!(res.body, "ok", "control {control}");
    }
    assert_eq!(fake.seen().len(), 2);
    Ok(())
}

#[tokio::test]
async fn edit_decision_form_reaches_upstream_unchanged() -> TestResult {
    let fake = FakeWeb::start().await?;
    fake.answer(Answer::new(
        303,
        &[("location", "/work/acme/edits/7?notice=accepted")],
        "",
    ));
    let bff = bff(&fake.url()).await?;
    let body = "csrf=t0k%2Ben&project=acme&id=7&decision=accept";
    let req = format!(
        "POST /edits/decide HTTP/1.1\r\nHost: fleet.example\r\nOrigin: https://fleet.example\r\nCookie: fleet_session=s\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let res = send(bff.addr, req.as_bytes()).await?;
    assert_eq!(res.status, 303);
    assert_eq!(
        res.header("location"),
        ["/work/acme/edits/7?notice=accepted"]
    );
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].target, "/edits/decide");
    assert_eq!(seen[0].body, body.as_bytes());
    assert_eq!(seen[0].all("origin"), ["https://fleet.example"]);
    assert_eq!(seen[0].all("cookie"), ["fleet_session=s"]);
    Ok(())
}

#[tokio::test]
async fn body_over_the_cap_is_refused_before_upstream() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let req = format!(
        "POST /work HTTP/1.1\r\nHost: fleet.example\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_PROXY_BODY + 1
    );
    let res = send(bff.addr, req.as_bytes()).await?;
    assert_eq!(res.status, 413);
    assert!(fake.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn body_at_the_cap_is_forwarded() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let body = "a".repeat(MAX_PROXY_BODY);
    let req = format!(
        "POST /work HTTP/1.1\r\nHost: fleet.example\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let res = send(bff.addr, req.as_bytes()).await?;
    assert_eq!(res.status, 200);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body.len(), MAX_PROXY_BODY);
    Ok(())
}

#[tokio::test]
async fn chunked_body_without_length_is_411_before_upstream() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let res = send(
        bff.addr,
        b"POST /logout HTTP/1.1\r\nHost: fleet.example\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n0\r\n\r\n",
    )
    .await?;
    assert_eq!(res.status, 411);
    assert!(fake.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn html_gets_no_store_and_frame_ancestors_when_upstream_sent_no_csp() -> TestResult {
    let fake = FakeWeb::start().await?;
    fake.answer(Answer::new(
        200,
        &[
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "max-age=60"),
        ],
        "<p>x</p>",
    ));
    let bff = bff(&fake.url()).await?;
    let res = get(bff.addr, "/work", "").await?;
    assert_eq!(res.header("cache-control"), ["no-store"]);
    assert_eq!(
        res.header("content-security-policy"),
        ["frame-ancestors 'none'"]
    );
    Ok(())
}

#[tokio::test]
async fn html_keeps_an_upstream_csp_and_non_html_keeps_its_cache_header() -> TestResult {
    let fake = FakeWeb::start().await?;
    fake.answer(Answer::new(
        200,
        &[
            ("content-type", "text/html"),
            ("content-security-policy", "default-src 'self'"),
        ],
        "",
    ));
    let bff = bff(&fake.url()).await?;
    let res = get(bff.addr, "/work", "").await?;
    assert_eq!(
        res.header("content-security-policy"),
        ["default-src 'self'"]
    );
    assert_eq!(res.header("cache-control"), ["no-store"]);
    fake.answer(Answer::new(
        200,
        &[
            ("content-type", "text/javascript"),
            ("cache-control", "max-age=60"),
        ],
        "",
    ));
    let res = get(bff.addr, "/static/passkey.js", "").await?;
    assert_eq!(res.header("cache-control"), ["max-age=60"]);
    assert_eq!(res.header("content-security-policy"), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn body_streams_before_upstream_finishes() -> TestResult {
    let fake = FakeWeb::start().await?;
    fake.answer(Answer::held("first;", "second"));
    let bff = bff(&fake.url()).await?;
    let mut socket = TcpStream::connect(bff.addr).await?;
    socket
        .write_all(b"GET /work HTTP/1.1\r\nHost: fleet.example\r\nConnection: close\r\n\r\n")
        .await?;
    let mut got = Vec::new();
    let mut buf = [0_u8; 4096];
    tokio::time::timeout(OUTER, async {
        while !String::from_utf8_lossy(&got).contains("first;") {
            let n = socket.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        Ok::<_, std::io::Error>(())
    })
    .await??;
    assert!(String::from_utf8_lossy(&got).contains("first;"));
    assert!(!String::from_utf8_lossy(&got).contains("second"));
    fake.release();
    tokio::time::timeout(OUTER, (&mut socket).take(MAX_READ).read_to_end(&mut got)).await??;
    assert!(String::from_utf8_lossy(&got).contains("second"));
    Ok(())
}

#[tokio::test]
async fn unreachable_web_router_answers_503_fixed_text() -> TestResult {
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = closed.local_addr()?;
    drop(closed);
    let bff = bff(&format!("http://{addr}")).await?;
    let res = get(bff.addr, "/work", "").await?;
    assert_eq!(res.status, 503);
    assert_eq!(res.body, UPSTREAM_DOWN);
    assert_eq!(UPSTREAM_DOWN, "Fleet server is unreachable. Try again.");
    Ok(())
}

#[tokio::test]
async fn web_router_that_never_sends_a_head_answers_503_after_the_head_timeout() -> TestResult {
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = silent.local_addr()?;
    let acceptor = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((socket, _)) = silent.accept().await {
            open.push(socket);
        }
        open.len()
    });
    let head = Duration::from_millis(200);
    let proxy = WebProxy::new(
        &Url::parse(ORIGIN)?,
        &Url::parse(&format!("http://{addr}"))?,
    )?
    .with_head_timeout(head);
    let bff = serve(proxy).await?;
    let started = tokio::time::Instant::now();
    let res = get(bff.addr, "/work", "").await?;
    acceptor.abort();
    assert!(started.elapsed() >= head);
    assert_eq!(res.status, 503);
    assert_eq!(res.body, UPSTREAM_DOWN);
    assert_eq!(res.header("cache-control"), ["no-store"]);
    assert_eq!(RESPONSE_HEAD_TIMEOUT, Duration::from_secs(30));
    Ok(())
}

struct H2Reply {
    status: u16,
    body: Vec<u8>,
}

async fn h2<B>(
    addr: SocketAddr,
    req: hyper::Request<B>,
) -> Result<H2Reply, Box<dyn std::error::Error + Send + Sync>>
where
    B: hyper::body::Body + Send + Unpin + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    use http_body_util::BodyExt;

    let tcp = TcpStream::connect(addr).await?;
    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(tcp),
    )
    .await?;
    let driver = tokio::spawn(conn);
    let res = tokio::time::timeout(OUTER, sender.send_request(req)).await??;
    let status = res.status().as_u16();
    let body = tokio::time::timeout(OUTER, res.into_body().collect())
        .await??
        .to_bytes()
        .to_vec();
    driver.abort();
    Ok(H2Reply { status, body })
}

fn h2_get(
    uri: &str,
) -> Result<hyper::Request<http_body_util::Empty<axum::body::Bytes>>, hyper::http::Error> {
    hyper::Request::get(uri).body(http_body_util::Empty::new())
}

#[tokio::test]
async fn h2c_get_of_a_shell_page_matches_the_http1_reply() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for path in ["/jobs", "/login"] {
        let res = h2(bff.addr, h2_get(&format!("http://fleet.example{path}"))?).await?;
        let control = get(bff.addr, path, "").await?;
        assert_ne!(control.status, 400, "{path}");
        assert_eq!(res.status, control.status, "{path}");
        assert_eq!(String::from_utf8_lossy(&res.body), control.body, "{path}");
    }
    assert!(fake.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn h2c_get_of_a_proxied_path_reaches_upstream() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let res = h2(bff.addr, h2_get("http://fleet.example/work/acme?tab=log")?).await?;
    assert_eq!(res.status, 200);
    assert_eq!(&res.body[..], b"ok");
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].target, "/work/acme?tab=log");
    Ok(())
}

#[tokio::test]
async fn h2c_with_a_foreign_authority_is_400_and_not_proxied() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for target in ["/work", "/jobs"] {
        let res = h2(bff.addr, h2_get(&format!("http://evil.example{target}"))?).await?;
        assert_eq!(res.status, 400, "{target}");
        assert_eq!(&res.body[..], BAD_REQUEST.as_bytes(), "{target}");
    }
    assert!(fake.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn h2c_hostile_authorities_are_400_and_not_proxied() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let long = format!("{}.fleet.example", "a".repeat(300));
    let rows: [(&str, &str); 12] = [
        ("trailing dot", "fleet.example."),
        ("port mismatch", "fleet.example:8443"),
        ("port 80 under https", "fleet.example:80"),
        ("userinfo", "user@fleet.example"),
        ("userinfo with password", "user:pw@fleet.example"),
        ("ipv6 loopback", "[::1]"),
        ("ipv6 with port", "[::1]:443"),
        ("ipv4", "127.0.0.1"),
        ("suffix", "fleet.example.evil"),
        ("prefix", "evilfleet.example"),
        ("subdomain", "a.fleet.example"),
        ("over-long", long.as_str()),
    ];
    let mut failed = Vec::new();
    for (row, authority) in rows {
        let res = h2(bff.addr, h2_get(&format!("http://{authority}/work"))?).await?;
        if res.status != 400 || res.body != BAD_REQUEST.as_bytes() {
            failed.push(row);
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
    assert!(fake.seen().is_empty());
    for (row, authority) in [
        ("exact", "fleet.example"),
        ("upper case", "FLEET.EXAMPLE"),
        ("mixed case", "Fleet.Example"),
        ("default port", "fleet.example:443"),
    ] {
        let res = h2(bff.addr, h2_get(&format!("http://{authority}/work"))?).await?;
        assert_eq!(res.status, 200, "control {row}");
        assert_eq!(&res.body[..], b"ok", "control {row}");
    }
    assert_eq!(fake.seen().len(), 4);
    Ok(())
}

#[tokio::test]
async fn h2c_https_scheme_with_the_origin_authority_reaches_upstream() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let res = h2(bff.addr, h2_get("https://fleet.example/work")?).await?;
    assert_eq!(res.status, 200);
    assert_eq!(fake.seen().len(), 1);
    Ok(())
}

#[test]
fn an_empty_authority_cannot_be_built() {
    assert!("".parse::<axum::http::uri::Authority>().is_err());
    assert!("http:///work".parse::<axum::http::Uri>().is_err());
}

#[tokio::test]
async fn h2c_unlengthed_body_over_the_cap_is_413_before_upstream() -> TestResult {
    use axum::body::Bytes;
    use http_body_util::StreamBody;
    use hyper::body::Frame;

    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let chunks = vec![
        Ok::<_, std::convert::Infallible>(Frame::data(Bytes::from(vec![b'a'; MAX_PROXY_BODY]))),
        Ok(Frame::data(Bytes::from_static(b"b"))),
    ];
    let req = hyper::Request::post("http://fleet.example/work")
        .body(StreamBody::new(futures::stream::iter(chunks)))?;
    let res = h2(bff.addr, req).await?;
    assert_eq!(res.status, 413);
    assert!(fake.seen().is_empty());
    let at_cap = vec![Ok::<_, std::convert::Infallible>(Frame::data(Bytes::from(
        vec![b'a'; MAX_PROXY_BODY],
    )))];
    let req = hyper::Request::post("http://fleet.example/work")
        .body(StreamBody::new(futures::stream::iter(at_cap)))?;
    let res = h2(bff.addr, req).await?;
    assert_eq!(res.status, 200);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body.len(), MAX_PROXY_BODY);
    Ok(())
}

#[tokio::test]
async fn http1_absolute_form_with_the_origin_authority_is_400() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for target in ["http://fleet.example/work", "https://fleet.example/jobs"] {
        let res = get(bff.addr, target, "").await?;
        assert_eq!(res.status, 400, "{target}");
        assert_eq!(res.body, BAD_REQUEST, "{target}");
    }
    assert!(fake.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn non_get_on_a_shell_path_is_405_and_not_proxied() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let res = send(
        bff.addr,
        b"POST /jobs HTTP/1.1\r\nHost: fleet.example\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(res.status, 405);
    assert!(fake.seen().is_empty());
    Ok(())
}

fn next_of(location: &str) -> Option<String> {
    let encoded = location.strip_prefix("/login?next=")?;
    percent_encoding::percent_decode_str(encoded)
        .decode_utf8()
        .ok()
        .map(std::borrow::Cow::into_owned)
}

#[tokio::test]
async fn proxied_login_redirect_carries_the_original_target_as_next() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for target in [
        "/work",
        "/work/acme/items/a-1?tab=log&x=%2F",
        "/submit",
        "/layers/platform",
        "/users/7/capabilities",
        "/enroll/ABCD-1234",
    ] {
        fake.answer(Answer::new(303, &[("location", "/login")], ""));
        let res = get(bff.addr, target, "").await?;
        assert_eq!(res.status, 303, "{target}");
        let location = res.header("location");
        assert_eq!(location.len(), 1, "{target}");
        assert_eq!(next_of(&location[0]).as_deref(), Some(target), "{target}");
    }
    fake.answer(Answer::new(303, &[("location", "/login")], ""));
    let res = get(bff.addr, "/work/a-b_c.d!~*'()?q=1", "").await?;
    assert_eq!(
        res.header("location"),
        ["/login?next=%2Fwork%2Fa-b_c.d!~*'()%3Fq%3D1"]
    );
    Ok(())
}

#[tokio::test]
async fn hostile_targets_in_next_stay_encoded_same_origin_paths() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for target in [
        "/work?next=//evil.example",
        "/work?u=https://evil.example/x",
        "/work?u=javascript:alert(1)",
        "/work?c=%0d%0aSet-Cookie:%20a=b",
        "/work?c=%E2%80%A8%C2%85",
        "/work?b=%5C%5Cevil.example",
        "/work?d=%252F%252Fevil.example",
        "/work?h=x#frag",
        "/work?at=user@evil.example",
        "/work?amp=a&next=/login",
    ] {
        fake.answer(Answer::new(303, &[("location", "/login")], ""));
        let res = get(bff.addr, target, "").await?;
        assert_eq!(res.status, 303, "{target}");
        let location = res.header("location");
        assert_eq!(location.len(), 1, "{target}");
        let loc = &location[0];
        assert!(loc.starts_with("/login?next=%2Fwork%3F"), "{target}: {loc}");
        assert!(
            loc["/login?next=".len()..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.!~*'()%".contains(&b)),
            "{target}: {loc}"
        );
        let sent = target.split('#').next().unwrap_or(target);
        assert_eq!(next_of(loc).as_deref(), Some(sent), "{target}");
        assert!(res.header("set-cookie").is_empty(), "{target}");
    }
    for target in [
        "//evil.example/work",
        "/\\evil.example/work",
        "/work/%2F%2Fevil",
    ] {
        let before = fake.seen().len();
        fake.answer(Answer::new(303, &[("location", "/login")], ""));
        let res = get(bff.addr, target, "").await?;
        assert_ne!(res.status, 303, "{target}");
        assert_eq!(fake.seen().len(), before, "{target}");
    }
    Ok(())
}

#[tokio::test]
async fn login_redirect_rewrite_is_limited_to_a_bare_303_on_a_page_read() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    for (status, location) in [
        (303, "/login?next=%2Fjobs"),
        (303, "/login/x"),
        (303, "/loginx"),
        (303, "https://evil.example/login"),
        (302, "/login"),
        (307, "/login"),
    ] {
        fake.answer(Answer::new(status, &[("location", location)], ""));
        let res = get(bff.addr, "/work", "").await?;
        assert_eq!(res.status, status, "{location}");
        assert_eq!(res.header("location"), [location], "{status} {location}");
    }
    fake.answer(Answer::new(303, &[("location", "/login")], ""));
    let res = send(
        bff.addr,
        b"POST /work HTTP/1.1\r\nHost: fleet.example\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(res.header("location"), ["/login"]);
    for target in ["/static/passkey.js", "/passkey/login/start", "/logout"] {
        fake.answer(Answer::new(303, &[("location", "/login")], ""));
        let res = get(bff.addr, target, "").await?;
        assert_eq!(res.header("location"), ["/login"], "{target}");
    }
    fake.answer(Answer::new(303, &[("location", "/login")], ""));
    let res = send(
        bff.addr,
        b"HEAD /work HTTP/1.1\r\nHost: fleet.example\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(
        next_of(&res.header("location")[0]).as_deref(),
        Some("/work")
    );
    Ok(())
}

#[tokio::test]
async fn next_over_its_cap_falls_back_to_a_bare_login() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff(&fake.url()).await?;
    let at_cap = format!("/work/{}", "a".repeat(MAX_NEXT_LENGTH - "/work/".len()));
    let over = format!("{at_cap}a");
    assert!(over.len() < MAX_PROXY_PATH);
    fake.answer(Answer::new(303, &[("location", "/login")], ""));
    let res = get(bff.addr, &at_cap, "").await?;
    assert_eq!(next_of(&res.header("location")[0]), Some(at_cap));
    fake.answer(Answer::new(303, &[("location", "/login")], ""));
    let res = get(bff.addr, &over, "").await?;
    assert_eq!(res.header("location"), ["/login"]);
    Ok(())
}
