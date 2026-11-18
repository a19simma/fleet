//! F5 and F6: the `/api/*` session extractor and `GET /api/session` against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use fake::{Fake, Reply};
use s4_prerender_stream::fleet::v1::GetSessionReply;
use s4_prerender_stream::{
    LogLimits, MAX_CREDENTIAL_LEN, MESSAGE_UNAVAILABLE, READY_TIMEOUT, Upstream,
};
use serde_json::{Value, json};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const OUTER: Duration = Duration::from_secs(10);
const COOKIE: &str = "__Host-fleet_session";
const SID: &str = "sid-abc123";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }

    fn cache(&self) -> Option<&str> {
        self.headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
    }
}

fn idle_proxy() -> Result<s4_prerender_stream::WebProxy, Box<dyn std::error::Error + Send + Sync>> {
    let origin = url::Url::parse("https://fleet.example")?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(s4_prerender_stream::WebProxy::new(&origin, &web)?)
}

fn to(fake: &Fake) -> Result<Upstream, Box<dyn std::error::Error + Send + Sync>> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    Ok(Upstream::new(
        channel,
        READY_TIMEOUT,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    ))
}

async fn send(
    path: &str,
    cookies: &[&[u8]],
    upstream: Upstream,
) -> Result<Answer, Box<dyn std::error::Error + Send + Sync>> {
    let stream = LogLimits::default();
    let mut req = Request::builder().uri(path);
    for cookie in cookies {
        req = req.header(header::COOKIE, header::HeaderValue::from_bytes(cookie)?);
    }
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req.body(Body::empty())?),
    )
    .await??;
    let status = res.status();
    let headers = res.headers().clone();
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await?
        .to_vec();
    Ok(Answer {
        status,
        headers,
        body,
    })
}

fn signed_in(name: &str, is_admin: bool) -> Reply {
    Reply::ok(&GetSessionReply {
        user_id: 7,
        username: name.to_owned(),
        is_admin,
        csrf: "csrf-tok".to_owned(),
    })
}

fn session_cookie(value: &str) -> Vec<u8> {
    format!("{COOKIE}={value}").into_bytes()
}

#[tokio::test]
async fn session_returns_user_and_csrf_with_no_store() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", signed_in("simon", false))?;
    let cookie = format!("theme=dark; {COOKIE}={SID}; other=1");
    let res = send("/api/session", &[cookie.as_bytes()], to(&fake)?).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.cache(), Some("no-store"));
    assert_eq!(
        res.json()?,
        json!({"user": {"id": "7", "name": "simon", "isAdmin": false}, "csrf": "csrf-tok"})
    );
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls.first().map(|c| c.method), Some("GetSession"));
    assert_eq!(
        calls.first().map(|c| c.session.clone()),
        Some(vec![SID.to_owned()])
    );
    assert_eq!(calls.first().map(|c| c.csrf.len()), Some(0));
    Ok(())
}

#[tokio::test]
async fn admin_session_is_allowed_and_is_admin_passes_through() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", signed_in("root", true))?;
    let res = send("/api/session", &[&session_cookie(SID)], to(&fake)?).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(
        res.json()?,
        json!({"user": {"id": "7", "name": "root", "isAdmin": true}, "csrf": "csrf-tok"})
    );
    Ok(())
}

#[tokio::test]
async fn missing_cookie_is_401_and_never_calls_upstream() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", signed_in("simon", false))?;
    let res = send("/api/session", &[b"theme=dark"], to(&fake)?).await?;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert_eq!(res.json()?, json!({"error": "unauthenticated"}));
    assert_eq!(res.cache(), Some("no-store"));
    let bare = send("/api/session", &[], to(&fake)?).await?;
    assert_eq!(bare.status, StatusCode::UNAUTHORIZED);
    assert_eq!(fake.calls(), Vec::<fake::Call>::new());
    Ok(())
}

struct Hostile {
    name: &'static str,
    cookies: Vec<Vec<u8>>,
}

fn hostile() -> Vec<Hostile> {
    let case = |name, cookies: Vec<Vec<u8>>| Hostile { name, cookies };
    vec![
        case("empty", vec![session_cookie("")]),
        case(
            "over cap",
            vec![session_cookie(&"a".repeat(MAX_CREDENTIAL_LEN + 1))],
        ),
        case("non-ascii", vec![session_cookie("ab\u{e9}cd")]),
        case("nel", vec![session_cookie("ab\u{85}cd")]),
        case("u2028", vec![session_cookie("ab\u{2028}cd")]),
        case("inner space", vec![session_cookie("ab cd")]),
        case("inner tab", vec![session_cookie("ab\tcd")]),
        case("trailing space", vec![session_cookie("abcd ")]),
        case("missing value", vec![COOKIE.as_bytes().to_vec()]),
        case(
            "duplicate in one header",
            vec![format!("{COOKIE}=one; {COOKIE}=two").into_bytes()],
        ),
        case(
            "duplicate across headers",
            vec![session_cookie("one"), session_cookie("two")],
        ),
        case(
            "case variant name",
            vec![b"__host-fleet_session=abcd".to_vec()],
        ),
        case(
            "name prefix only",
            vec![b"__Host-fleet_session_x=abcd".to_vec()],
        ),
        case("quoted", vec![session_cookie("\"abcd\"")]),
    ]
}

