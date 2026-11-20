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
    use serde_json::{Value, json};
    use tokio::task::JoinHandle;
    use tower_test::mock;

    use super::*;
    use crate::boxes::config::BoxesSettings;

    const IMAGE: &str = "registry.example/fleet/fleet-box@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    type Handle = mock::Handle<Request<Body>, Response<Body>>;

    #[derive(Debug)]
    struct Seen {
        method: String,
        uri: String,
        body: Vec<u8>,
    }

    impl Seen {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap_or(Value::Null)
        }
    }

    fn respond(status: u16, body: &[u8]) -> Response<Body> {
        let mut response = Response::new(Body::from(body.to_vec()));
        *response.status_mut() = axum::http::StatusCode::from_u16(status).unwrap_or_default();
        response
    }

    fn status_body(code: u16, reason: &str) -> Vec<u8> {
        json!({
            "apiVersion": "v1", "kind": "Status", "status": "Failure",
            "message": "secret cluster text for sbx-9 and home-77", "reason": reason, "code": code,
        })
        .to_string()
        .into_bytes()
    }

    fn serve(mut handle: Handle, replies: Vec<Response<Body>>) -> JoinHandle<Vec<Seen>> {
        tokio::spawn(async move {
            let mut seen = Vec::new();
            for reply in replies {
                let Some((request, send)) = handle.next_request().await else {
                    break;
                };
                let method = request.method().to_string();
                let uri = request.uri().to_string();
                let body = request
                    .into_body()
                    .collect_bytes()
                    .await
                    .map(|b| b.to_vec())
                    .unwrap_or_default();
                seen.push(Seen { method, uri, body });
                send.send_response(reply);
            }
            seen
        })
    }

    fn config() -> BoxesConfig {
        match BoxesConfig::new(BoxesSettings::defaults(IMAGE)) {
            Ok(config) => config,
            Err(err) => unreachable!("default settings are valid: {err}"),
        }
    }

    fn fixture() -> (KubePlatform, Handle) {
        let (service, handle) = mock::pair::<Request<Body>, Response<Body>>();
        let client = Client::new(service, "fleet-boxes");
        (KubePlatform::new(client, config()), handle)
    }

    fn box_spec() -> BoxSpec {
        match BoxSpec::new("sbx-7", 42) {
            Ok(spec) => spec,
            Err(err) => unreachable!("fixture is valid: {err}"),
        }
    }

    fn name() -> ManagedBoxName {
        match ManagedBoxName::new("sbx-7") {
            Ok(name) => name,
            Err(err) => unreachable!("fixture is valid: {err}"),
        }
    }

    fn owner() -> OwnerId {
        match OwnerId::new(42) {
            Ok(owner) => owner,
            Err(err) => unreachable!("fixture is valid: {err}"),
        }
    }

    fn created_pod(uid: Option<&str>) -> Vec<u8> {
        let mut metadata = json!({"name": "sbx-7", "namespace": "fleet-boxes"});
        if let Some(uid) = uid {
            metadata["uid"] = json!(uid);
        }
        json!({"apiVersion": "v1", "kind": "Pod", "metadata": metadata})
            .to_string()
            .into_bytes()
    }

    fn listed(items: &[Value], continue_token: Option<&str>) -> Vec<u8> {
        let mut metadata = json!({"resourceVersion": "1"});
        if let Some(token) = continue_token {
            metadata["continue"] = json!(token);
        }
        json!({"apiVersion": "v1", "kind": "PodList", "metadata": metadata, "items": items})
            .to_string()
            .into_bytes()
    }

    fn item(name: &str, uid: Option<&str>, label: Option<&str>, phase: Option<&str>) -> Value {
        let mut metadata = json!({"name": name});
        if let Some(uid) = uid {
            metadata["uid"] = json!(uid);
        }
        if let Some(label) = label {
            metadata["labels"] = json!({LABEL_MANAGED_BOX: label});
        }
        let mut pod = json!({"metadata": metadata});
        if let Some(phase) = phase {
            pod["status"] = json!({"phase": phase});
        }
        pod
    }

    #[tokio::test]
    async fn create_pod_posts_the_built_pod_and_returns_name_and_uid() {
        let (platform, handle) = fixture();
        let server = serve(handle, vec![respond(201, &created_pod(Some("uid-1")))]);
        let created = platform.create_pod(&box_spec()).await;
        assert_eq!(
            created,
            Ok(CreatedPod {
                name: "sbx-7".into(),
                uid: "uid-1".into()
            })
        );
        let seen = server.await.unwrap_or_default();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, "POST");
        assert!(
            seen[0]
                .uri
                .starts_with("/api/v1/namespaces/fleet-boxes/pods?"),
            "{}",
            seen[0].uri
        );
        assert!(
            seen[0].uri.contains("fieldManager=fleet-server"),
            "{}",
            seen[0].uri
        );
        let body = seen[0].json();
        assert_eq!(body["kind"], "Pod");
        assert_eq!(body["metadata"]["name"], "sbx-7");
        assert_eq!(body["spec"]["runtimeClassName"], "kata-qemu");
        assert_eq!(body["spec"]["containers"][0]["image"], IMAGE);
    }

    #[tokio::test]
    async fn create_pod_conflict_is_already_exists() {
        let (platform, handle) = fixture();
        let _server = serve(
            handle,
            vec![respond(409, &status_body(409, "AlreadyExists"))],
        );
        assert_eq!(
            platform.create_pod(&box_spec()).await,
            Err(PlatformError::AlreadyExists)
        );
    }

    #[tokio::test]
    async fn create_pod_without_uid_is_invalid() {
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(201, &created_pod(None))]);
        assert_eq!(
            platform.create_pod(&box_spec()).await,
            Err(PlatformError::InvalidResponse)
        );
    }

    #[tokio::test]
    async fn error_statuses_map_by_code_only() {
        let table = [
            (400, PlatformError::Rejected),
            (401, PlatformError::Unauthorized),
            (403, PlatformError::Unauthorized),
            (404, PlatformError::Rejected),
            (409, PlatformError::AlreadyExists),
            (422, PlatformError::Rejected),
            (408, PlatformError::Unavailable),
            (429, PlatformError::Unavailable),
            (500, PlatformError::Unavailable),
            (503, PlatformError::Unavailable),
        ];
        for (code, want) in table {
            let (platform, handle) = fixture();
            let _server = serve(handle, vec![respond(code, &status_body(code, "Whatever"))]);
            let got = platform.create_pod(&box_spec()).await;
            assert_eq!(got, Err(want), "{code}");
            let shown = got.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(
                !shown.contains("sbx-9") && !shown.contains("home-77") && !shown.contains("secret"),
                "{shown}"
            );
        }
    }

    #[tokio::test]
    async fn a_quota_refusal_is_not_an_auth_failure() {
        let (platform, handle) = fixture();
        let body = json!({
            "apiVersion": "v1", "kind": "Status", "status": "Failure", "reason": "Forbidden",
            "message": "pods \"sbx-9\" is forbidden: exceeded quota: pods, limited: pods=10",
            "code": 403,
        })
        .to_string()
        .into_bytes();
        let _server = serve(handle, vec![respond(403, &body)]);
        let got = platform.create_pod(&box_spec()).await;
        assert_eq!(got, Err(PlatformError::QuotaExceeded));
        assert!(
            !got.err()
                .map(|e| e.to_string())
                .unwrap_or_default()
                .contains("sbx-9")
        );
    }

    #[tokio::test]
    async fn non_json_error_bodies_still_map_by_status() {
        for (code, want) in [
            (409, PlatformError::AlreadyExists),
            (500, PlatformError::Unavailable),
            (403, PlatformError::Unauthorized),
        ] {
            let (platform, handle) = fixture();
            let _server = serve(handle, vec![respond(code, b"<html>not json sbx-9</html>")]);
            assert_eq!(platform.create_pod(&box_spec()).await, Err(want), "{code}");
        }
    }

    #[tokio::test]
    async fn success_with_a_non_json_body_is_invalid() {
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(201, b"not json")]);
        assert_eq!(
            platform.create_pod(&box_spec()).await,
            Err(PlatformError::InvalidResponse)
        );
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(200, b"")]);
        assert_eq!(
            platform.list_pods().await,
            Err(PlatformError::InvalidResponse)
        );
    }

    #[tokio::test]
    async fn a_closed_service_is_unavailable() {
        let (platform, handle) = fixture();
        drop(handle);
        assert_eq!(
            platform.create_pod(&box_spec()).await,
            Err(PlatformError::Unavailable)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_server_times_out() {
        let (platform, mut handle) = fixture();
        let platform = platform.with_timeout(Duration::from_secs(5));
        let hold = tokio::spawn(async move {
            let request = handle.next_request().await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
            drop(request);
        });
        assert_eq!(
            platform.create_pod(&box_spec()).await,
            Err(PlatformError::Timeout)
        );
        hold.abort();
    }

    #[tokio::test]
    async fn ensure_home_pvc_posts_the_owner_pvc() {
        let (platform, handle) = fixture();
        let reply = json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": "home-42"}});
        let server = serve(handle, vec![respond(201, reply.to_string().as_bytes())]);
        assert_eq!(platform.ensure_home_pvc(&box_spec()).await, Ok(()));
        let seen = server.await.unwrap_or_default();
        assert_eq!(seen[0].method, "POST");
        assert!(
            seen[0]
                .uri
                .starts_with("/api/v1/namespaces/fleet-boxes/persistentvolumeclaims?"),
            "{}",
            seen[0].uri
        );
        let body = seen[0].json();
        assert_eq!(body["metadata"]["name"], "home-42");
        assert_eq!(body["spec"]["accessModes"][0], "ReadWriteOncePod");
        assert_eq!(body["spec"]["volumeMode"], "Filesystem");
        assert_eq!(body["spec"]["resources"]["requests"]["storage"], "2Gi");
    }

    #[tokio::test]
    async fn ensure_home_pvc_treats_conflict_as_success_and_surfaces_the_rest() {
        let (platform, handle) = fixture();
        let _server = serve(
            handle,
            vec![respond(409, &status_body(409, "AlreadyExists"))],
        );
        assert_eq!(platform.ensure_home_pvc(&box_spec()).await, Ok(()));
        for (code, want) in [
            (403, PlatformError::Unauthorized),
            (500, PlatformError::Unavailable),
            (422, PlatformError::Rejected),
        ] {
            let (platform, handle) = fixture();
            let _server = serve(handle, vec![respond(code, &status_body(code, "x"))]);
            assert_eq!(
                platform.ensure_home_pvc(&box_spec()).await,
                Err(want),
                "{code}"
            );
        }
    }

    #[tokio::test]
    async fn delete_pod_issues_a_delete_and_treats_404_as_success() {
        let (platform, handle) = fixture();
        let status = json!({"apiVersion": "v1", "kind": "Status", "status": "Success"}).to_string();
        let server = serve(handle, vec![respond(200, status.as_bytes())]);
        assert_eq!(platform.delete_pod(&name()).await, Ok(()));
        let seen = server.await.unwrap_or_default();
        assert_eq!(seen[0].method, "DELETE");
        assert_eq!(
            seen[0].uri.trim_end_matches('?'),
            "/api/v1/namespaces/fleet-boxes/pods/sbx-7"
        );
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(404, &status_body(404, "NotFound"))]);
        assert_eq!(platform.delete_pod(&name()).await, Ok(()));
    }

    #[tokio::test]
    async fn delete_pod_surfaces_other_errors() {
        for (code, want) in [
            (403, PlatformError::Unauthorized),
            (500, PlatformError::Unavailable),
            (409, PlatformError::AlreadyExists),
        ] {
            let (platform, handle) = fixture();
            let _server = serve(handle, vec![respond(code, &status_body(code, "x"))]);
            assert_eq!(platform.delete_pod(&name()).await, Err(want), "{code}");
        }
    }

    #[tokio::test]
    async fn delete_home_pvc_targets_the_owner_pvc_and_treats_404_as_success() {
        let (platform, handle) = fixture();
        let status = json!({"apiVersion": "v1", "kind": "Status", "status": "Success"}).to_string();
        let server = serve(handle, vec![respond(200, status.as_bytes())]);
        assert_eq!(platform.delete_home_pvc(owner()).await, Ok(()));
        let seen = server.await.unwrap_or_default();
        assert_eq!(seen[0].method, "DELETE");
        assert_eq!(
            seen[0].uri.trim_end_matches('?'),
            "/api/v1/namespaces/fleet-boxes/persistentvolumeclaims/home-42"
        );
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(404, &status_body(404, "NotFound"))]);
        assert_eq!(platform.delete_home_pvc(owner()).await, Ok(()));
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(500, &status_body(500, "x"))]);
        assert_eq!(
            platform.delete_home_pvc(owner()).await,
            Err(PlatformError::Unavailable)
        );
    }

    #[tokio::test]
    async fn delete_times_out_instead_of_reporting_gone() {
        let (platform, mut handle) = fixture();
        let platform = platform.with_timeout(Duration::from_millis(50));
        let hold = tokio::spawn(async move {
            let request = handle.next_request().await;
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(request);
        });
        let outcome =
            tokio::time::timeout(Duration::from_secs(30), platform.delete_pod(&name())).await;
        assert_eq!(outcome, Ok(Err(PlatformError::Timeout)));
        hold.abort();
    }

    #[tokio::test]
    async fn list_pods_selects_by_label_with_a_limit_and_maps_items() {
        let (platform, handle) = fixture();
        let items = vec![
            item("sbx-1", Some("u1"), Some("sbx-1"), Some("Pending")),
            item("sbx-2", Some("u2"), Some("sbx-2"), Some("Running")),
            item("sbx-3", Some("u3"), Some("sbx-3"), Some("Failed")),
            item("sbx-4", Some("u4"), Some("sbx-4"), Some("Succeeded")),
            item("sbx-5", Some("u5"), Some("sbx-5"), None),
            item("sbx-6", Some("u6"), Some("sbx-6"), Some("Bogus")),
        ];
        let server = serve(handle, vec![respond(200, &listed(&items, None))]);
        let pods = platform.list_pods().await.unwrap_or_default();
        let seen = server.await.unwrap_or_default();
        assert_eq!(seen[0].method, "GET");
        assert!(
            seen[0]
                .uri
                .starts_with("/api/v1/namespaces/fleet-boxes/pods?"),
            "{}",
            seen[0].uri
        );
        assert!(
            seen[0]
                .uri
                .contains("labelSelector=fleet.dev%2Fmanaged-box"),
            "{}",
            seen[0].uri
        );
        assert!(seen[0].uri.contains("limit=100"), "{}", seen[0].uri);
        let phases: Vec<PodPhase> = pods.iter().map(|p| p.phase).collect();
        assert_eq!(
            phases,
            [
                PodPhase::Pending,
                PodPhase::Running,
                PodPhase::Failed,
                PodPhase::Succeeded,
                PodPhase::Unknown,
                PodPhase::Unknown
            ]
        );
        assert_eq!(pods[1].name, "sbx-2");
        assert_eq!(pods[1].uid, "u2");
        assert_eq!(pods[1].box_name.as_str(), "sbx-2");
    }

    #[tokio::test]
    async fn list_pods_refuses_a_continued_or_oversized_list() {
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(200, &listed(&[], Some("next")))]);
        assert_eq!(platform.list_pods().await, Err(PlatformError::TooManyPods));
        let many: Vec<Value> = (0..=MAX_LISTED_PODS)
            .map(|i| {
                item(
                    &format!("sbx-{i}"),
                    Some("u"),
                    Some(&format!("sbx-{i}")),
                    Some("Running"),
                )
            })
            .collect();
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(200, &listed(&many, None))]);
        assert_eq!(platform.list_pods().await, Err(PlatformError::TooManyPods));
        let exact: Vec<Value> = (0..MAX_LISTED_PODS)
            .map(|i| {
                item(
                    &format!("sbx-{i}"),
                    Some("u"),
                    Some(&format!("sbx-{i}")),
                    Some("Running"),
                )
            })
            .collect();
        let (platform, handle) = fixture();
        let _server = serve(handle, vec![respond(200, &listed(&exact, Some("")))]);
        assert_eq!(
            platform.list_pods().await.map(|p| p.len()),
            Ok(MAX_LISTED_PODS as usize)
        );
    }

    #[tokio::test]
    async fn list_pods_skips_a_malformed_item_and_keeps_the_rest() {
        let bad = [
            item("sbx-1", None, Some("sbx-1"), Some("Running")),
            item("sbx-1", Some("u"), None, Some("Running")),
            item("sbx-1", Some("u"), Some("not-a-box"), Some("Running")),
            item("sbx-1", Some("u"), Some("sbx-1\n"), Some("Running")),
            json!({"metadata": {"uid": "u", "labels": {LABEL_MANAGED_BOX: "sbx-1"}}}),
        ];
        for pod in bad {
            let good = item("sbx-2", Some("u2"), Some("sbx-2"), Some("Running"));
            let (platform, handle) = fixture();
            let _server = serve(
                handle,
                vec![respond(200, &listed(&[pod.clone(), good], None))],
            );
            let names: Vec<String> = platform
                .list_pods()
                .await
                .unwrap_or_default()
                .iter()
                .map(|p| p.name.clone())
                .collect();
            assert_eq!(names, ["sbx-2"], "{pod}");
        }
    }

    #[tokio::test]
    async fn list_pods_maps_errors() {
        for (code, want) in [
            (403, PlatformError::Unauthorized),
            (500, PlatformError::Unavailable),
        ] {
            let (platform, handle) = fixture();
            let _server = serve(handle, vec![respond(code, &status_body(code, "x"))]);
            assert_eq!(platform.list_pods().await, Err(want), "{code}");
        }
    }

    #[tokio::test]
    async fn debug_hides_the_client() {
        let (platform, _handle) = fixture();
        let shown = format!("{platform:?}");
        assert!(shown.contains("fleet-boxes"));
        assert!(!shown.contains("Client"));
    }
}
