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

use tonic::service::interceptor::InterceptedService;

use crate::{
    CallCredentials, ClientToken, Credentials, MAX_PAGES,
    fleet::v1::{GetSessionRequest, fleet_session_client::FleetSessionClient},
};

/// Deadline of the `/readyz` probe, and of nothing else.
pub const READY_TIMEOUT: Duration = Duration::from_secs(2);

/// Per-call deadline of [`Upstream::lazy`] for every data call: session lookups, page reads, account writes and the log stream open.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The shared upstream `fleet.v1` channel, the client token and the per-call deadline.
///
/// Built once at startup; handlers clone the [`Channel`], which multiplexes
/// every call over one connection. Every call goes through
/// [`Upstream::intercepted`], so each carries the client token.
#[derive(Clone, Debug)]
pub struct Upstream {
    channel: Channel,
    client: ClientToken,
    call_timeout: Duration,
    ready_timeout: Duration,
    max_pages: usize,
}

impl Upstream {
    /// Wrap `channel`, giving every data call `call_timeout` and the token cached in `client`.
    ///
    /// Session lookups, page reads, account writes and the log stream open
    /// use it. The `/readyz` probe keeps [`READY_TIMEOUT`]; replace that
    /// with [`Upstream::with_ready_timeout`].
    pub const fn new(channel: Channel, call_timeout: Duration, client: ClientToken) -> Self {
        Self {
            channel,
            client,
            call_timeout,
            ready_timeout: READY_TIMEOUT,
            max_pages: MAX_PAGES,
        }
    }

    /// Cap `GET /api/jobs/{id}` at `max_pages` `ReadTranscript` calls instead of [`MAX_PAGES`].
    #[must_use]
    pub fn with_max_pages(self, max_pages: usize) -> Self {
        Self { max_pages, ..self }
    }

    /// Give the `/readyz` probe `ready_timeout` instead of [`READY_TIMEOUT`].
    #[must_use]
    pub fn with_ready_timeout(self, ready_timeout: Duration) -> Self {
        Self {
            ready_timeout,
            ..self
        }
    }

    /// Lazily connecting channel to `url` with [`CALL_TIMEOUT`] for data calls and [`READY_TIMEOUT`] for `/readyz`.
    ///
    /// No connection is attempted until the first call.
    ///
    /// # Errors
    ///
    /// Returns the transport error when `url` is not a valid URI.
    pub fn lazy(url: &str, client: ClientToken) -> Result<Self, tonic::transport::Error> {
        let channel = Endpoint::from_shared(url.to_owned())?.connect_lazy();
        Ok(Self::new(channel, CALL_TIMEOUT, client))
    }

    /// The shared channel behind [`CallCredentials`] for `credentials`.
    pub fn intercepted(
        &self,
        credentials: Credentials,
    ) -> InterceptedService<Channel, CallCredentials> {
        InterceptedService::new(
            self.channel.clone(),
            CallCredentials::new(self.client.clone(), credentials),
        )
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
    let mut client = FleetSessionClient::new(upstream.intercepted(Credentials::Anonymous));
    match tokio::time::timeout(
        upstream.ready_timeout,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lazy_gives_data_calls_the_call_timeout_and_readyz_the_ready_timeout()
    -> Result<(), tonic::transport::Error> {
        let upstream = Upstream::lazy("http://127.0.0.1:1", ClientToken::unloaded())?;
        assert_eq!(upstream.call_timeout(), CALL_TIMEOUT);
        assert_eq!(upstream.ready_timeout, READY_TIMEOUT);
        assert!(CALL_TIMEOUT > READY_TIMEOUT);
        Ok(())
    }
}
