//! Deadlines on request-body reads and on proxied response bodies, with shrunk timeouts.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;
#[path = "fake/web.rs"]
#[expect(
    dead_code,
    reason = "this binary uses only part of the shared fake web"
)]
mod fake_web;

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use fake::{Fake, Reply};
use fake_web::{Answer, FakeWeb};
use futures::StreamExt;
use s4_prerender_stream::{
    BODY_READ_TIMEOUT, LogLimits, MESSAGE_BODY_TIMEOUT, RESPONSE_IDLE_TIMEOUT, Upstream, WebProxy,
    fleet::v1::GetSessionReply,
};
use tonic::transport::Channel;
use tower::ServiceExt;
use url::Url;

type Error = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), Error>;

const OUTER: Duration = Duration::from_secs(5);
const SHRUNK: Duration = Duration::from_millis(200);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";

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

fn proxy_to(web: &str) -> Result<WebProxy, Error> {
    Ok(WebProxy::new(
        &Url::parse("https://fleet.example")?,
        &Url::parse(web)?,
    )?)
}

fn app(fake: &Fake, proxy: WebProxy) -> Result<Router, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        Duration::from_secs(5),
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    Ok(s4_prerender_stream::app(
        LogLimits::default(),
        upstream,
        proxy,
    ))
}

fn stalled() -> Body {
    let first = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"a"))]);
    Body::from_stream(first.chain(futures::stream::pending()))
}

fn late(delay: Duration) -> Body {
    Body::from_stream(futures::stream::once(async move {
        tokio::time::sleep(delay).await;
        Ok::<_, std::io::Error>(Bytes::from_static(b"ab"))
    }))
}

fn request(
    method: Method,
    path: &str,
    length: Option<usize>,
    body: Body,
) -> Result<Request<Body>, Error> {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, COOKIE);
    if let Some(n) = length {
        req = req.header(header::CONTENT_LENGTH, n);
    }
    let mut req = req.body(body)?;
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    Ok(req)
}

struct Reply408 {
    status: StatusCode,
    cache: Option<String>,
    body: Bytes,
}

async fn send(app: Router, req: Request<Body>) -> Result<Reply408, Error> {
    let res = tokio::time::timeout(OUTER, app.oneshot(req))
        .await
        .map_err(|_| "no reply within the outer timeout")??;
    let status = res.status();
    let cache = res
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().map(str::to_owned))
        .transpose()?;
    let body =
        tokio::time::timeout(OUTER, axum::body::to_bytes(res.into_body(), usize::MAX)).await??;
    Ok(Reply408 {
        status,
        cache,
        body,
    })
}

