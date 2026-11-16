//! The 4 KiB request body cap on `/api/*`; the `Follow` route cap lives in `tests/log.rs`.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    http::{Method, Request, StatusCode, header},
};
use fake::{Fake, Reply};
use s4_prerender_stream::fleet::v1::GetSessionReply;
use s4_prerender_stream::{LogLimits, MAX_API_BODY, MAX_PROXY_BODY, Upstream, WebProxy};
use tonic::transport::Channel;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Error = Box<dyn std::error::Error + Send + Sync>;

const OUTER: Duration = Duration::from_secs(30);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";

enum Length {
    Declared,
    Chunked,
}

struct App {
    fake: Fake,
}

fn idle_proxy() -> Result<WebProxy, Error> {
    let origin = url::Url::parse("https://fleet.example")?;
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
            csrf: "csrf-tok".to_owned(),
        }),
    )?;
    Ok(fake)
}

fn body(bytes: Vec<u8>, length: &Length) -> Body {
    match length {
        Length::Declared => Body::from(bytes),
        Length::Chunked => {
            let mid = bytes.len() / 2;
            let (a, b) = bytes.split_at(mid);
            let chunks = vec![
                Ok::<_, std::io::Error>(Bytes::copy_from_slice(a)),
                Ok(Bytes::copy_from_slice(b)),
            ];
            Body::from_stream(futures::stream::iter(chunks))
        }
    }
}

async fn send(
    method: Method,
    path: &str,
    content_type: Option<&str>,
    bytes: Vec<u8>,
    length: &Length,
) -> Result<(StatusCode, App), Error> {
    let fake = signed_in().await?;
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        Duration::from_secs(5),
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let limits = LogLimits::default();
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, COOKIE);
    if matches!(length, Length::Declared) {
        req = req.header(header::CONTENT_LENGTH, bytes.len());
    }
    if let Some(ct) = content_type {
        req = req.header(header::CONTENT_TYPE, ct);
    }
    let mut req = req.body(body(bytes, length))?;
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            40000,
        ))));
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(limits, upstream, idle_proxy()?).oneshot(req),
    )
    .await??;
    let status = res.status();
    tokio::time::timeout(OUTER, axum::body::to_bytes(res.into_body(), usize::MAX)).await??;
    Ok((status, App { fake }))
}

async fn api(bytes: Vec<u8>, length: &Length) -> Result<(StatusCode, App), Error> {
    send(Method::GET, "/api/session", None, bytes, length).await
}

#[tokio::test]
async fn api_body_at_cap_is_accepted_both_ways() -> TestResult {
    for length in [Length::Declared, Length::Chunked] {
        let (status, app) = api(vec![b'a'; MAX_API_BODY], &length).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(app.fake.calls().len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn api_body_over_cap_is_413_before_the_session_lookup() -> TestResult {
    for length in [Length::Declared, Length::Chunked] {
        let (status, app) = api(vec![b'a'; MAX_API_BODY + 1], &length).await?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(app.fake.calls().len(), 0);
    }
    Ok(())
}

#[tokio::test]
async fn api_cap_counts_bytes_not_characters() -> TestResult {
    let over = "\u{e9}".repeat(MAX_API_BODY / 2 + 1);
    assert!(over.chars().count() < MAX_API_BODY);
    assert!(over.len() > MAX_API_BODY);
    for length in [Length::Declared, Length::Chunked] {
        let (status, app) = api(over.clone().into_bytes(), &length).await?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(app.fake.calls().len(), 0);
    }
    let at = "\u{e9}".repeat(MAX_API_BODY / 2);
    assert_eq!(at.len(), MAX_API_BODY);
    let (status, app) = api(at.into_bytes(), &Length::Chunked).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(app.fake.calls().len(), 1);
    Ok(())
}

#[tokio::test]
async fn declared_length_over_cap_is_413_without_reading_the_body() -> TestResult {
    let fake = signed_in().await?;
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        Duration::from_secs(5),
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let limits = LogLimits::default();
    let req = Request::builder()
        .uri("/api/session")
        .header(header::COOKIE, COOKIE)
        .header(header::CONTENT_LENGTH, MAX_API_BODY + 1)
        .body(Body::from_stream(futures::stream::pending::<
            Result<Bytes, std::io::Error>,
        >()))?;
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(limits, upstream, idle_proxy()?).oneshot(req),
    )
    .await??;
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fake.calls().len(), 0);
    Ok(())
}

#[tokio::test]
async fn api_body_that_fails_mid_read_is_400_before_the_session_lookup() -> TestResult {
    let fake = signed_in().await?;
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        Duration::from_secs(5),
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let limits = LogLimits::default();
    let chunks = vec![
        Ok(Bytes::from_static(b"ab")),
        Err(std::io::Error::other("reset")),
    ];
    let req = Request::builder()
        .uri("/api/session")
        .header(header::COOKIE, COOKIE)
        .body(Body::from_stream(futures::stream::iter(chunks)))?;
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(limits, upstream, idle_proxy()?).oneshot(req),
    )
    .await??;
    let status = res.status();
    let cache = res.headers().get(header::CACHE_CONTROL).cloned();
    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        cache.as_ref().map(axum::http::HeaderValue::as_bytes),
        Some(&b"no-store"[..])
    );
    assert_eq!(&body[..], br#"{"error":"bad request"}"#);
    assert_eq!(fake.calls().len(), 0);
    Ok(())
}

#[tokio::test]
async fn unknown_api_path_over_cap_is_413() -> TestResult {
    let (status, _) = send(
        Method::POST,
        "/api/nope",
        None,
        vec![b'a'; MAX_API_BODY + 1],
        &Length::Chunked,
    )
    .await?;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    Ok(())
}

#[tokio::test]
async fn proxied_path_keeps_its_own_limit() -> TestResult {
    let (status, _) = send(
        Method::POST,
        "/logout",
        Some("application/x-www-form-urlencoded"),
        vec![b'a'; MAX_API_BODY * 2],
        &Length::Declared,
    )
    .await?;
    assert_ne!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _) = send(
        Method::POST,
        "/logout",
        Some("application/x-www-form-urlencoded"),
        vec![b'a'; MAX_PROXY_BODY + 1],
        &Length::Declared,
    )
    .await?;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    Ok(())
}
