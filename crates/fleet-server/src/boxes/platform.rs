//! The [`BoxPlatform`] seam between the box reconciler and Kubernetes.
//!
//! [`KubePlatform`] speaks to the API server through a `kube::Client`. `FakePlatform`, behind
//! `cfg(test)` and the `test-support` feature, models the same contract in memory for the other
//! modules' tests.
//!
//! [`PlatformError`] holds fixed reason strings only. No Kubernetes message text and no caller
//! value reaches its `Display`.

use std::future::Future;

use super::config::ImageRef;
use super::spec::{BoxId, BoxSpec, ManagedBoxName};

#[cfg(any(test, feature = "test-support"))]
pub mod fake;
pub mod kube_platform;

#[cfg(any(test, feature = "test-support"))]
pub use fake::FakePlatform;
pub use kube_platform::KubePlatform;

/// Most box pods one [`BoxPlatform::list_pods`] call returns. A longer list is refused.
pub const MAX_LISTED_PODS: u32 = 100;

/// Why a platform call failed. Carries no cluster text and no caller value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlatformError {
    /// The object exists already (HTTP 409).
    AlreadyExists,
    /// The API server refused the credentials or the Role (HTTP 401 or 403, not a quota refusal).
    Unauthorized,
    /// The API server rejected the request or an admission policy refused the object.
    Rejected,
    /// A connection, transport or server (5xx) failure.
    Unavailable,
    /// The call did not finish within the platform's timeout.
    Timeout,
    /// The API server answered with a body that is not the expected object.
    InvalidResponse,
    /// More than [`MAX_LISTED_PODS`] box pods exist, or the list continues.
    TooManyPods,
    /// The namespace `ResourceQuota` refused the object (HTTP 403 `exceeded quota`).
    QuotaExceeded,
}

impl PlatformError {
    /// A fixed reason for logs and tests.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::AlreadyExists => "platform object already exists",
            Self::Unauthorized => "platform refused the credentials",
            Self::Rejected => "platform rejected the request",
            Self::Unavailable => "platform unavailable",
            Self::Timeout => "platform call timed out",
            Self::InvalidResponse => "platform response invalid",
            Self::TooManyPods => "platform lists too many box pods",
            Self::QuotaExceeded => "platform quota exceeded",
        }
    }
}

impl std::fmt::Display for PlatformError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for PlatformError {}

/// A pod the platform accepted: its name and the UID the server records at create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedPod {
    /// Pod name, equal to the box name.
    pub name: String,
    /// Pod UID assigned by the API server.
    pub uid: String,
}

/// The pod lifecycle phase the API server reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodPhase {
    /// Accepted, not yet running: unscheduled, pulling or starting.
    Pending,
    /// Bound to a node with the container started.
    Running,
    /// The container ended with success.
    Succeeded,
    /// The container ended with failure.
    Failed,
    /// No phase, or one this build does not know.
    Unknown,
}

impl PodPhase {
    /// Whether the pod ended: it runs no container and the quota no longer counts it.
    pub const fn is_over(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }

    /// Maps the API server's phase string.
    pub fn parse(phase: Option<&str>) -> Self {
        match phase {
            Some("Pending") => Self::Pending,
            Some("Running") => Self::Running,
            Some("Succeeded") => Self::Succeeded,
            Some("Failed") => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

/// One listed box pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodInfo {
    /// Pod name.
    pub name: String,
    /// Pod UID.
    pub uid: String,
    /// Lifecycle phase.
    pub phase: PodPhase,
    /// Value of the `fleet.dev/managed-box` label, validated as a box name.
    pub box_name: ManagedBoxName,
    /// Image of the box container from the pod spec, when the pod has one.
    pub image: Option<String>,
}

impl PodInfo {
    /// Whether the pod runs another image than `configured`. Only the `sha256:` digest is
    /// compared, so a webhook that rewrites the repository does not count. A pod with no image
    /// or no digest counts as drifted: the box cannot be shown to run the configured image.
    pub fn drifted_from(&self, configured: &ImageRef) -> bool {
        self.image
            .as_deref()
            .and_then(|image| image.split_once('@'))
            .is_none_or(|(_, digest)| digest != configured.digest())
    }
}

/// The pods one [`BoxPlatform::list_pods`] call returned and how many labelled pods it could not
/// read. Derefs to the readable pods.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PodList {
    /// The readable box pods.
    pub pods: Vec<PodInfo>,
    /// Labelled pods that were not a valid box pod. Their rows must not be judged gone.
    pub skipped: u32,
}

impl std::ops::Deref for PodList {
    type Target = [PodInfo];

