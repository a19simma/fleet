//! The enrolment listener's service (ADR-0089): `EnrolBox` and nothing else.
//!
//! [`EnrolHandler`] verifies the projected token in `x-fleet-client` with
//! [`EnrolVerifier`], then calls [`Users::enrol_box`] for the bound pod. [`enrol_router`] adds
//! only [`EnrolServiceServer`], so every other RPC path answers `UNIMPLEMENTED` on this port.
//!
//! A global budget of [`ENROL_RATE_LIMIT`] requests per [`ENROL_RATE_WINDOW`] answers the rest
//! `RESOURCE_EXHAUSTED` with [`ENROL_RATE_LIMITED_MESSAGE`]. A refusal at the identity check
//! writes no audit row, since any host that reaches the port can cause one: it bumps a counter
//! and logs one line per 64. Refusals after the identity check keep their `box_enrol_audit` row.
//!
//! Every refusal is `UNAUTHENTICATED` with [`ENROL_REFUSED_MESSAGE`]. No status or log line
//! carries the projected token, the presented box token, the pod name or the pod UID.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fleet_core::box_token::is_token;
use fleet_proto::v1::enrol_service_server::{EnrolService, EnrolServiceServer};
use fleet_proto::v1::{EnrolBoxRequest, EnrolBoxResponse};
use tonic::transport::server::{Router, TcpIncoming};
use tonic::{Request, Response, Status};

use crate::auth::client_verifier::{Clock, KeySource};
use crate::auth::enrol_verifier::EnrolVerifier;
use crate::cred::users::{EnrolError, EnrolReason, EnrolTtl, Users};

/// The only message a refused enrolment sees.
pub const ENROL_REFUSED_MESSAGE: &str = "enrolment refused";

/// Longest accepted `box_token`, in bytes. A box token is far shorter; anything longer is
/// refused before any lookup.
pub const MAX_PRESENTED_TOKEN_BYTES: usize = 256;

/// Largest request message the enrolment service decodes, in bytes.
pub const MAX_ENROL_MESSAGE_BYTES: usize = 1024;

/// `RESOURCE_EXHAUSTED` text when the listener's global request budget is spent.
pub const ENROL_RATE_LIMITED_MESSAGE: &str = "enrolment rate limited";

/// Requests the listener accepts per [`ENROL_RATE_WINDOW`], all callers together. Ten box pods
/// renew about once an hour, so the budget is far above real load.
pub const ENROL_RATE_LIMIT: u32 = 120;

/// The window of [`ENROL_RATE_LIMIT`].
pub const ENROL_RATE_WINDOW: Duration = Duration::from_secs(60);

/// One log line per this many identity refusals.
const IDENTITY_LOG_EVERY: u64 = 64;

#[derive(Debug)]
struct Budget {
    max: u32,
    window: Duration,
    state: Mutex<(Instant, u32)>,
}

impl Budget {
    fn new(max: u32, window: Duration) -> Self {
        Self {
            max,
            window,
            state: Mutex::new((Instant::now(), 0)),
        }
    }

    fn take(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.0.elapsed() >= self.window {
            *state = (Instant::now(), 0);
        }
        if state.1 >= self.max {
            return false;
        }
        state.1 += 1;
        true
    }
}

/// Serves `EnrolBox` for one verifier and one user store.
pub struct EnrolHandler<S, C> {
    users: Users,
    verifier: Arc<EnrolVerifier<S, C>>,
    ttl: EnrolTtl,
    budget: Arc<Budget>,
    identity_refused: Arc<AtomicU64>,
}

impl<S, C> Clone for EnrolHandler<S, C> {
    fn clone(&self) -> Self {
        Self {
            users: self.users.clone(),
            verifier: Arc::clone(&self.verifier),
            ttl: self.ttl,
            budget: Arc::clone(&self.budget),
            identity_refused: Arc::clone(&self.identity_refused),
        }
    }
}

impl<S, C> EnrolHandler<S, C> {
    /// The same handler with another request budget per window.
    #[must_use]
    pub fn with_rate_limit(mut self, max: u32, window: Duration) -> Self {
        self.budget = Arc::new(Budget::new(max, window));
        self
    }

