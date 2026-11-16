//! F24 cache headers: one table row per response class.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;
#[path = "fake/web.rs"]
#[expect(
    dead_code,
    reason = "this binary uses only part of the shared fake web"
)]
mod fake_web;

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
};
use fake::{Fake, Reply};
use fake_web::FakeWeb;
use s4_prerender_stream::fleet::v1::GetSessionReply;
use s4_prerender_stream::{LogLimits, MAX_PROXY_BODY, Upstream, WebProxy};
use tonic::transport::Channel;
use tower::ServiceExt;

type Error = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), Error>;

const OUTER: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const NO_STORE: Option<&str> = Some("no-store");
const NO_CACHE: Option<&str> = Some("no-cache");
const IMMUTABLE: Option<&str> = Some("public, max-age=31536000, immutable");
const UPSTREAM_CACHE: &str = "public, max-age=60";

struct Row {
    class: &'static str,
    method: Method,
    path: String,
    cookie: bool,
    status: StatusCode,
    cache: Option<&'static str>,
    headers: Vec<(&'static str, String)>,
}

impl Row {
    fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }
}

fn row(
    class: &'static str,
    method: Method,
    path: &str,
    cookie: bool,
    status: StatusCode,
    cache: Option<&'static str>,
) -> Row {
    Row {
        class,
        method,
        path: path.to_owned(),
        cookie,
        status,
        cache,
        headers: Vec::new(),
    }
}

fn immutable_asset() -> Result<String, Error> {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/build/_app/immutable/entry");
    let name = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| {
            std::path::Path::new(n)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
        })
        .ok_or("no immutable entry chunk in web/build")?;
    Ok(format!("/_app/immutable/entry/{name}"))
}

async fn send(row: &Row, fake: &Fake, web: &str) -> Result<(StatusCode, Option<String>), Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        CALL_TIMEOUT,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let stream = LogLimits::default();
    let proxy = WebProxy::new(
        &url::Url::parse("https://fleet.example")?,
        &url::Url::parse(web)?,
    )?;
    let mut req = Request::builder()
        .method(row.method.clone())
        .uri(row.path.as_str());
    if row.cookie {
        req = req.header(header::COOKIE, COOKIE);
    }
    for (name, value) in &row.headers {
        req = req.header(*name, value.as_str());
    }
    let mut req = req.body(Body::empty())?;
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000))));
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(stream, upstream, proxy).oneshot(req),
    )
    .await??;
    let cache = res
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().map(str::to_owned))
        .transpose()?;
    Ok((res.status(), cache))
}

