//! The enrolment listener's service (ADR-0089): `EnrolBox` and nothing else.
//!
//! [`EnrolHandler`] verifies the projected token in `x-fleet-client` with
//! [`EnrolVerifier`], then calls [`Users::enrol_box`] for the bound pod. [`enrol_router`] adds
//! only [`EnrolServiceServer`], so every other RPC path answers `UNIMPLEMENTED` on this port.
//!
//! The identity check runs first. A verified request is charged to its pod UID's budget of
//! [`ENROL_POD_RATE_LIMIT`] requests per [`ENROL_RATE_WINDOW`]; a request that fails the check
//! is charged to a global bucket of [`ENROL_ANON_RATE_LIMIT`] per window. Either bucket, once
//! spent, answers `RESOURCE_EXHAUSTED` with [`ENROL_RATE_LIMITED_MESSAGE`], and a flood of bad
//! tokens never blocks a verified pod. A refusal at the identity check writes no audit row,
//! since any host that reaches the port can cause one: it bumps a counter and logs one line per
//! 64. Refusals after the identity check keep their `box_enrol_audit` row.
//!
//! Every refusal is `UNAUTHENTICATED` with [`ENROL_REFUSED_MESSAGE`]. A refusal that no retry
//! changes also carries its [`EnrolRefusal`] marker, see [`EnrolReason::refusal`]; the identity
//! refusals and an unrecorded pod carry none. No status or log line carries the projected token, the presented box token, the pod name or the pod UID.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fleet_core::box_token::is_token;
use fleet_proto::EnrolRefusal;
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

/// Requests one verified pod may send per [`ENROL_RATE_WINDOW`]. A pod renews about once an
/// hour, so the budget is far above real load.
pub const ENROL_POD_RATE_LIMIT: u32 = 12;

/// Requests that fail the identity check the listener answers per [`ENROL_RATE_WINDOW`], all
/// callers together.
pub const ENROL_ANON_RATE_LIMIT: u32 = 60;

/// The window of [`ENROL_POD_RATE_LIMIT`] and [`ENROL_ANON_RATE_LIMIT`].
pub const ENROL_RATE_WINDOW: Duration = Duration::from_secs(60);

/// One log line per this many identity refusals.
const IDENTITY_LOG_EVERY: u64 = 64;

#[derive(Debug)]
struct PodBudgets {
    max: u32,
    window: Duration,
    state: Mutex<(Instant, HashMap<String, u32>)>,
}

impl PodBudgets {
    fn new(max: u32, window: Duration) -> Self {
        Self {
            max,
            window,
            state: Mutex::new((Instant::now(), HashMap::new())),
        }
    }

    fn take(&self, uid: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.0.elapsed() >= self.window {
            *state = (Instant::now(), HashMap::new());
        }
        if state.1.get(uid).copied().unwrap_or(0) >= self.max {
            return false;
        }
        *state.1.entry(uid.to_owned()).or_insert(0) += 1;
        true
    }
}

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
    pod_budgets: Arc<PodBudgets>,
    anon_budget: Arc<Budget>,
    identity_refused: Arc<AtomicU64>,
}

impl<S, C> Clone for EnrolHandler<S, C> {
    fn clone(&self) -> Self {
        Self {
            users: self.users.clone(),
            verifier: Arc::clone(&self.verifier),
            ttl: self.ttl,
            pod_budgets: Arc::clone(&self.pod_budgets),
            anon_budget: Arc::clone(&self.anon_budget),
            identity_refused: Arc::clone(&self.identity_refused),
        }
    }
}

impl<S, C> EnrolHandler<S, C> {
    /// The same handler with another per-pod and anonymous request budget per window.
    #[must_use]
    pub fn with_rate_limits(mut self, pod_max: u32, anon_max: u32, window: Duration) -> Self {
        self.pod_budgets = Arc::new(PodBudgets::new(pod_max, window));
        self.anon_budget = Arc::new(Budget::new(anon_max, window));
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
            pod_budgets: Arc::new(PodBudgets::new(ENROL_POD_RATE_LIMIT, ENROL_RATE_WINDOW)),
            anon_budget: Arc::new(Budget::new(ENROL_ANON_RATE_LIMIT, ENROL_RATE_WINDOW)),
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
        refused_status(reason)
    }
}

fn refused_status(reason: EnrolReason) -> Status {
    reason.refusal().map_or_else(
        || Status::unauthenticated(ENROL_REFUSED_MESSAGE),
        |marker: EnrolRefusal| marker.status(ENROL_REFUSED_MESSAGE),
    )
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
                if !self.anon_budget.take() {
                    return Err(Status::resource_exhausted(ENROL_RATE_LIMITED_MESSAGE));
                }
                return Err(Status::unauthenticated(ENROL_REFUSED_MESSAGE));
            }
        };
        if !self.pod_budgets.take(pod.uid.as_str()) {
            return Err(Status::resource_exhausted(ENROL_RATE_LIMITED_MESSAGE));
        }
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
                Err(refused_status(reason))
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
