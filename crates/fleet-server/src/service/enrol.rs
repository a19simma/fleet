//! The enrolment listener's service (ADR-0089): `EnrolBox` and nothing else.
//!
//! [`EnrolHandler`] verifies the projected token in `x-fleet-client` with
//! [`EnrolVerifier`], then calls [`Users::enrol_box`] for the bound pod. [`enrol_router`] adds
//! only [`EnrolServiceServer`], so every other RPC path answers `UNIMPLEMENTED` on this port.
//!
//! Every refusal is `UNAUTHENTICATED` with [`ENROL_REFUSED_MESSAGE`]. No status or log line
//! carries the projected token, the presented box token, the pod name or the pod UID.

use std::sync::Arc;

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

/// Serves `EnrolBox` for one verifier and one user store.
pub struct EnrolHandler<S, C> {
    users: Users,
    verifier: Arc<EnrolVerifier<S, C>>,
    ttl: EnrolTtl,
}

impl<S, C> Clone for EnrolHandler<S, C> {
    fn clone(&self) -> Self {
        Self {
            users: self.users.clone(),
            verifier: Arc::clone(&self.verifier),
            ttl: self.ttl,
        }
    }
}

impl<S, C> EnrolHandler<S, C> {
    /// A handler that issues tokens living `ttl`.
    pub const fn new(users: Users, verifier: Arc<EnrolVerifier<S, C>>, ttl: EnrolTtl) -> Self {
        Self {
            users,
            verifier,
            ttl,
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
        let headers = request.metadata().clone().into_headers();
        let pod = match self.verifier.verify(&headers).await {
            Ok(pod) => pod,
            Err(refusal) => {
                tracing::warn!(reason = refusal.reason(), "enrolment identity refused");
                return Err(self.refuse(EnrolReason::Identity).await);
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