async fn run(rows: &[Row], fake: &Fake, web: &str) -> TestResult {
    for r in rows {
        let (status, cache) = send(r, fake, web).await?;
        assert_eq!(status, r.status, "{}: status", r.class);
        assert_eq!(cache.as_deref(), r.cache, "{}: cache-control", r.class);
    }
    Ok(())
}

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "one table row per response class")]
async fn every_response_class_gets_its_cache_control() -> TestResult {
    let signed_in = Fake::start().await?;
    signed_in.script(
        "GetSession",
        Reply::ok(&GetSessionReply {
            user_id: 7,
            username: "cache-user".to_owned(),
            is_admin: false,
            csrf: "cache-csrf".to_owned(),
        }),
    )?;
    let signed_out = Fake::start().await?;
    signed_out.script("GetSession", Reply::Status(tonic::Code::Unauthenticated))?;
    let idle = "http://127.0.0.1:1";
    let asset = immutable_asset()?;
    run(
        &[
            row(
                "shell page",
                Method::GET,
                "/jobs",
                false,
                StatusCode::OK,
                NO_CACHE,
            ),
            row(
                "shell index",
                Method::GET,
                "/index.html",
                false,
                StatusCode::OK,
                NO_CACHE,
            ),
            row(
                "200.html fallback",
                Method::GET,
                "/jobs/42",
                false,
                StatusCode::OK,
                NO_CACHE,
            ),
            row(
                "immutable asset",
                Method::GET,
                &asset,
                false,
                StatusCode::OK,
                IMMUTABLE,
            ),
            row(
                "other static",
                Method::GET,
                "/_app/version.json",
                false,
                StatusCode::OK,
                NO_CACHE,
            ),
            row(
                "login signed in",
                Method::GET,
                "/login",
                true,
                StatusCode::SEE_OTHER,
                NO_STORE,
            ),
            row(
                "api success",
                Method::GET,
                "/api/session",
                true,
                StatusCode::OK,
                NO_STORE,
            ),
            row(
                "missing file 404",
                Method::GET,
                "/missing.txt",
                false,
                StatusCode::NOT_FOUND,
                NO_STORE,
            ),
            row(
                "unknown api 404",
                Method::GET,
                "/api/missing",
                false,
                StatusCode::NOT_FOUND,
                NO_STORE,
            ),
            row(
                "retired path 404",
                Method::GET,
                "/ws",
                false,
                StatusCode::NOT_FOUND,
                NO_STORE,
            ),
            row(
                "hostile path 400",
                Method::GET,
                "/jobs/a%0db",
                false,
                StatusCode::BAD_REQUEST,
                NO_STORE,
            ),
            row(
                "api bad query 400",
                Method::GET,
                "/api/jobs?bogus=1",
                true,
                StatusCode::BAD_REQUEST,
                NO_STORE,
            ),
            row(
                "shell non-GET 405",
                Method::DELETE,
                "/jobs",
                false,
                StatusCode::METHOD_NOT_ALLOWED,
                NO_STORE,
            ),
            row(
                "proxy down 503",
                Method::GET,
                "/static/passkey.js",
                false,
                StatusCode::SERVICE_UNAVAILABLE,
                NO_STORE,
            ),
        ],
        &signed_in,
        idle,
    )
    .await?;
    run(
        &[
            row(
                "login signed out",
                Method::GET,
                "/login",
                true,
                StatusCode::OK,
                NO_STORE,
            ),
            row(
                "api refusal",
                Method::GET,
                "/api/session",
                true,
                StatusCode::UNAUTHORIZED,
                NO_STORE,
            ),
            row(
                "api no cookie",
                Method::GET,
                "/api/boxes",
                false,
                StatusCode::UNAUTHORIZED,
                NO_STORE,
            ),
        ],
        &signed_out,
        idle,
    )
    .await
}

#[tokio::test]
async fn proxied_html_and_proxy_refusals_are_no_store() -> TestResult {
    let fake = Fake::start().await?;
    let web = FakeWeb::start().await?;
    web.answer(fake_web::Answer::new(
        200,
        &[
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", UPSTREAM_CACHE),
        ],
        "<p>x</p>",
    ));
    let rows = [
        row(
            "proxied html",
            Method::GET,
            "/work",
            false,
            StatusCode::OK,
            NO_STORE,
        ),
        row(
            "proxy 411",
            Method::POST,
            "/logout",
            false,
            StatusCode::LENGTH_REQUIRED,
            NO_STORE,
        )
        .header("transfer-encoding", "chunked"),
        row(
            "proxy 413",
            Method::POST,
            "/logout",
            false,
            StatusCode::PAYLOAD_TOO_LARGE,
            NO_STORE,
        )
        .header("content-length", &(MAX_PROXY_BODY + 1).to_string()),
    ];
    run(&rows, &fake, &web.url()).await?;
    assert_eq!(web.seen().len(), 1);
    Ok(())
}

#[tokio::test]
async fn proxied_static_keeps_upstream_cache_control() -> TestResult {
    let fake = Fake::start().await?;
    let web = FakeWeb::start().await?;
    web.answer(fake_web::Answer::new(
        200,
        &[
            ("content-type", "text/javascript"),
            ("cache-control", UPSTREAM_CACHE),
        ],
        "x",
    ));
    let kept = [row(
        "proxied static with cache-control",
        Method::GET,
        "/static/passkey.js",
        false,
        StatusCode::OK,
        Some(UPSTREAM_CACHE),
    )];
    run(&kept, &fake, &web.url()).await?;
    web.answer(fake_web::Answer::new(
        200,
        &[("content-type", "text/javascript")],
        "x",
    ));
    let absent = [row(
        "proxied static without cache-control",
        Method::GET,
        "/static/passkey.js",
        false,
        StatusCode::OK,
        None,
    )];
    run(&absent, &fake, &web.url()).await
}
