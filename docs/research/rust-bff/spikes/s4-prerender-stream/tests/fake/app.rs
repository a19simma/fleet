//! Shared helpers that drive the s4 router in-process against the fake upstream.
//!
//! A test binary includes this next to the fake as
//! `#[path = "fake/app.rs"] mod app;` with `mod fake;` at the crate root.
#![expect(
    unreachable_pub,
    reason = "each test binary mounts this module privately"
)]

use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use s4_prerender_stream::{LogLimits, Upstream, WebProxy, fleet::v1::GetSessionReply};
use serde_json::Value;
use tonic::transport::Channel;
use tower::ServiceExt;

use crate::fake::{Fake, Reply};

/// Boxed error every helper returns.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Session cookie the signed-in fake accepts.
pub const COOKIE: &str = "__Host-fleet_session=sid-abc123";

/// One buffered response.
pub struct Answer {
    /// Response status.
    pub status: StatusCode,
    /// Response headers.
    pub headers: HeaderMap,
    /// Response body bytes.
    pub body: Vec<u8>,
}

impl Answer {
    /// Body parsed as JSON.
    pub fn json(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }

    /// `Cache-Control` value, when present and visible ASCII.
    pub fn cache(&self) -> Option<&str> {
        self.headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
    }
}

/// A proxy aimed at a closed port, for tests that never proxy.
pub fn idle_proxy() -> Result<WebProxy, Error> {
    let origin = url::Url::parse("https://fleet.example")?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(WebProxy::new(&origin, &web)?)
}

/// A fake whose `GetSession` confirms user `simon`, not an admin.
pub async fn signed_in_fake() -> Result<Fake, Error> {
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

/// `GET path` with [`COOKIE`] through a fresh router, under `outer`.
pub async fn get(
    fake: &Fake,
    path: &str,
    call_timeout: Duration,
    outer: Duration,
) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        call_timeout,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let stream = LogLimits::default();
    let req = Request::builder()
        .uri(path)
        .header(header::COOKIE, COOKIE)
        .body(Body::empty())?;
    let res = tokio::time::timeout(
        outer,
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