    fn deref(&self) -> &[PodInfo] {
        &self.pods
    }
}

/// Which per-box claim [`BoxPlatform::get_pvc_state`] asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKind {
    /// The persistent home, `home-<box id>`.
    Home,
    /// The persistent scratch, `scratch-<box id>`.
    Scratch,
}

/// What a per-box claim looks like to the reconciler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PvcState {
    /// No claim, or one that is `Terminating`: it is going and must not be reused.
    Absent,
    /// The claim exists and waits for a volume or a first consumer.
    Pending,
    /// The claim is bound to a volume.
    Bound,
    /// The claim lost its volume or has an unknown phase.
    Lost,
}

/// What the reconciler needs from the cluster. Implemented by [`KubePlatform`] and `FakePlatform`.
pub trait BoxPlatform: Send + Sync {
    /// Creates the box's home PVC. An existing PVC is success.
    fn ensure_home_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send;

    /// Creates the box pod. An existing pod of that name is [`PlatformError::AlreadyExists`].
    fn create_pod(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<CreatedPod, PlatformError>> + Send;

    /// Deletes the box pod. A missing pod is success.
    fn delete_pod(
        &self,
        name: &ManagedBoxName,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send;

    /// Deletes the box's home PVC. A missing PVC is success.
    fn delete_home_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send;

    /// Creates the box's scratch PVC (`scratch-<box id>`). An existing PVC is success.
    fn ensure_scratch_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send;

    /// Deletes the box's scratch PVC and its volume. The bound PV's reclaim policy is patched
    /// to `Delete` first, then the claim is deleted, so the volume goes with it and does not
    /// linger `Released`. A missing or `Terminating` PVC is success.
    fn delete_scratch_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send;

    /// The state of one per-box claim. A `Terminating` claim reads as [`PvcState::Absent`].
    fn get_pvc_state(
        &self,
        box_id: BoxId,
        kind: VolumeKind,
    ) -> impl Future<Output = Result<PvcState, PlatformError>> + Send;

    /// Lists pods that carry the `fleet.dev/managed-box` label, at most [`MAX_LISTED_PODS`].
    fn list_pods(&self) -> impl Future<Output = Result<PodList, PlatformError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_strings_map() {
        assert_eq!(PodPhase::parse(Some("Pending")), PodPhase::Pending);
        assert_eq!(PodPhase::parse(Some("Running")), PodPhase::Running);
        assert_eq!(PodPhase::parse(Some("Succeeded")), PodPhase::Succeeded);
        assert_eq!(PodPhase::parse(Some("Failed")), PodPhase::Failed);
        assert_eq!(PodPhase::parse(Some("running")), PodPhase::Unknown);
        assert_eq!(PodPhase::parse(Some("")), PodPhase::Unknown);
        assert_eq!(PodPhase::parse(None), PodPhase::Unknown);
    }

    #[test]
    fn only_a_differing_digest_is_drift() {
        let hex = |c: char| c.to_string().repeat(64);
        let configured = ImageRef::new(&format!("registry.example.org/box@sha256:{}", hex('a')))
            .unwrap_or_else(|err| unreachable!("fixture is valid: {err}"));
        let pod = |image: Option<String>| PodInfo {
            name: "p".to_owned(),
            uid: "u".to_owned(),
            phase: PodPhase::Running,
            box_name: ManagedBoxName::new("sbx-1")
                .unwrap_or_else(|err| unreachable!("fixture is valid: {err}")),
            image,
        };
        let on = |image: String| pod(Some(image)).drifted_from(&configured);
        assert!(on(format!("registry.example.org/box@sha256:{}", hex('b'))));
        assert!(!on(format!("registry.example.org/box@sha256:{}", hex('a'))));
        assert!(!on(format!("mirror.example.net/other@sha256:{}", hex('a'))));
        assert!(on("registry.example.org/box:latest".to_owned()));
        assert!(pod(None).drifted_from(&configured));
    }

    #[test]
    fn error_reasons_are_fixed_and_distinct() {
        let all = [
            PlatformError::AlreadyExists,
            PlatformError::Unauthorized,
            PlatformError::Rejected,
            PlatformError::Unavailable,
            PlatformError::Timeout,
            PlatformError::InvalidResponse,
            PlatformError::TooManyPods,
            PlatformError::QuotaExceeded,
        ];
        let reasons: std::collections::BTreeSet<&str> = all.iter().map(|e| e.reason()).collect();
        assert_eq!(reasons.len(), all.len());
        for e in all {
            assert_eq!(e.to_string(), e.reason());
        }
    }
}
