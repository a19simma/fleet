//! The 4 KiB request body cap on `/api/*` and the Connect stream route.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    http::{Method, Request, StatusCode, header},
};
use fake::{Fake, Reply};
use s4_prerender_stream::fleet::v1::GetSessionReply;
use s4_prerender_stream::{MAX_API_BODY, MAX_PROXY_BODY, StreamService, Upstream, WebProxy};
use tonic::transport::Channel;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Error = Box<dyn std::error::Error>;

const OUTER: Duration = Duration::from_secs(30);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const WATCH: &str = "/s4.v1.StreamService/Watch";
const ENVELOPE_HEADER: usize = 5;

enum Length {
    Declared,
    Chunked,
}

struct App {
    fake: Fake,
    active: Arc<AtomicUsize>,
    body: Vec<u8>,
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
    let upstream = Upstream::new(channel, Duration::from_secs(5));
    let stream = StreamService::new(Duration::from_secs(1))?;
    let active = stream.active_streams();
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, COOKIE);
    if let Length::Declared = length {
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
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req),
    )
    .await??;
    let status = res.status();
    let body = tokio::time::timeout(OUTER, axum::body::to_bytes(res.into_body(), usize::MAX))
        .await??
        .to_vec();
    Ok((status, App { fake, active, body }))
}

async fn api(bytes: Vec<u8>, length: &Length) -> Result<(StatusCode, App), Error> {
    send(Method::GET, "/api/session", None, bytes, length).await
}

fn watch_envelope(total: usize) -> Vec<u8> {
    let json_len = total - ENVELOPE_HEADER;
    let mut json = br#"{"count":1,"durationMs":50}"#.to_vec();
    json.resize(json_len, b' ');
    let mut out = vec![0u8];
    out.extend_from_slice(&u32::try_from(json_len).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(&json);
    out
}

async fn watch(total: usize, length: &Length) -> Result<(StatusCode, App), Error> {
    send(
        Method::POST,
        WATCH,
        Some("application/connect+json"),
        watch_envelope(total),
        length,
    )
    .await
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
    let upstream = Upstream::new(channel, Duration::from_secs(5));
    let stream = StreamService::new(Duration::from_secs(1))?;
    let req = Request::builder()
        .uri("/api/session")
        .header(header::COOKIE, COOKIE)
        .header(header::CONTENT_LENGTH, MAX_API_BODY + 1)
        .body(Body::from_stream(futures::stream::pending::<
            Result<Bytes, std::io::Error>,
        >()))?;
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req),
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
    let upstream = Upstream::new(channel, Duration::from_secs(5));
    let stream = StreamService::new(Duration::from_secs(1))?;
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
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req),
    )
    .await??;
    let status = res.status();
    let cache = res.headers().get(header::CACHE_CONTROL).cloned();
    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(cache.as_ref().map(|v| v.as_bytes()), Some(&b"no-store"[..]));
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
async fn stream_request_at_cap_opens_the_stream() -> TestResult {
    for length in [Length::Declared, Length::Chunked] {
        let (status, app) = watch(MAX_API_BODY, &length).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8_lossy(&app.body).contains("tick"));
        assert_eq!(app.active.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[tokio::test]
async fn stream_request_over_cap_is_413_and_opens_nothing() -> TestResult {
    for length in [Length::Declared, Length::Chunked] {
        let (status, app) = watch(MAX_API_BODY + 1, &length).await?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(!String::from_utf8_lossy(&app.body).contains("tick"));
        assert_eq!(app.active.load(Ordering::SeqCst), 0);
        assert_eq!(app.fake.calls().len(), 0);
    }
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
