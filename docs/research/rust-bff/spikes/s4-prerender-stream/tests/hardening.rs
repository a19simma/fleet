//! Proxy cookie join for HTTP/1 upstreams and the response security headers.

#[path = "fake/web.rs"]
#[expect(
    dead_code,
    reason = "this binary uses only part of the shared fake web router"
)]
mod fake_web;

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use fake_web::FakeWeb;
use s4_prerender_stream::{LogLimits, Upstream, WebProxy};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use url::Url;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Error = Box<dyn std::error::Error + Send + Sync>;

const OUTER: Duration = Duration::from_secs(10);
const MAX_READ: u64 = 1 << 20;
const HSTS: &str = "max-age=31536000";

struct Bff {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Bff {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn bff(origin: &str, web: &str) -> Result<Bff, Error> {
    let proxy = WebProxy::new(&Url::parse(origin)?, &Url::parse(web)?)?;
    let app = s4_prerender_stream::app(
        LogLimits::default(),
        Upstream::lazy(
            "http://127.0.0.1:1",
            s4_prerender_stream::ClientToken::fixed("test-client-token")?,
        )?,
        proxy,
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let _ = s4_prerender_stream::serve(listener, app).await;
    });
    Ok(Bff { addr, task })
}

struct Reply {
    status: u16,
    head: String,
}

impl Reply {
    fn header(&self, name: &str) -> Vec<String> {
        let prefix = format!("{name}:");
        self.head
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with(&prefix))
            .map(|l| l[prefix.len()..].trim().to_owned())
            .collect()
    }
}

async fn http1(addr: SocketAddr, method: &str, path: &str, extra: &str) -> Result<Reply, Error> {
    let mut tcp = TcpStream::connect(addr).await?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nhost: fleet.example\r\nconnection: close\r\ncontent-length: 0\r\n{extra}\r\n"
    );
    tcp.write_all(req.as_bytes()).await?;
    let mut raw = Vec::new();
    tokio::time::timeout(OUTER, (&mut tcp).take(MAX_READ).read_to_end(&mut raw)).await??;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let head = text.split("\r\n\r\n").next().unwrap_or_default().to_owned();
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("no status")?;
    Ok(Reply { status, head })
}

async fn h2_cookies(addr: SocketAddr, cookies: &[&str]) -> Result<u16, Error> {
    let tcp = TcpStream::connect(addr).await?;
    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(tcp),
    )
    .await?;
    let driver = tokio::spawn(conn);
    let mut req = hyper::Request::get("http://fleet.example/work/acme");
    for c in cookies {
        req = req.header(hyper::header::COOKIE, *c);
    }
    let req = req.body(http_body_util::Empty::<axum::body::Bytes>::new())?;
    let res = tokio::time::timeout(OUTER, sender.send_request(req)).await??;
    driver.abort();
    Ok(res.status().as_u16())
}

#[tokio::test]
async fn h2_cookie_fields_reach_http1_upstream_as_one_joined_header() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff("https://fleet.example", &fake.url()).await?;
    let status = h2_cookies(bff.addr, &["__Host-fleet_session=sid", "theme=dark", "a=b"]).await?;
    assert_eq!(status, 200);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].all("cookie"),
        ["__Host-fleet_session=sid; theme=dark; a=b"]
    );
    Ok(())
}

#[tokio::test]
async fn single_cookie_field_is_forwarded_unchanged() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff("https://fleet.example", &fake.url()).await?;
    assert_eq!(h2_cookies(bff.addr, &["a=b; c=d"]).await?, 200);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].all("cookie"), ["a=b; c=d"]);
    Ok(())
}

async fn every_class(bff: &Bff) -> Result<Vec<(&'static str, Reply)>, Error> {
    Ok(vec![
        ("embedded page", http1(bff.addr, "GET", "/jobs", "").await?),
        ("json", http1(bff.addr, "GET", "/healthz", "").await?),
        (
            "csrf error",
            http1(bff.addr, "POST", "/api/tokens/7/revoke", "").await?,
        ),
        (
            "retired 404",
            http1(bff.addr, "GET", "/s4.v1.StreamService/Watch", "").await?,
        ),
        ("proxied", http1(bff.addr, "GET", "/work/acme", "").await?),
        (
            "proxy 400",
            http1(bff.addr, "GET", "/work/%2e%2e/x", "").await?,
        ),
    ])
}

#[tokio::test]
async fn every_reply_class_carries_nosniff_and_hsts_under_an_https_origin() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff("https://fleet.example", &fake.url()).await?;
    let replies = every_class(&bff).await?;
    let statuses: Vec<u16> = replies.iter().map(|(_, r)| r.status).collect();
    assert!(statuses.contains(&200) && statuses.contains(&403) && statuses.contains(&400));
    for (name, reply) in replies {
        assert_eq!(
            reply.header("x-content-type-options"),
            ["nosniff"],
            "{name}"
        );
        assert_eq!(reply.header("strict-transport-security"), [HSTS], "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn http_origin_gets_nosniff_and_no_hsts() -> TestResult {
    let fake = FakeWeb::start().await?;
    let bff = bff("http://fleet.example", &fake.url()).await?;
    for (name, reply) in every_class(&bff).await? {
        assert_eq!(
            reply.header("x-content-type-options"),
            ["nosniff"],
            "{name}"
        );
        assert!(
            reply.header("strict-transport-security").is_empty(),
            "{name}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn upstream_security_headers_are_replaced_not_duplicated() -> TestResult {
    let fake = FakeWeb::start().await?;
    fake.answer(fake_web::Answer::new(
        200,
        &[
            ("x-content-type-options", "bogus"),
            ("strict-transport-security", "max-age=0"),
        ],
        "ok",
    ));
    let bff = bff("https://fleet.example", &fake.url()).await?;
    let reply = http1(bff.addr, "GET", "/work/acme", "").await?;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("x-content-type-options"), ["nosniff"]);
    assert_eq!(reply.header("strict-transport-security"), [HSTS]);
    Ok(())
}
