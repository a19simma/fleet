//! Liveness, readiness and the fixed redirects `/` and `/tokens`.

use std::time::Duration;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use tonic::{
    Code,
    transport::{Channel, Endpoint},
};

use crate::{
    Credentials, MAX_PAGES,
    fleet::v1::{GetSessionRequest, fleet_session_client::FleetSessionClient},
};

/// Per-call deadline of [`Upstream::lazy`]: the `/readyz` probe and every other upstream call.
pub const READY_TIMEOUT: Duration = Duration::from_secs(2);

/// The shared upstream `fleet.v1` channel and the per-call deadline.
///
/// Built once at startup; handlers clone the [`Channel`], which multiplexes
/// every call over one connection.
#[derive(Clone, Debug)]
pub struct Upstream {
    channel: Channel,
    call_timeout: Duration,
    max_pages: usize,
}

impl Upstream {
    /// Wrap `channel`, giving every upstream call `call_timeout`.
    ///
    /// The readiness probe, session lookups, page reads, account writes and
    /// the log stream open all use it.
    pub const fn new(channel: Channel, call_timeout: Duration) -> Self {
        Self {
            channel,
            call_timeout,
            max_pages: MAX_PAGES,
        }
    }

    /// Cap `GET /api/jobs/{id}` at `max_pages` `ReadTranscript` calls instead of [`MAX_PAGES`].
    #[must_use]
    pub fn with_max_pages(self, max_pages: usize) -> Self {
        Self { max_pages, ..self }
    }

    /// Lazily connecting channel to `url` with [`READY_TIMEOUT`].
    ///
    /// No connection is attempted until the first call.
    ///
    /// # Errors
    ///
    /// Returns the transport error when `url` is not a valid URI.
    pub fn lazy(url: &str) -> Result<Self, tonic::transport::Error> {
        let channel = Endpoint::from_shared(url.to_owned())?.connect_lazy();
        Ok(Self::new(channel, READY_TIMEOUT))
    }

    /// A handle on the shared channel.
    pub fn channel(&self) -> Channel {
        self.channel.clone()
    }

    pub(crate) const fn call_timeout(&self) -> Duration {
        self.call_timeout
    }

    pub(crate) const fn max_pages(&self) -> usize {
        self.max_pages
    }
}

const fn answered(code: Code) -> bool {
    !matches!(code, Code::Unavailable | Code::DeadlineExceeded)
}

async fn probe(upstream: &Upstream) -> bool {
    let mut client =
        FleetSessionClient::with_interceptor(upstream.channel(), Credentials::Anonymous);
    match tokio::time::timeout(
        upstream.call_timeout,
        client.get_session(GetSessionRequest {}),
    )
    .await
    {
        Ok(Ok(_)) => true,
        Ok(Err(status)) => answered(status.code()),
        Err(_) => false,
    }
}

pub(crate) async fn readyz(State(upstream): State<Upstream>) -> Response {
    if probe(&upstream).await {
        (StatusCode::OK, "ready").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready").into_response()
    }
}

pub(crate) async fn healthz() -> &'static str {
    "ok"
}

pub(crate) async fn root() -> Redirect {
    Redirect::to("/jobs")
}

pub(crate) async fn tokens() -> Redirect {
    Redirect::to("/account#tokens")
}
