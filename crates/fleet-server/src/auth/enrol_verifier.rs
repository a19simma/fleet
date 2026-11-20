//! Verifies the projected `ServiceAccount` token a Managed Box presents to the enrolment
//! listener (ADR-0089) and returns the pod it is bound to.
//!
//! [`EnrolVerifier::verify`] runs the shared [`TokenVerifier`] checks with audience
//! [`ENROL_AUDIENCE`], then requires: exactly one audience, `sub` equal to [`ENROL_SUBJECT`],
//! and a `kubernetes.io` claim that names a pod, whose namespace is [`ENROL_NAMESPACE`] and
//! whose `ServiceAccount` is [`ENROL_SERVICE_ACCOUNT`]. A token without a pod claim is refused.
//! Nothing but the validated pod name and UID leaves this module: the owner of the box comes
//! from the database, not from the token.

use std::sync::Arc;

use hyper::header::HeaderMap;
use serde::Deserialize;

use super::client_verifier::{Clock, KeySource, Refusal, TokenVerifier};
use crate::managed_box::{PodName, PodUid};

/// The `aud` an enrolment token must carry, alone.
pub const ENROL_AUDIENCE: &str = "fleet-server-enrol";

/// The only `sub` an enrolment token may carry.
pub const ENROL_SUBJECT: &str = "system:serviceaccount:fleet-boxes:fleet-box";

/// The only namespace an enrolment token may be bound to.
pub const ENROL_NAMESPACE: &str = "fleet-boxes";

/// The only `ServiceAccount` name an enrolment token may be bound to.
pub const ENROL_SERVICE_ACCOUNT: &str = "fleet-box";

/// The pod an enrolment token is bound to, validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPod {
    /// `kubernetes.io.pod.name`.
    pub name: PodName,
    /// `kubernetes.io.pod.uid`.
    pub uid: PodUid,
}

#[derive(Deserialize)]
struct Named {
    name: Option<String>,
    uid: Option<String>,
}

#[derive(Deserialize)]
struct KubernetesClaim {
    namespace: Option<String>,
    pod: Option<Named>,
    serviceaccount: Option<Named>,
}

/// Checks enrolment tokens against the keys of a shared [`TokenVerifier`].
pub struct EnrolVerifier<S, C> {
    core: Arc<TokenVerifier<S, C>>,
}

impl<S: KeySource, C: Clock> EnrolVerifier<S, C> {
    /// A verifier over `core`, which the internal listener may share.
    pub const fn new(core: Arc<TokenVerifier<S, C>>) -> Self {
        Self { core }
    }

    /// Verifies the single `x-fleet-client` header in `headers` and returns the bound pod.
    ///
    /// # Errors
    ///
    /// Returns the [`Refusal`]; map it with [`Refusal::status`].
    pub async fn verify(&self, headers: &HeaderMap) -> Result<BoundPod, Refusal> {
        let verified = self.core.verify_headers(headers, ENROL_AUDIENCE).await?;
        bound_pod(&verified)
    }

    /// Verifies one raw token value.
    ///
    /// # Errors
    ///
    /// Returns the [`Refusal`].
    pub async fn verify_token(&self, raw: &[u8]) -> Result<BoundPod, Refusal> {
        let verified = self.core.verify_raw(raw, ENROL_AUDIENCE).await?;
        bound_pod(&verified)
    }
}

fn bound_pod(verified: &super::client_verifier::Verified) -> Result<BoundPod, Refusal> {
    if verified.sub != ENROL_SUBJECT {
        return Err(Refusal::Subject);
    }
    if verified.audiences != 1 {
        return Err(Refusal::Audience);
    }
    let claim: KubernetesClaim = verified
        .kubernetes
        .clone()
        .ok_or(Refusal::PodClaim)
        .and_then(|value| serde_json::from_value(value).map_err(|_| Refusal::PodClaim))?;
    let pod = claim.pod.ok_or(Refusal::PodClaim)?;
    let name = pod
        .name
        .as_deref()
        .and_then(|raw| PodName::new(raw).ok())
        .ok_or(Refusal::PodClaim)?;
    let uid = pod
        .uid
        .as_deref()
        .and_then(|raw| PodUid::new(raw).ok())
        .ok_or(Refusal::PodClaim)?;
    let account = claim
        .serviceaccount
        .and_then(|account| account.name)
        .ok_or(Refusal::Workload)?;
    if claim.namespace.as_deref() != Some(ENROL_NAMESPACE) || account != ENROL_SERVICE_ACCOUNT {
        return Err(Refusal::Workload);
    }
    Ok(BoundPod { name, uid })
}