    /// How many requests this server process refused at the identity check.
    pub fn identity_refusals(&self) -> u64 {
        self.identity_refused.load(Ordering::Relaxed)
    }

    /// A handler that issues tokens living `ttl`.
    pub fn new(users: Users, verifier: Arc<EnrolVerifier<S, C>>, ttl: EnrolTtl) -> Self {
        Self {
            users,
            verifier,
            ttl,
            budget: Arc::new(Budget::new(ENROL_RATE_LIMIT, ENROL_RATE_WINDOW)),
            identity_refused: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl<S, C> EnrolHandler<S, C>
where
    S: Send + Sync,
    C: Send + Sync,
{
    async fn refuse(&self, reason: EnrolReason) -> Status {
        if let Err(err) = self.users.audit_enrol_refusal(reason).await {
            tracing::error!(%err, "enrol audit write failed");
        }
        Status::unauthenticated(ENROL_REFUSED_MESSAGE)
    }
}

#[tonic::async_trait]
impl<S, C> EnrolService for EnrolHandler<S, C>
where
    S: KeySource + 'static,
    C: Clock + 'static,
{
    async fn enrol_box(
        &self,
        request: Request<EnrolBoxRequest>,
    ) -> Result<Response<EnrolBoxResponse>, Status> {
        if !self.budget.take() {
            return Err(Status::resource_exhausted(ENROL_RATE_LIMITED_MESSAGE));
        }
        let headers = request.metadata().clone().into_headers();
        let pod = match self.verifier.verify(&headers).await {
            Ok(pod) => pod,
            Err(refusal) => {
                let seen = self.identity_refused.fetch_add(1, Ordering::Relaxed);
                if seen.is_multiple_of(IDENTITY_LOG_EVERY) {
                    tracing::warn!(
                        reason = refusal.reason(),
                        refused_total = seen + 1,
                        "enrolment identity refused"
                    );
                }
                return Err(Status::unauthenticated(ENROL_REFUSED_MESSAGE));
            }
        };
        let presented = request.into_inner().box_token;
        let presented = match presented.as_deref() {
            None => None,
            Some(raw) if raw.len() > MAX_PRESENTED_TOKEN_BYTES || !is_token(raw) => {
                return Err(self.refuse(EnrolReason::BoxTokenInvalid).await);
            }
            Some(raw) => Some(raw.as_bytes()),
        };
        match self
            .users
            .enrol_box(&pod.name, &pod.uid, presented, self.ttl)
            .await
        {
            Ok(enrolled) => {
                let box_token = String::from_utf8(enrolled.token.token.expose().to_vec())
                    .map_err(|_| Status::internal("token encoding"))?;
                tracing::info!(
                    managed_box = enrolled.box_name.as_str(),
                    renewal = enrolled.renewal,
                    "box enrolled"
                );
                Ok(Response::new(EnrolBoxResponse {
                    box_name: enrolled.box_name.as_str().to_owned(),
                    box_token,
                    expires_at_unix: enrolled.expires_at_unix,
                }))
            }
            Err(EnrolError::Refused(reason)) => {
                tracing::warn!(reason = reason.code(), "enrolment refused");
                Err(Status::unauthenticated(ENROL_REFUSED_MESSAGE))
            }
            Err(EnrolError::Db(err)) => {
                tracing::error!(%err, "enrolment failed");
                Err(Status::internal("enrolment failed"))
            }
        }
    }
}

/// The gRPC router of the enrolment listener: [`EnrolServiceServer`] and no other service.
pub fn enrol_router<S, C>(handler: EnrolHandler<S, C>) -> Router
where
    S: KeySource + 'static,
    C: Clock + 'static,
{
    super::server().add_service(
        EnrolServiceServer::new(handler).max_decoding_message_size(MAX_ENROL_MESSAGE_BYTES),
    )
}

/// Serves [`enrol_router`] until `shutdown` resolves.
///
/// # Errors
///
/// Returns the transport error that stopped the server.
pub async fn serve_enrol<S, C>(
    handler: EnrolHandler<S, C>,
    incoming: TcpIncoming,
    shutdown: impl Future<Output = ()>,
) -> Result<(), tonic::transport::Error>
where
    S: KeySource + 'static,
    C: Clock + 'static,
{
    enrol_router(handler)
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await
}
