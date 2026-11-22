//! [`BoxPlatform`] over a `kube::Client`.
//!
//! Every call runs under a timeout. API errors map to [`PlatformError`] by status code only: 409
//! is `AlreadyExists`, 403 whose message says `exceeded quota` is `QuotaExceeded`, 401 and
//! other 403 are `Unauthorized`, 408 and 429 are `Unavailable`, other 4xx are `Rejected`, 5xx
//! and transport failures are `Unavailable`, an unparseable success body is `InvalidResponse`.
//! A labelled pod that does not parse as a box pod is skipped and counted in a warning, so one
//! foreign pod cannot stop the reconcile pass.
//!
//! `kube` does not cap response sizes. Inferred, not part of the design: the namespace holds at
//! most a few dozen objects behind a `limit` of [`MAX_LISTED_PODS`], so an unbounded body needs a
//! hostile API server, which the cluster CA already excludes.

use std::future::Future;
use std::time::Duration;

use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod};
use kube::api::{DeleteParams, ListParams, PostParams};
use kube::{Api, Client};

use super::{BoxPlatform, CreatedPod, MAX_LISTED_PODS, PlatformError, PodInfo, PodList, PodPhase};
use crate::boxes::config::BoxesConfig;
use crate::boxes::spec::{self, BoxSpec, LABEL_MANAGED_BOX, ManagedBoxName, OwnerId};

/// Field manager sent with every create.
pub const FIELD_MANAGER: &str = "fleet-server";

/// Default timeout of one API call.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

const QUOTA_MARKER: &str = "exceeded quota";

enum Failure {
    Timeout,
    Kube(kube::Error),
}

impl Failure {
    fn status(&self) -> Option<u16> {
        match self {
            Self::Kube(kube::Error::Api(response)) => Some(response.code),
            _ => None,
        }
    }

    fn into_error(self) -> PlatformError {
        match self {
            Self::Timeout => PlatformError::Timeout,
            Self::Kube(kube::Error::SerdeError(_)) => PlatformError::InvalidResponse,
            Self::Kube(kube::Error::Api(response)) => match response.code {
                409 => PlatformError::AlreadyExists,
                403 if response.message.contains(QUOTA_MARKER) => PlatformError::QuotaExceeded,
                401 | 403 => PlatformError::Unauthorized,
                408 | 429 => PlatformError::Unavailable,
                400..=499 => PlatformError::Rejected,
                _ => PlatformError::Unavailable,
            },
            Self::Kube(_) => PlatformError::Unavailable,
        }
    }
}

/// Talks to the API server of the cluster the `client` points at.
#[derive(Clone)]
pub struct KubePlatform {
    client: Client,
    config: BoxesConfig,
    timeout: Duration,
}

