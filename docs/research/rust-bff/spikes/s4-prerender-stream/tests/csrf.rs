//! The CSRF guard on mutating `/api/*` requests against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderValue, Method, Request, StatusCode, header},
};
use fake::{Fake, Reply};
use s4_prerender_stream::fleet::v1::{GetSessionReply, RevokeApiTokenReply, RevokeApiTokenRequest};
use s4_prerender_stream::{
    CSRF_TOKEN_HEADER, JSON_CONTENT_TYPE, LogLimits, MAX_CREDENTIAL_LEN, MESSAGE_FORBIDDEN,
    MESSAGE_REVOKE_TOKEN, Upstream, WebProxy,
};
use serde_json::{Value, json};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Error = Box<dyn std::error::Error + Send + Sync>;

const OUTER: Duration = Duration::from_secs(30);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const ORIGIN: &str = "https://fleet.example";
const PATH: &str = "/api/tokens/7/revoke";
const TOKEN: &str = "csrf-tok";

#[derive(Clone)]
struct Case {
    name: &'static str,
    origin: Vec<Vec<u8>>,
    content_type: Vec<Vec<u8>>,
    token: Vec<Vec<u8>>,
}

impl Case {
    fn good(name: &'static str) -> Self {
        Self {
            name,
            origin: vec![ORIGIN.into()],
            content_type: vec![JSON_CONTENT_TYPE.into()],
            token: vec![TOKEN.into()],
        }
    }

    fn origin(name: &'static str, values: &[&[u8]]) -> Self {
        Self {
            origin: values.iter().map(|v| v.to_vec()).collect(),
            ..Self::good(name)
        }
    }

    fn content_type(name: &'static str, values: &[&[u8]]) -> Self {
        Self {
            content_type: values.iter().map(|v| v.to_vec()).collect(),
            ..Self::good(name)
        }
    }

    fn token(name: &'static str, values: Vec<Vec<u8>>) -> Self {
        Self {
            token: values,
            ..Self::good(name)
        }
    }
}

struct Answer {
    status: StatusCode,
    cache: Option<String>,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

fn idle_proxy() -> Result<WebProxy, Error> {
    let origin = url::Url::parse(ORIGIN)?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(WebProxy::new(&origin, &web)?)
}

async fn signed_in() -> Result<Fake, Error> {
    let fake = Fake::start().await?;
    fake.script(
        "GetSession",
        Reply::ok(&GetSessionReply {
            user_id: 7,
            username: "simon".to_owned(),
            is_admin: false,
            csrf: TOKEN.to_owned(),
        }),
    )?;
    fake.script("RevokeApiToken", Reply::ok(&RevokeApiTokenReply {}))?;
    Ok(fake)
}

async fn send(fake: &Fake, method: Method, path: &str, case: &Case) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        Duration::from_secs(5),
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let stream = LogLimits::default();
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, COOKIE);
    for v in &case.origin {
        req = req.header(header::ORIGIN, HeaderValue::from_bytes(v)?);
    }
    for v in &case.content_type {
        req = req.header(header::CONTENT_TYPE, HeaderValue::from_bytes(v)?);
    }
    for v in &case.token {
        req = req.header(CSRF_TOKEN_HEADER, HeaderValue::from_bytes(v)?);
    }
    let mut req = req.body(Body::from("{}"))?;
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            40000,
        ))));
    let app = s4_prerender_stream::app(stream, upstream, idle_proxy()?);
    let res = tokio::time::timeout(OUTER, app.oneshot(req)).await??;
    let status = res.status();
    let cache = res
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = tokio::time::timeout(OUTER, axum::body::to_bytes(res.into_body(), usize::MAX))
        .await??
        .to_vec();
    Ok(Answer {
        status,
        cache,
        body,
    })
}

fn forbidden() -> Value {
    json!({"error": "forbidden", "message": MESSAGE_FORBIDDEN})
}

async fn assert_refused(cases: Vec<Case>) -> TestResult {
    for case in cases {
        let fake = signed_in().await?;
        let got = send(&fake, Method::POST, PATH, &case).await?;
        assert_eq!(got.status, StatusCode::FORBIDDEN, "{}", case.name);
        assert_eq!(got.json()?, forbidden(), "{}", case.name);
        assert_eq!(got.cache.as_deref(), Some("no-store"), "{}", case.name);
        assert_eq!(fake.calls().len(), 0, "{}", case.name);
    }
    Ok(())
}

