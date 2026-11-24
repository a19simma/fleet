//! Managed Box provisioning: the typed config, the pure pod and PVC builders and the
//! [`BoxPlatform`] seam over the Kubernetes API (ADR-0088, ADR-0091).

pub mod config;
pub mod lifecycle;
pub mod manager;
pub mod platform;
pub mod spec;

pub use config::{
    BoxesConfig, BoxesSettings, ConfigError, ImageRef, LifecycleConfig, ScratchAccessMode,
};
pub use manager::{
    BOX_SLOTS, BOXES_LOCK_KEY, BoxControl, BoxManager, BoxManagerError, RECONCILE_INTERVAL,
    ReconcileReport, START_BOUND_SECS, run_reconciler,
};
#[cfg(any(test, feature = "test-support"))]
pub use platform::FakePlatform;
pub use platform::{
    BoxPlatform, CreatedPod, KubePlatform, MAX_LISTED_PODS, PlatformError, PodInfo, PodList,
    PodPhase, PvcState, VolumeKind,
};
pub use spec::{BoxId, BoxSpec, ManagedBoxName, OwnerId, SpecError};