#[tokio::test]
async fn api_body_slower_than_the_read_timeout_is_408_before_the_session_lookup() -> TestResult {
    for length in [None, Some(2)] {
        let fake = signed_in().await?;
        let app = app(
            &fake,
            proxy_to("http://127.0.0.1:1")?.with_body_read_timeout(SHRUNK),
        )?;
        let got = send(
            app,
            request(Method::GET, "/api/session", length, stalled())?,
        )
        .await?;
        assert_eq!(got.status, StatusCode::REQUEST_TIMEOUT, "{length:?}");
        assert_eq!(got.cache.as_deref(), Some("no-store"));
        assert_eq!(&got.body[..], br#"{"error":"request timeout"}"#);
        assert!(fake.calls().is_empty(), "{length:?}");
    }
    assert_eq!(MESSAGE_BODY_TIMEOUT, "request timeout");
    assert_eq!(BODY_READ_TIMEOUT, Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn api_body_ten_times_over_the_read_timeout_is_408_and_one_well_under_passes() -> TestResult {
    for (delay, expected, calls) in [
        (SHRUNK * 10, StatusCode::REQUEST_TIMEOUT, 0),
        (SHRUNK / 10, StatusCode::OK, 1),
    ] {
        let fake = signed_in().await?;
        let app = app(
            &fake,
            proxy_to("http://127.0.0.1:1")?.with_body_read_timeout(SHRUNK),
        )?;
        let got = send(
            app,
            request(Method::GET, "/api/session", None, late(delay))?,
        )
        .await?;
        assert_eq!(got.status, expected, "{delay:?}");
        assert_eq!(fake.calls().len(), calls, "{delay:?}");
    }
    Ok(())
}

#[tokio::test]
async fn proxied_body_slower_than_the_read_timeout_is_408_before_upstream() -> TestResult {
    for length in [None, Some(2)] {
        let web = FakeWeb::start().await?;
        let fake = Fake::start().await?;
        let app = app(&fake, proxy_to(&web.url())?.with_body_read_timeout(SHRUNK))?;
        let got = send(app, request(Method::POST, "/logout", length, stalled())?).await?;
        assert_eq!(got.status, StatusCode::REQUEST_TIMEOUT, "{length:?}");
        assert_eq!(got.cache.as_deref(), Some("no-store"));
        assert_eq!(&got.body[..], MESSAGE_BODY_TIMEOUT.as_bytes());
        assert!(web.seen().is_empty(), "{length:?}");
    }
    Ok(())
}

#[tokio::test]
async fn slow_lengthed_upload_is_read_before_the_head_timer_starts() -> TestResult {
    let web = FakeWeb::start().await?;
    let fake = Fake::start().await?;
    let proxy = proxy_to(&web.url())?
        .with_head_timeout(SHRUNK / 10)
        .with_body_read_timeout(SHRUNK * 10);
    let app = app(&fake, proxy)?;
    let got = send(
        app,
        request(Method::POST, "/logout", Some(2), late(SHRUNK))?,
    )
    .await?;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(&got.body[..], b"ok");
    let seen = web.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body, b"ab");
    Ok(())
}

async fn proxied(idle: Duration, web: &FakeWeb) -> Result<Response, Error> {
    let fake = Fake::start().await?;
    let app = app(&fake, proxy_to(&web.url())?.with_idle_timeout(idle))?;
    let req = request(Method::GET, "/work", None, Body::empty())?;
    Ok(tokio::time::timeout(OUTER, app.oneshot(req)).await??)
}

#[tokio::test]
async fn proxied_body_with_no_frame_for_the_idle_timeout_ends_in_an_error() -> TestResult {
    let web = FakeWeb::start().await?;
    web.answer(Answer::held("first;", "second"));
    let res = proxied(SHRUNK, &web).await?;
    assert_eq!(res.status(), StatusCode::OK);
    let mut frames = res.into_body().into_data_stream();
    let first = tokio::time::timeout(OUTER, frames.next())
        .await?
        .ok_or("no first frame")??;
    assert_eq!(&first[..], b"first;");
    let next = tokio::time::timeout(OUTER, frames.next())
        .await
        .map_err(|_| "proxied body outlived the idle timeout")?;
    assert!(matches!(next, Some(Err(_))), "{next:?}");
    assert_eq!(RESPONSE_IDLE_TIMEOUT, Duration::from_secs(30));
    Ok(())
}

#[tokio::test]
async fn proxied_body_whose_frames_arrive_within_the_idle_timeout_completes() -> TestResult {
    let web = FakeWeb::start().await?;
    web.answer(Answer::held("first;", "second"));
    let res = proxied(SHRUNK * 10, &web).await?;
    let mut frames = res.into_body().into_data_stream();
    let first = tokio::time::timeout(OUTER, frames.next())
        .await?
        .ok_or("no first frame")??;
    assert_eq!(&first[..], b"first;");
    web.release();
    let mut rest = Vec::new();
    tokio::time::timeout(OUTER, async {
        while let Some(frame) = frames.next().await {
            rest.extend_from_slice(&frame?);
        }
        Ok::<_, axum::Error>(())
    })
    .await??;
    assert_eq!(rest, b"second");
    Ok(())
}