#[tokio::test]
async fn good_request_reaches_the_rpc_and_forwards_the_token() -> TestResult {
    let fake = signed_in().await?;
    let got = send(&fake, Method::POST, PATH, &Case::good("good")).await?;
    assert_eq!(got.status, StatusCode::OK);
    let calls = fake.calls();
    let mutation = calls
        .iter()
        .find(|c| c.method == "RevokeApiToken")
        .ok_or("no RevokeApiToken call")?;
    assert_eq!(mutation.csrf, [TOKEN]);
    assert_eq!(mutation.session, ["sid-abc123"]);
    assert_eq!(mutation.decode::<RevokeApiTokenRequest>()?.id, 7);
    let lookup = calls
        .iter()
        .find(|c| c.method == "GetSession")
        .ok_or("no GetSession call")?;
    assert_eq!(lookup.csrf, Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn other_unsafe_methods_pass_the_guard_and_reach_no_handler() -> TestResult {
    for method in [Method::PUT, Method::PATCH, Method::DELETE] {
        let fake = signed_in().await?;
        let got = send(&fake, method.clone(), PATH, &Case::good("good")).await?;
        assert_eq!(got.status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        let methods: Vec<_> = fake.calls().iter().map(|c| c.method).collect();
        assert_eq!(methods, ["GetSession"], "{method}");
    }
    Ok(())
}

#[tokio::test]
async fn token_at_the_cap_is_forwarded() -> TestResult {
    let at_cap = "~".repeat(MAX_CREDENTIAL_LEN);
    let fake = signed_in().await?;
    let case = Case::token("at cap", vec![at_cap.clone().into_bytes()]);
    let got = send(&fake, Method::POST, PATH, &case).await?;
    assert_eq!(got.status, StatusCode::OK);
    let calls = fake.calls();
    let mutation = calls
        .iter()
        .find(|c| c.method == "RevokeApiToken")
        .ok_or("no RevokeApiToken call")?;
    assert_eq!(mutation.csrf, [at_cap]);
    Ok(())
}

#[tokio::test]
async fn fake_refusing_the_token_is_403() -> TestResult {
    let fake = signed_in().await?;
    fake.script("RevokeApiToken", Reply::Status(Code::PermissionDenied))?;
    let got = send(
        &fake,
        Method::POST,
        PATH,
        &Case::token("wrong", vec![b"wrong-tok".to_vec()]),
    )
    .await?;
    assert_eq!(got.status, StatusCode::FORBIDDEN);
    assert_eq!(
        got.json()?,
        json!({"error": "forbidden", "message": MESSAGE_REVOKE_TOKEN})
    );
    assert_eq!(got.cache.as_deref(), Some("no-store"));
    let calls = fake.calls();
    let mutation = calls
        .iter()
        .find(|c| c.method == "RevokeApiToken")
        .ok_or("no RevokeApiToken call")?;
    assert_eq!(mutation.csrf, ["wrong-tok"]);
    assert!(!String::from_utf8_lossy(&got.body).contains(fake::SCRIPTED));
    Ok(())
}

#[tokio::test]
async fn origin_guard_refuses_hostile_origins() -> TestResult {
    let cases = vec![
        Case::origin("missing", &[]),
        Case::origin("foreign", &[b"https://evil.example"]),
        Case::origin("trailing slash", &[b"https://fleet.example/"]),
        Case::origin("null", &[b"null"]),
        Case::origin("empty", &[b""]),
        Case::origin("http scheme", &[b"http://fleet.example"]),
        Case::origin("default port spelled", &[b"https://fleet.example:443"]),
        Case::origin("other port", &[b"https://fleet.example:8443"]),
        Case::origin("upper host", &[b"https://FLEET.example"]),
        Case::origin("upper scheme", &[b"HTTPS://fleet.example"]),
        Case::origin("userinfo", &[b"https://user@fleet.example"]),
        Case::origin("sibling suffix", &[b"https://fleet.example.evil.example"]),
        Case::origin("trailing dot", &[b"https://fleet.example."]),
        Case::origin("leading space", &[b" https://fleet.example"]),
        Case::origin("trailing space", &[b"https://fleet.example "]),
        Case::origin("tab", &[b"https://fleet.example\t"]),
        Case::origin("obs-text", &[b"https://fleet.example\xff"]),
        Case::origin("backslash", &[b"https://fleet.example\\"]),
        Case::origin(
            "duplicate identical",
            &[ORIGIN.as_bytes(), ORIGIN.as_bytes()],
        ),
        Case::origin(
            "duplicate mixed",
            &[ORIGIN.as_bytes(), b"https://evil.example"],
        ),
    ];
    assert_refused(cases).await
}

#[test]
fn header_values_cannot_carry_cr_or_lf() {
    for raw in [
        &b"https://fleet.example\r"[..],
        b"https://fleet.example\n",
        b"a\r\nb",
    ] {
        assert!(HeaderValue::from_bytes(raw).is_err());
    }
    assert!(HeaderValue::from_bytes(ORIGIN.as_bytes()).is_ok());
}

#[tokio::test]
async fn content_type_guard_refuses_every_media_type_but_json() -> TestResult {
    let cases = vec![
        Case::content_type("missing", &[]),
        Case::content_type("empty", &[b""]),
        Case::content_type("whitespace only", &[b"   "]),
        Case::content_type("tab only", &[b"\t"]),
        Case::content_type("text plain", &[b"text/plain"]),
        Case::content_type("form", &[b"application/x-www-form-urlencoded"]),
        Case::content_type("multipart", &[b"multipart/form-data; boundary=x"]),
        Case::content_type("json5", &[b"application/json5"]),
        Case::content_type("suffix", &[b"application/jsonx"]),
        Case::content_type("list", &[b"application/json, text/plain"]),
        Case::content_type("leading space", &[b" application/json"]),
        Case::content_type("trailing space", &[b"application/json "]),
        Case::content_type("leading tab", &[b"\tapplication/json"]),
        Case::content_type("nel obs-text", &[b"application/json\x85"]),
        Case::content_type("nel inside", &[b"application\x85/json"]),
        Case::content_type("u+2028", &["application/json\u{2028}".as_bytes()]),
        Case::content_type("cyrillic a", &["\u{430}pplication/json".as_bytes()]),
        Case::content_type("fullwidth solidus", &["application\u{ff0f}json".as_bytes()]),
        Case::content_type("no subtype", &[b"application/"]),
        Case::content_type("no slash", &[b"applicationjson"]),
        Case::content_type("param without value", &[b"application/json; charset"]),
        Case::content_type("structured suffix", &[b"application/merge-patch+json"]),
        Case::content_type("text json", &[b"text/json"]),
        Case::content_type(
            "duplicate identical",
            &[b"application/json", b"application/json"],
        ),
        Case::content_type("duplicate mixed", &[b"application/json", b"text/plain"]),
    ];
    assert_refused(cases).await
}

#[test]
fn content_type_cr_and_lf_cannot_be_injected() {
    for raw in [
        &b"application/json\r"[..],
        b"application/json\n",
        b"application/json\r\nx-evil: 1",
        b"text/plain\r\n\r\napplication/json",
    ] {
        assert!(HeaderValue::from_bytes(raw).is_err());
    }
}

#[tokio::test]
async fn content_type_guard_admits_json_in_any_case_with_parameters() -> TestResult {
    for value in [
        "application/json",
        "Application/Json",
        "APPLICATION/JSON",
        "application/json; charset=utf-8",
        "application/json;charset=UTF-8",
        "application/json;",
        "application/json; charset=\"utf-8\"",
    ] {
        let fake = signed_in().await?;
        let case = Case::content_type("admitted", &[value.as_bytes()]);
        let got = send(&fake, Method::POST, PATH, &case).await?;
        assert_eq!(got.status, StatusCode::OK, "{value}");
        assert!(
            fake.calls().iter().any(|c| c.method == "RevokeApiToken"),
            "{value}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn token_guard_refuses_hostile_tokens() -> TestResult {
    let cases = vec![
        Case::token("missing", vec![]),
        Case::token("empty", vec![b"".to_vec()]),
        Case::token("over cap", vec![vec![b'a'; MAX_CREDENTIAL_LEN + 1]]),
        Case::token("inner space", vec![b"csrf tok".to_vec()]),
        Case::token("tab", vec![b"csrf\ttok".to_vec()]),
        Case::token("obs-text", vec![b"csrf\x80tok".to_vec()]),
        Case::token("non-ascii utf-8", vec!["csrf\u{e9}tok".as_bytes().to_vec()]),
        Case::token("duplicate identical", vec![TOKEN.into(), TOKEN.into()]),
        Case::token("duplicate mixed", vec![TOKEN.into(), b"other".to_vec()]),
    ];
    assert_refused(cases).await
}

fn bare() -> Case {
    Case {
        name: "bare",
        origin: vec![],
        content_type: vec![],
        token: vec![],
    }
}

#[tokio::test]
async fn guard_covers_unknown_api_paths_and_every_unsafe_method() -> TestResult {
    let bare = bare();
    for method in [Method::PUT, Method::PATCH, Method::DELETE, Method::POST] {
        for path in [PATH, "/api/nope", "/api/session"] {
            let fake = signed_in().await?;
            let got = send(&fake, method.clone(), path, &bare).await?;
            assert_eq!(got.status, StatusCode::FORBIDDEN, "{method} {path}");
            assert_eq!(got.json()?, forbidden(), "{method} {path}");
            assert_eq!(fake.calls().len(), 0, "{method} {path}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn safe_methods_skip_the_guard() -> TestResult {
    let bare = bare();
    for method in [Method::GET, Method::HEAD] {
        let fake = signed_in().await?;
        let got = send(&fake, method.clone(), "/api/session", &bare).await?;
        assert_eq!(got.status, StatusCode::OK, "{method}");
        assert_eq!(fake.calls().len(), 1, "{method}");
    }
    let fake = signed_in().await?;
    let got = send(&fake, Method::OPTIONS, "/api/session", &bare).await?;
    assert_ne!(got.status, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn paths_outside_api_skip_the_guard() -> TestResult {
    let foreign = Case::origin("foreign", &[b"https://evil.example"]);
    let fake = signed_in().await?;
    let got = send(&fake, Method::POST, "/jobs", &foreign).await?;
    assert_eq!(got.status, StatusCode::METHOD_NOT_ALLOWED);
    Ok(())
}