impl std::fmt::Debug for KubePlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KubePlatform")
            .field("namespace", &self.config.namespace())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl KubePlatform {
    /// A platform with [`DEFAULT_TIMEOUT`].
    pub const fn new(client: Client, config: BoxesConfig) -> Self {
        Self {
            client,
            config,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Replaces the per-call timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn pods(&self) -> Api<Pod> {
        Api::namespaced(self.client.clone(), self.config.namespace())
    }

    fn pvcs(&self) -> Api<PersistentVolumeClaim> {
        Api::namespaced(self.client.clone(), self.config.namespace())
    }

    async fn call<T>(
        &self,
        call: impl Future<Output = Result<T, kube::Error>>,
    ) -> Result<T, Failure> {
        tokio::time::timeout(self.timeout, call).await.map_or_else(
            |_| Err(Failure::Timeout),
            |result| result.map_err(Failure::Kube),
        )
    }

    fn post_params() -> PostParams {
        PostParams {
            field_manager: Some(FIELD_MANAGER.to_owned()),
            ..PostParams::default()
        }
    }
}

fn gone_is_ok<T>(result: Result<T, Failure>) -> Result<(), PlatformError> {
    match result {
        Ok(_) => Ok(()),
        Err(failure) if failure.status() == Some(404) => Ok(()),
        Err(failure) => Err(failure.into_error()),
    }
}

fn pod_info(pod: Pod) -> Result<PodInfo, PlatformError> {
    let name = pod.metadata.name.ok_or(PlatformError::InvalidResponse)?;
    let uid = pod.metadata.uid.ok_or(PlatformError::InvalidResponse)?;
    let label = pod
        .metadata
        .labels
        .and_then(|mut labels| labels.remove(LABEL_MANAGED_BOX))
        .ok_or(PlatformError::InvalidResponse)?;
    let box_name = ManagedBoxName::new(&label).map_err(|_| PlatformError::InvalidResponse)?;
    let phase = PodPhase::parse(pod.status.and_then(|s| s.phase).as_deref());
    Ok(PodInfo {
        name,
        uid,
        phase,
        box_name,
    })
}

impl BoxPlatform for KubePlatform {
    async fn ensure_home_pvc(&self, spec: &BoxSpec) -> Result<(), PlatformError> {
        let pvc = spec::home_pvc(spec, &self.config);
        match self
            .call(self.pvcs().create(&Self::post_params(), &pvc))
            .await
        {
            Ok(_) => Ok(()),
            Err(failure) if failure.status() == Some(409) => Ok(()),
            Err(failure) => Err(failure.into_error()),
        }
    }

    async fn create_pod(&self, spec: &BoxSpec) -> Result<CreatedPod, PlatformError> {
        let pod = spec::pod(spec, &self.config);
        let created = self
            .call(self.pods().create(&Self::post_params(), &pod))
            .await
            .map_err(Failure::into_error)?;
        let name = created
            .metadata
            .name
            .ok_or(PlatformError::InvalidResponse)?;
        let uid = created.metadata.uid.ok_or(PlatformError::InvalidResponse)?;
        Ok(CreatedPod { name, uid })
    }

    async fn delete_pod(&self, name: &ManagedBoxName) -> Result<(), PlatformError> {
        gone_is_ok(
            self.call(self.pods().delete(name.as_str(), &DeleteParams::default()))
                .await,
        )
    }

    async fn delete_home_pvc(&self, owner: OwnerId) -> Result<(), PlatformError> {
        gone_is_ok(
            self.call(
                self.pvcs()
                    .delete(&owner.home_pvc_name(), &DeleteParams::default()),
            )
            .await,
        )
    }

    async fn list_pods(&self) -> Result<PodList, PlatformError> {
        let params = ListParams::default()
            .labels(LABEL_MANAGED_BOX)
            .limit(MAX_LISTED_PODS);
        let list = self
            .call(self.pods().list(&params))
            .await
            .map_err(Failure::into_error)?;
        let continues = list
            .metadata
            .continue_
            .as_deref()
            .is_some_and(|t| !t.is_empty());
        if continues || list.items.len() > MAX_LISTED_PODS as usize {
            return Err(PlatformError::TooManyPods);
        }
        let mut skipped = 0_u32;
        let pods: Vec<PodInfo> = list
            .items
            .into_iter()
            .filter_map(|pod| {
                pod_info(pod)
                    .inspect_err(|_| skipped = skipped.saturating_add(1))
                    .ok()
            })
            .collect();
        if skipped > 0 {
            tracing::warn!(skipped, "labelled pods skipped: not a valid box pod");
        }
        Ok(PodList { pods, skipped })
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Request, Response};
    use kube::client::Body;
    use tower_test::mock;

    use super::*;
    use crate::boxes::config::BoxesSettings;

    const IMAGE: &str = "registry.example/fleet/fleet-box@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn debug_hides_the_client() {
        let (service, _handle) = mock::pair::<Request<Body>, Response<Body>>();
        let client = Client::new(service, "fleet-boxes");
        let config = BoxesConfig::new(BoxesSettings::defaults(IMAGE)).unwrap_or_else(|err| {
            unreachable!("default settings are valid: {err}");
        });
        let shown = format!("{:?}", KubePlatform::new(client, config));
        assert!(shown.contains("fleet-boxes"));
        assert!(!shown.contains("Client"));
    }
}
