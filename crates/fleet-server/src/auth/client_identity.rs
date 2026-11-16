//! The client identity layer of the internal listener (ADR-0082).
//!
//! [`ClientIdentity`] wraps the internal router outside [`super::BearerAuth`]. It verifies
//! [`CLIENT_HEADER`](super::client_verifier::CLIENT_HEADER) first, so a refused caller gets `UNAUTHENTICATED` with
//! [`super::client_verifier::REFUSED_MESSAGE`] and its bearer token or session is never looked up.
//! A verified caller's [`ClientSubject`] rides the request as an extension. The public listener
//! is built without this layer and ignores [`CLIENT_HEADER`](super::client_verifier::CLIENT_HEADER).

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use hyper::header::HeaderMap;
use tonic::body::Body;
use tonic::codegen::http::{Request, Response};
use tonic::transport::server::TcpConnectInfo;
use tower::{Layer, Service};

use super::client_verifier::{ClientVerifier, Clock, KeySource, Refusal};
use crate::config::ClientSubject;

/// Future of [`VerifyClient::verify_headers`].
pub type VerifyFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ClientSubject, Refusal>> + Send + 'a>>;

/// Checks the [`CLIENT_HEADER`](super::client_verifier::CLIENT_HEADER) of a request. [`ClientVerifier`] in production.
pub trait VerifyClient: Send + Sync {
    /// Verifies the single [`CLIENT_HEADER`](super::client_verifier::CLIENT_HEADER) in `headers`.
    fn verify_headers<'a>(&'a self, headers: &'a HeaderMap) -> VerifyFuture<'a>;
}

impl<S, C> VerifyClient for ClientVerifier<S, C>
where
    S: KeySource,
    C: Clock,
{
    fn verify_headers<'a>(&'a self, headers: &'a HeaderMap) -> VerifyFuture<'a> {
        Box::pin(self.verify(headers))
    }
}

/// Requires a verified [`CLIENT_HEADER`](super::client_verifier::CLIENT_HEADER) before the request reaches the layers inside it.
#[derive(Clone)]
pub struct ClientIdentity {
    verifier: Arc<dyn VerifyClient>,
}

impl std::fmt::Debug for ClientIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientIdentity").finish_non_exhaustive()
    }
}

impl ClientIdentity {
    /// A layer that checks every request with `verifier`.
    pub fn new(verifier: impl VerifyClient + 'static) -> Self {
        Self {
            verifier: Arc::new(verifier),
        }
    }
}

impl<S> Layer<S> for ClientIdentity {
    type Service = ClientIdentityService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ClientIdentityService {
            inner,
            verifier: Arc::clone(&self.verifier),
        }
    }
}

/// The service [`ClientIdentity`] wraps around the bearer and session check.
#[derive(Clone)]
pub struct ClientIdentityService<S> {
    inner: S,
    verifier: Arc<dyn VerifyClient>,
}

impl<S> std::fmt::Debug for ClientIdentityService<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientIdentityService")
            .finish_non_exhaustive()
    }
}

type IdentityFuture = Pin<Box<dyn Future<Output = Result<Response<Body>, Infallible>> + Send>>;

impl<S, B> Service<Request<B>> for ClientIdentityService<S>
where
    S: Service<Request<B>, Response = Response<Body>, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = IdentityFuture;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        let verifier = Arc::clone(&self.verifier);
        let spare = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, spare);
        Box::pin(async move {
            match verifier.verify_headers(request.headers()).await {
                Ok(subject) => {
                    request.extensions_mut().insert(subject);
                    inner.call(request).await
                }
                Err(refusal) => {
                    let peer = request
                        .extensions()
                        .get::<TcpConnectInfo>()
                        .and_then(TcpConnectInfo::remote_addr);
                    tracing::warn!(?peer, reason = refusal.reason(), "rejected internal client");
                    Ok(refusal.status().into_http())
                }
            }
        })
    }
}
