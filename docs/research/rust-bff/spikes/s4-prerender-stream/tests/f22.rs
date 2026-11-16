//! F22: every tonic code, through the session lookup and a page call, maps to a fixed reply.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use fake::{Fake, Reply, SCRIPTED};
use s4_prerender_stream::fleet::v1::GetSessionReply;
use s4_prerender_stream::{
    LogLimits, MESSAGE_FORBIDDEN, MESSAGE_INTERNAL, MESSAGE_NOT_FOUND, MESSAGE_UNAVAILABLE,
    PageError, Upstream, WebProxy,
};
use serde_json::{Value, json};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Error = Box<dyn std::error::Error + Send + Sync>;

const OUTER: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const MARKER: &str = "UPSTREAM-LEAK-7f3a";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

fn every_code() -> Vec<Code> {
    (0..=16).map(Code::from_i32).collect()
}

fn signed_out() -> Value {
    json!({"error": "unauthenticated"})
}

fn page(error: &str, message: &str) -> Value {
    json!({"error": error, "message": message})
}

fn page_expect(code: Code) -> (StatusCode, Value) {
    match code {
        Code::Unauthenticated => (StatusCode::UNAUTHORIZED, signed_out()),
        Code::PermissionDenied => (StatusCode::FORBIDDEN, page("forbidden", MESSAGE_FORBIDDEN)),
        Code::NotFound => (StatusCode::NOT_FOUND, page("not found", MESSAGE_NOT_FOUND)),
        Code::Unavailable | Code::DeadlineExceeded => (
            StatusCode::SERVICE_UNAVAILABLE,
            page("unavailable", MESSAGE_UNAVAILABLE),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            page("internal", MESSAGE_INTERNAL),
        ),
    }
}

fn session_expect(code: Code) -> (StatusCode, Value) {
    match code {
        Code::Unauthenticated | Code::PermissionDenied | Code::NotFound => {
            (StatusCode::UNAUTHORIZED, signed_out())
        }
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            page("unavailable", MESSAGE_UNAVAILABLE),
        ),
    }
}

fn idle_proxy() -> Result<WebProxy, Error> {
    let origin = url::Url::parse("https://fleet.example")?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(WebProxy::new(&origin, &web)?)
}

async fn send(path: &str, fake: &Fake) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        CALL_TIMEOUT,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let stream = LogLimits::default();
    let req = Request::builder()
        .uri(path)
        .header(header::COOKIE, COOKIE)
        .body(Body::empty())?;
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req),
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

fn assert_fixed(res: &Answer, status: StatusCode, body: &Value, row: &str) -> TestResult {
    assert_eq!(res.status, status, "{row}");
    assert_eq!(&serde_json::from_slice::<Value>(&res.body)?, body, "{row}");
    assert_eq!(
        res.headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "{row}"
    );
    assert!(
        !String::from_utf8_lossy(&res.body).contains(MARKER),
        "{row}"
    );
    for value in res.headers.values() {
        assert!(
            !String::from_utf8_lossy(value.as_bytes()).contains(MARKER),
            "{row}"
        );
    }
    Ok(())
}

#[test]
fn code_list_covers_all_seventeen_and_the_marker_is_scripted() {
    let codes = every_code();
    let mut distinct = codes;
    distinct.sort_by_key(|c| *c as i32);
    distinct.dedup();
    assert_eq!(distinct.len(), 17);
    assert_eq!(Code::from_i32(17), Code::Unknown);
    assert!(SCRIPTED.contains(MARKER));
}

#[test]
fn from_code_maps_every_code() {
    for code in every_code() {
        let (status, _) = page_expect(code);
        assert_eq!(PageError::from_code(code).status(), status, "{code:?}");
    }
}

#[tokio::test]
async fn every_code_on_a_page_call_maps_to_a_fixed_reply() -> TestResult {
    for code in every_code() {
        let fake = Fake::start().await?;
        fake.script(
            "GetSession",
            Reply::ok(&GetSessionReply {
                user_id: 7,
                username: "simon".to_owned(),
                is_admin: false,
                csrf: "csrf-tok".to_owned(),
            }),
        )?;
        fake.script("ListBoxesPage", Reply::Status(code))?;
        let res = send("/api/boxes", &fake).await?;
        let (status, body) = page_expect(code);
        assert_fixed(&res, status, &body, &format!("page {code:?}"))?;
        let methods: Vec<&str> = fake.calls().into_iter().map(|c| c.method).collect();
        assert_eq!(methods, ["GetSession", "ListBoxesPage"], "page {code:?}");
    }
    Ok(())
}

#[tokio::test]
async fn every_code_on_the_session_lookup_maps_to_a_fixed_reply() -> TestResult {
    for code in every_code() {
        let fake = Fake::start().await?;
        fake.script("GetSession", Reply::Status(code))?;
        let res = send("/api/boxes", &fake).await?;
        let (status, body) = session_expect(code);
        assert_fixed(&res, status, &body, &format!("session {code:?}"))?;
        let methods: Vec<&str> = fake.calls().into_iter().map(|c| c.method).collect();
        assert_eq!(methods, ["GetSession"], "session {code:?}");
    }
    Ok(())
}
