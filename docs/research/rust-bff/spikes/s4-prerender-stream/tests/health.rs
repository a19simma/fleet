//! F1 to F4: root and tokens redirects, liveness, and readiness against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::{Duration, Instant};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use fake::{Fake, Reply};
use s4_prerender_stream::{CALL_TIMEOUT, ClientToken, LogLimits, READY_TIMEOUT, Upstream};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const OUTER: Duration = Duration::from_secs(10);
const SHRUNK: Duration = Duration::from_millis(200);
const SLOW: Duration = Duration::from_secs(5);

struct Answer {
    status: StatusCode,
    location: Option<String>,
    body: String,
}

fn idle_proxy() -> Result<s4_prerender_stream::WebProxy, Box<dyn std::error::Error + Send + Sync>> {
    let origin = url::Url::parse("https://fleet.example")?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(s4_prerender_stream::WebProxy::new(&origin, &web)?)
}

async fn get(
    path: &str,
    upstream: Upstream,
) -> Result<Answer, Box<dyn std::error::Error + Send + Sync>> {
    let stream = LogLimits::default();
    let req = Request::builder().uri(path).body(Body::empty())?;
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req),
    )
    .await??;
    let status = res.status();
    let location = res
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().map(str::to_owned))
        .transpose()?;
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await?;
    Ok(Answer {
        status,
        location,
        body: String::from_utf8(bytes.to_vec())?,
    })
}

fn unused() -> Result<Upstream, Box<dyn std::error::Error + Send + Sync>> {
    Ok(Upstream::lazy(
        "http://127.0.0.1:1",
        ClientToken::fixed("test-client-token")?,
    )?)
}

fn to(
    fake: &Fake,
    ready_timeout: Duration,
) -> Result<Upstream, Box<dyn std::error::Error + Send + Sync>> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    Ok(Upstream::new(
        channel,
        CALL_TIMEOUT,
        ClientToken::fixed("test-client-token")?,
    )
    .with_ready_timeout(ready_timeout))
}

async fn readyz(
    reply: Reply,
    ready_timeout: Duration,
) -> Result<Answer, Box<dyn std::error::Error + Send + Sync>> {
    let fake = Fake::start().await?;
    fake.script("GetSession", reply)
        .map_err(|_| "GetSession is a fake method")?;
    let answer = get("/readyz", to(&fake, ready_timeout)?).await?;
    let calls = fake.calls();
    let [call] = calls.as_slice() else {
        return Err("readyz must make exactly one call".into());
    };
    assert_eq!(call.method, "GetSession");
    assert!(
        call.client == ["test-client-token"],
        "probe must carry the client token"
    );
    assert!(call.session.is_empty(), "probe must be anonymous");
    assert!(call.csrf.is_empty(), "probe must be anonymous");
    Ok(answer)
}

#[tokio::test]
async fn root_redirects_303_to_jobs() -> TestResult {
    let answer = get("/", unused()?).await?;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert_eq!(answer.location.as_deref(), Some("/jobs"));
    Ok(())
}

#[tokio::test]
async fn healthz_answers_200_ok() -> TestResult {
    let answer = get("/healthz", unused()?).await?;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, "ok");
    Ok(())
}

#[tokio::test]
async fn tokens_redirects_303_to_account_tokens() -> TestResult {
    let answer = get("/tokens", unused()?).await?;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert_eq!(answer.location.as_deref(), Some("/account#tokens"));
    Ok(())
}

#[tokio::test]
async fn readyz_ready_when_upstream_answers_any_other_code() -> TestResult {
    let replies = [
        ("ok", Reply::Empty),
        ("unauthenticated", Reply::Status(Code::Unauthenticated)),
        ("not found", Reply::Status(Code::NotFound)),
        ("permission denied", Reply::Status(Code::PermissionDenied)),
        ("internal", Reply::Status(Code::Internal)),
        ("cancelled by upstream", Reply::Status(Code::Cancelled)),
    ];
    for (name, reply) in replies {
        let answer = readyz(reply, READY_TIMEOUT).await?;
        assert_eq!(answer.status, StatusCode::OK, "{name}");
        assert_eq!(answer.body, "ready", "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn readyz_probe_carries_the_client_token() -> TestResult {
    let fake = Fake::start().await?;
    let answer = get("/readyz", to(&fake, READY_TIMEOUT)?).await?;
    assert_eq!(answer.status, StatusCode::OK);
    let clients: Vec<Vec<String>> = fake.calls().into_iter().map(|c| c.client).collect();
    assert!(
        clients == [vec!["test-client-token".to_owned()]],
        "probe client header differs"
    );
    Ok(())
}

#[tokio::test]
async fn readyz_503_while_no_client_token_was_ever_loaded() -> TestResult {
    let fake = Fake::start().await?;
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(channel, CALL_TIMEOUT, ClientToken::unloaded());
    let answer = get("/readyz", upstream).await?;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body, "not ready");
    assert!(fake.calls().is_empty(), "no call without a client token");
    Ok(())
}

#[tokio::test]
async fn readyz_503_on_upstream_unavailable() -> TestResult {
    let answer = readyz(Reply::Status(Code::Unavailable), READY_TIMEOUT).await?;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body, "not ready");
    Ok(())
}

#[tokio::test]
async fn readyz_503_on_upstream_deadline_exceeded() -> TestResult {
    let answer = readyz(Reply::Status(Code::DeadlineExceeded), READY_TIMEOUT).await?;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body, "not ready");
    Ok(())
}

#[tokio::test]
async fn readyz_503_when_probe_outlives_its_timeout() -> TestResult {
    let started = Instant::now();
    let answer = readyz(Reply::Slow(SLOW), SHRUNK).await?;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body, "not ready");
    assert!(started.elapsed() < SLOW, "probe waited for the slow reply");
    Ok(())
}

#[tokio::test]
async fn readyz_ready_when_slow_reply_beats_its_timeout() -> TestResult {
    let answer = readyz(Reply::Slow(Duration::from_millis(50)), READY_TIMEOUT).await?;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body, "ready");
    Ok(())
}

#[tokio::test]
async fn readyz_503_when_upstream_refuses_connection() -> TestResult {
    let fake = Fake::start().await?;
    let upstream = to(&fake, READY_TIMEOUT)?;
    drop(fake);
    let answer = get("/readyz", upstream).await?;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body, "not ready");
    Ok(())
}

#[test]
fn ready_timeout_is_two_seconds() {
    assert_eq!(READY_TIMEOUT, Duration::from_secs(2));
}

#[test]
fn call_timeout_is_ten_seconds() {
    assert_eq!(CALL_TIMEOUT, Duration::from_secs(10));
}

#[tokio::test]
async fn readyz_uses_the_ready_timeout_not_the_call_timeout() -> TestResult {
    let fake = Fake::start().await?;
    let ready = SLOW / 100;
    fake.script("GetSession", Reply::Slow(ready * 10))
        .map_err(|_| "GetSession is a fake method")?;
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(channel, SLOW, ClientToken::fixed("test-client-token")?)
        .with_ready_timeout(ready);
    let answer = get("/readyz", upstream).await?;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.body, "not ready");
    Ok(())
}
