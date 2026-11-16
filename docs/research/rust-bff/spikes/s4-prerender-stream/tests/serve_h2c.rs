//! The shipped serve path speaks h2c prior knowledge and the shipped axum build has `http2`.

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use http_body_util::BodyExt;
use s4_prerender_stream::{LogLimits, Upstream, WebProxy};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const OUTER: Duration = Duration::from_secs(10);

#[tokio::test]
async fn h2c_prior_knowledge_reaches_the_shipped_serve_path() -> TestResult {
    let proxy = WebProxy::new(
        &Url::parse("https://fleet.example")?,
        &Url::parse("http://127.0.0.1:1")?,
    )?;
    let app = s4_prerender_stream::app(
        LogLimits::default(),
        Upstream::lazy(
            "http://127.0.0.1:1",
            s4_prerender_stream::ClientToken::fixed("test-client-token")?,
        )?,
        proxy,
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr: SocketAddr = listener.local_addr()?;
    let server = tokio::spawn(s4_prerender_stream::serve(listener, app));
    let tcp = TcpStream::connect(addr).await?;
    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(tcp),
    )
    .await?;
    let driver = tokio::spawn(conn);
    let req = hyper::Request::get("http://fleet.example/healthz")
        .body(http_body_util::Empty::<axum::body::Bytes>::new())?;
    let res = tokio::time::timeout(OUTER, sender.send_request(req)).await??;
    assert_eq!(res.version(), hyper::Version::HTTP_2);
    assert_eq!(res.status(), 200);
    let body = tokio::time::timeout(OUTER, res.into_body().collect())
        .await??
        .to_bytes();
    assert!(!body.is_empty());
    driver.abort();
    server.abort();
    Ok(())
}

#[test]
fn shipped_axum_dependency_enables_http1_and_http2() -> TestResult {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let out = std::process::Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
            "--manifest-path",
            manifest,
        ])
        .output()?;
    assert!(out.status.success());
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let axum = meta["packages"][0]["dependencies"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["name"] == "axum" && d["kind"].is_null())
        .ok_or("no normal axum dependency")?;
    let features: Vec<&str> = axum["features"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    for want in ["http1", "http2", "tokio"] {
        assert!(features.contains(&want), "{want}");
    }
    Ok(())
}
