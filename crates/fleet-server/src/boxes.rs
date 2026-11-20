//! Managed Box provisioning: the typed config, the pure pod and PVC builders and the
//! [`BoxPlatform`] seam over the Kubernetes API (ADR-0088, ADR-0091).

pub mod config;
pub mod platform;
pub mod spec;

pub use config::{BoxesConfig, BoxesSettings, ConfigError, ImageRef};
#[cfg(any(test, feature = "test-support"))]
pub use platform::FakePlatform;
pub use platform::{
    BoxPlatform, CreatedPod, KubePlatform, MAX_LISTED_PODS, PlatformError, PodInfo, PodPhase,
};
pub use spec::{BoxSpec, ManagedBoxName, OwnerId, SpecError};
