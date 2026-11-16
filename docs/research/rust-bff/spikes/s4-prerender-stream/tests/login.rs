//! F8 `/login` and the F12/F13 prerendered shells against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use fake::{Fake, Reply};
use s4_prerender_stream::fleet::v1::{
    BoxPageRow, BoxPageState, GetSessionReply, JobPageRow, JobState, ListBoxesPageReply,
    ListJobsPageReply,
};
use s4_prerender_stream::{LogLimits, MESSAGE_NEEDS_JS, SIGNED_IN_HOME, Upstream, WebProxy};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Error = Box<dyn std::error::Error + Send + Sync>;

const OUTER: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const USER: &str = "sentinel-user-qx";
const CSRF: &str = "sentinel-csrf-qx";
const BOX: &str = "sentinel-box-qx";
const REPO: &str = "sentinel/repo-qx";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn header(&self, name: header::HeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

fn idle_proxy() -> Result<WebProxy, Error> {
    let origin = url::Url::parse("https://fleet.example")?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(WebProxy::new(&origin, &web)?)
}

async fn fake_with(session: Reply) -> Result<Fake, Error> {
    let fake = Fake::start().await?;
    fake.script("GetSession", session)?;
    fake.script(
        "ListBoxesPage",
        Reply::ok(&ListBoxesPageReply {
            as_of_ms: 1,
            rows: vec![BoxPageRow {
                name: BOX.to_owned(),
                state: BoxPageState::Live.into(),
                fleetd_version: String::new(),
                heartbeat_age_s: None,
                busy: false,
                running_job_id: None,
            }],
        }),
    )?;
    fake.script(
        "ListJobsPage",
        Reply::ok(&ListJobsPageReply {
            jobs: vec![JobPageRow {
                job_id: "42".to_owned(),
                state: JobState::Running.into(),
                r#box: BOX.to_owned(),
                repo: REPO.to_owned(),
                created_ms: 1,
                finished_ms: None,
                duration_s: None,
            }],
        }),
    )?;
    Ok(fake)
}

fn signed_in() -> Reply {
    Reply::ok(&GetSessionReply {
        user_id: 7,
        username: USER.to_owned(),
        is_admin: false,
        csrf: CSRF.to_owned(),
    })
}

async fn send(
    method: Method,
    path: &str,
    cookie: Option<&str>,
    fake: &Fake,
) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        CALL_TIMEOUT,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let stream = LogLimits::default();
    let mut req = Request::builder().method(method).uri(path);
    if let Some(cookie) = cookie {
        req = req.header(header::COOKIE, cookie);
    }
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req.body(Body::empty())?),
    )
    .await??;
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await?;
    Ok(Answer {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec())?,
    })
}

fn assert_login_page(a: &Answer) {
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(a.header(header::CACHE_CONTROL), Some("no-store"));
    assert!(a.header(header::CONTENT_SECURITY_POLICY).is_some());
    for part in [
        "<script src=\"/static/passkey.js\" defer",
        "id=\"app\" data-mode=\"login\"",
        "id=\"passkey-form\"",
        "id=\"username\"",
        "id=\"status\"",
        "<title>Sign in · Fleet</title>",
    ] {
        assert!(a.body.contains(part), "login page lacks {part}");
    }
}

#[tokio::test]
async fn signed_in_get_login_redirects_to_jobs() -> TestResult {
    let fake = fake_with(signed_in()).await?;
    for method in [Method::GET, Method::HEAD] {
        let a = send(method, "/login?next=%2Fboxes", Some(COOKIE), &fake).await?;
        assert_eq!(a.status, StatusCode::SEE_OTHER);
        assert_eq!(a.header(header::LOCATION), Some(SIGNED_IN_HOME));
        assert_eq!(a.header(header::CACHE_CONTROL), Some("no-store"));
    }
    assert_eq!(SIGNED_IN_HOME, "/jobs");
    Ok(())
}

#[tokio::test]
async fn signed_out_get_login_serves_prerendered_page_without_upstream_call() -> TestResult {
    let fake = fake_with(signed_in()).await?;
    let a = send(Method::GET, "/login", None, &fake).await?;
    assert_login_page(&a);
    assert_eq!(fake.calls(), Vec::<fake::Call>::new());
    Ok(())
}

#[tokio::test]
async fn refused_or_unreachable_session_gets_the_login_page() -> TestResult {
    for code in [
        Code::Unauthenticated,
        Code::PermissionDenied,
        Code::Unavailable,
        Code::Internal,
    ] {
        let fake = fake_with(Reply::Status(code)).await?;
        let a = send(Method::GET, "/login", Some(COOKIE), &fake).await?;
        assert_login_page(&a);
        assert_eq!(fake.calls().len(), 1, "{code:?}");
    }
    let fake = fake_with(Reply::Slow(Duration::from_secs(5))).await?;
    assert_login_page(&send(Method::GET, "/login", Some(COOKIE), &fake).await?);
    Ok(())
}

#[tokio::test]
async fn hostile_login_target_is_400_before_the_session_lookup() -> TestResult {
    let fake = fake_with(signed_in()).await?;
    let long = format!(
        "/login?next={}",
        "a".repeat(s4_prerender_stream::MAX_PROXY_PATH)
    );
    let a = send(Method::GET, &long, Some(COOKIE), &fake).await?;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    assert_eq!(a.body, s4_prerender_stream::BAD_REQUEST);
    assert!(!a.body.contains("aaaa"));
    assert_eq!(fake.calls(), Vec::<fake::Call>::new());
    let control = format!(
        "/login?next={}",
        "a".repeat(s4_prerender_stream::MAX_PROXY_PATH - "/login?next=".len())
    );
    assert_eq!(
        send(Method::GET, &control, Some(COOKIE), &fake)
            .await?
            .status,
        StatusCode::SEE_OTHER
    );
    Ok(())
}

#[tokio::test]
async fn native_post_login_is_400_needs_js() -> TestResult {
    let fake = fake_with(signed_in()).await?;
    let a = send(Method::POST, "/login", Some(COOKIE), &fake).await?;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    assert_eq!(a.body, MESSAGE_NEEDS_JS);
    assert_eq!(a.header(header::CACHE_CONTROL), Some("no-store"));
    assert_eq!(fake.calls(), Vec::<fake::Call>::new());
    Ok(())
}

#[tokio::test]
async fn prerendered_shells_hold_no_user_data_and_call_no_upstream() -> TestResult {
    let fake = fake_with(signed_in()).await?;
    for (path, title) in [
        ("/boxes", "<title>Boxes · Fleet</title>"),
        (
            "/jobs?status=running&box=sentinel-box-qx",
            "<title>Jobs · Fleet</title>",
        ),
        ("/login", "<title>Sign in · Fleet</title>"),
    ] {
        let cookie = (path != "/login").then_some(COOKIE);
        let a = send(Method::GET, path, cookie, &fake).await?;
        assert_eq!(a.status, StatusCode::OK, "{path}");
        assert!(a.body.contains(title), "{path} is not its prerendered page");
        for secret in [USER, CSRF, BOX, REPO, "sid-abc123", "\"rows\""] {
            assert!(!a.body.contains(secret), "{path} holds {secret}");
        }
    }
    assert_eq!(fake.calls(), Vec::<fake::Call>::new());
    Ok(())
}