#[tokio::test]
async fn hostile_cookies_are_401_and_never_call_upstream() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", signed_in("simon", false))?;
    for case in hostile() {
        let cookies: Vec<&[u8]> = case.cookies.iter().map(Vec::as_slice).collect();
        let res = send("/api/session", &cookies, to(&fake)?).await?;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", case.name);
        assert_eq!(
            res.json()?,
            json!({"error": "unauthenticated"}),
            "{}",
            case.name
        );
        assert!(fake.calls().is_empty(), "{}", case.name);
    }
    Ok(())
}

#[tokio::test]
async fn legal_cookie_at_cap_reaches_upstream() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", signed_in("simon", false))?;
    let at_cap = "~".repeat(MAX_CREDENTIAL_LEN);
    let res = send("/api/session", &[&session_cookie(&at_cap)], to(&fake)?).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(
        fake.calls().first().map(|c| c.session.clone()),
        Some(vec![at_cap])
    );
    Ok(())
}

#[tokio::test]
async fn upstream_codes_map_to_fixed_replies() -> TestResult {
    let signed_out = json!({"error": "unauthenticated"});
    let unavailable = json!({"error": "unavailable", "message": MESSAGE_UNAVAILABLE});
    let cases = [
        (Code::Unauthenticated, StatusCode::UNAUTHORIZED, &signed_out),
        (
            Code::PermissionDenied,
            StatusCode::UNAUTHORIZED,
            &signed_out,
        ),
        (Code::NotFound, StatusCode::UNAUTHORIZED, &signed_out),
        (
            Code::Unavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            &unavailable,
        ),
        (
            Code::Internal,
            StatusCode::SERVICE_UNAVAILABLE,
            &unavailable,
        ),
        (
            Code::InvalidArgument,
            StatusCode::SERVICE_UNAVAILABLE,
            &unavailable,
        ),
    ];
    for (code, status, body) in cases {
        let fake = Fake::start().await?;
        fake.script("GetSession", Reply::Status(code))?;
        let res = send("/api/session", &[&session_cookie(SID)], to(&fake)?).await?;
        assert_eq!(res.status, status, "{code:?}");
        assert_eq!(&res.json()?, body, "{code:?}");
        assert_eq!(res.cache(), Some("no-store"), "{code:?}");
        assert_eq!(fake.calls().len(), 1, "{code:?}");
    }
    Ok(())
}

#[tokio::test]
async fn unreachable_upstream_is_503() -> TestResult {
    let upstream = Upstream::lazy(
        "http://127.0.0.1:1",
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    )?;
    let res = send("/api/session", &[&session_cookie(SID)], upstream).await?;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        res.json()?,
        json!({"error": "unavailable", "message": MESSAGE_UNAVAILABLE})
    );
    Ok(())
}

#[tokio::test]
async fn slow_upstream_is_503() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", Reply::Slow(Duration::from_secs(5)))?;
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        Duration::from_millis(200),
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let res = send("/api/session", &[&session_cookie(SID)], upstream).await?;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        res.json()?,
        json!({"error": "unavailable", "message": MESSAGE_UNAVAILABLE})
    );
    Ok(())
}

#[tokio::test]
async fn empty_upstream_csrf_is_unavailable() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", Reply::Empty)?;
    let res = send("/api/session", &[&session_cookie(SID)], to(&fake)?).await?;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        res.json()?,
        json!({"error": "unavailable", "message": MESSAGE_UNAVAILABLE})
    );
    Ok(())
}

#[tokio::test]
async fn errors_never_echo_the_cookie() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", Reply::Status(Code::Unauthenticated))?;
    for value in ["SECRETMARK", "SECRET MARK"] {
        let res = send("/api/session", &[&session_cookie(value)], to(&fake)?).await?;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED);
        assert!(!String::from_utf8_lossy(&res.body).contains("SECRET"));
        for v in res.headers.values() {
            assert!(!String::from_utf8_lossy(v.as_bytes()).contains("SECRET"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn html_shell_never_varies_by_cookie() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", signed_in("simon", true))?;
    for path in ["/index.html", "/jobs", "/boxes"] {
        let anon = send(path, &[], to(&fake)?).await?;
        let with = send(path, &[&session_cookie(SID)], to(&fake)?).await?;
        assert_eq!(anon.status, StatusCode::OK, "{path}");
        assert_eq!(anon.status, with.status, "{path}");
        assert_eq!(anon.body, with.body, "{path}");
        assert_eq!(anon.headers, with.headers, "{path}");
        assert!(anon.headers.get(header::VARY).is_none(), "{path}");
        assert!(anon.headers.get(header::SET_COOKIE).is_none(), "{path}");
    }
    assert_eq!(fake.calls(), Vec::<fake::Call>::new());
    Ok(())
}
