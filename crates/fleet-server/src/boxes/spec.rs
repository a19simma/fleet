//! Pure builders from a [`BoxSpec`] and a [`BoxesConfig`] to the box [`Pod`] and the per-owner
//! home [`PersistentVolumeClaim`] (ADR-0088, ADR-0091, ADR-0092).
//!
//! Nothing here touches the cluster. The pod holds no Secret volume and no `host*` field. The
//! guest enrols with the projected `ServiceAccount` token mounted at the config's token path.
//!
//! Volumes:
//!
//! - `run` and `tmp`: memory-backed `emptyDir`, as the static box has.
//! - `box-enrol`: the projected token, read-only.
//! - `docker-data`: a generic ephemeral volume with `volumeMode: Block`, so its PVC is created
//!   with the pod and deleted with it. The guest sees it at `/dev/docker-data`, where
//!   `docker-data.sh` in the box image expects it.
//! - `home`: the owner's persistent PVC, mounted at the config's home path.
//!
//! Inferred, not part of the design: a `ReadWriteOncePod` filesystem PV is served to the Kata
//! guest over virtio-fs and Kata honours the access mode. Unverified on the cluster: the static
//! box mounts only block volumes and secrets, so no filesystem PV has run under Kata here yet.
//! Also unverified: the box image has no user home directory at the default home path.

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;

use k8s_openapi::api::core::v1::{
    Container, EmptyDirVolumeSource, EphemeralVolumeSource, LocalObjectReference,
    PersistentVolumeClaim, PersistentVolumeClaimSpec, PersistentVolumeClaimTemplate,
    PersistentVolumeClaimVolumeSource, Pod, PodSpec, ProjectedVolumeSource, ResourceRequirements,
    SecurityContext, ServiceAccountTokenProjection, Toleration, Volume, VolumeDevice, VolumeMount,
    VolumeProjection, VolumeResourceRequirements,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use sha2::{Digest, Sha256};

use super::config::BoxesConfig;

/// Label on every box pod and its owner-scoped objects; the value is the box name.
pub const LABEL_MANAGED_BOX: &str = "fleet.dev/managed-box";

/// Label that carries the owner digest, never an email or a raw user id.
pub const LABEL_OWNER: &str = "fleet.dev/owner";

/// Label and taint key of the sandbox node.
pub const SANDBOX_KEY: &str = "fleet.dev/sandbox";

/// Bytes of the owner digest kept in [`LABEL_OWNER`]; the label is twice this many hex digits.
pub const OWNER_DIGEST_BYTES: usize = 16;

/// Most digits in the numeric part of a box name.
pub const MAX_NAME_DIGITS: usize = 19;

/// Name of the memory-backed `/run` volume.
pub const VOLUME_RUN: &str = "run";

/// Name of the memory-backed `/tmp` volume.
pub const VOLUME_TMP: &str = "tmp";

/// Name of the projected enrolment token volume.
pub const VOLUME_ENROL: &str = "box-enrol";

/// Name of the ephemeral scratch block volume.
pub const VOLUME_SCRATCH: &str = "docker-data";

/// Name of the persistent home volume.
pub const VOLUME_HOME: &str = "home";

/// Device path of the scratch volume in the guest, the path `docker-data.sh` formats.
pub const SCRATCH_DEVICE_PATH: &str = "/dev/docker-data";

/// The box container name.
pub const CONTAINER_NAME: &str = "box";

/// Init command of the box image.
pub const BOX_COMMAND: &str = "/sbin/init";

/// The one box size, the single seam for future resource tiers (ADR-0088).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxSize {
    /// CPU request and limit.
    pub cpu: &'static str,
    /// Memory request and limit.
    pub memory: &'static str,
}

/// 1 CPU and 2Gi, which Kata doubles into a 2 vCPU and 4 GB guest.
pub const BOX_SIZE: BoxSize = BoxSize {
    cpu: "1",
    memory: "2Gi",
};

/// Why a [`BoxSpec`] input was refused. Carries no input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SpecError {
    /// The box name is not `sbx-` followed by 1 to [`MAX_NAME_DIGITS`] ASCII digits.
    InvalidBoxName,
    /// The owner id is not positive.
    InvalidOwner,
}

impl SpecError {
    /// A fixed reason for logs and tests.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::InvalidBoxName => "box name invalid",
            Self::InvalidOwner => "box owner invalid",
        }
    }
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for SpecError {}

/// A validated Managed Box name: `sbx-` and 1 to [`MAX_NAME_DIGITS`] ASCII digits.
///
/// Local until `fleet_core::BoxName` accepts the `sbx-` class.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ManagedBoxName(String);

impl ManagedBoxName {
    const PREFIX: &'static str = "sbx-";

    /// Validates and wraps a box name.
    ///
    /// # Errors
    ///
    /// Returns [`SpecError::InvalidBoxName`] for anything but `sbx-<digits>`.
    pub fn new(raw: &str) -> Result<Self, SpecError> {
        match raw.strip_prefix(Self::PREFIX) {
            Some(digits)
                if (1..=MAX_NAME_DIGITS).contains(&digits.len())
                    && digits.bytes().all(|b| b.is_ascii_digit()) =>
            {
                Ok(Self(raw.to_owned()))
            }
            _ => Err(SpecError::InvalidBoxName),
        }
    }

    /// The name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ManagedBoxName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A validated box owner: a positive user id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OwnerId(i64);

impl OwnerId {
    /// Validates and wraps an owner id.
    ///
    /// # Errors
    ///
    /// Returns [`SpecError::InvalidOwner`] for zero and negative ids.
    pub const fn new(id: i64) -> Result<Self, SpecError> {
        if id > 0 {
            Ok(Self(id))
        } else {
            Err(SpecError::InvalidOwner)
        }
    }

    /// The raw id.
    pub const fn get(self) -> i64 {
        self.0
    }

    /// Name of the owner's home PVC: `home-<id>`.
    pub fn home_pvc_name(self) -> String {
        format!("home-{}", self.0)
    }

    /// Value of [`LABEL_OWNER`]: hex of the first [`OWNER_DIGEST_BYTES`] bytes of the SHA-256 of
    /// the big-endian id.
    pub fn label_value(self) -> String {
        let digest = Sha256::digest(self.0.to_be_bytes());
        digest
            .iter()
            .take(OWNER_DIGEST_BYTES)
            .fold(String::new(), |mut out, byte| {
                let _ = write!(out, "{byte:02x}");
                out
            })
    }
}

/// What the builders need to know about one box: its name and its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxSpec {
    box_name: ManagedBoxName,
    owner: OwnerId,
}

impl BoxSpec {
    /// Validates a box name and an owner id.
    ///
    /// # Errors
    ///
    /// Returns a [`SpecError`] for a name outside `sbx-<digits>` or an owner id below 1.
    pub fn new(box_name: &str, owner_id: i64) -> Result<Self, SpecError> {
        Ok(Self {
            box_name: ManagedBoxName::new(box_name)?,
            owner: OwnerId::new(owner_id)?,
        })
    }

    /// The box name, also the pod name.
    pub const fn box_name(&self) -> &ManagedBoxName {
        &self.box_name
    }

    /// The owner.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }
}

fn quantities(cpu: &str, memory: &str) -> BTreeMap<String, Quantity> {
    BTreeMap::from([
        ("cpu".to_owned(), Quantity(cpu.to_owned())),
        ("memory".to_owned(), Quantity(memory.to_owned())),
    ])
}

fn storage(size: &str) -> VolumeResourceRequirements {
    VolumeResourceRequirements {
        requests: Some(BTreeMap::from([(
            "storage".to_owned(),
            Quantity(size.to_owned()),
        )])),
        ..VolumeResourceRequirements::default()
    }
}

fn memory_dir(name: &str) -> Volume {
    Volume {
        name: name.to_owned(),
        empty_dir: Some(EmptyDirVolumeSource {
            medium: Some("Memory".to_owned()),
            size_limit: None,
        }),
        ..Volume::default()
    }
}

fn mount(name: &str, path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.to_owned(),
        mount_path: path.to_owned(),
        read_only: read_only.then_some(true),
        ..VolumeMount::default()
    }
}

/// The box pod for `spec`.
#[expect(clippy::too_many_lines, reason = "one flat table of cases")]
pub fn pod(spec: &BoxSpec, config: &BoxesConfig) -> Pod {
    let name = spec.box_name().as_str();
    let size = BOX_SIZE;
    let labels = BTreeMap::from([
        (LABEL_MANAGED_BOX.to_owned(), name.to_owned()),
        (LABEL_OWNER.to_owned(), spec.owner().label_value()),
    ]);
    let enrol = Volume {
        name: VOLUME_ENROL.to_owned(),
        projected: Some(ProjectedVolumeSource {
            default_mode: Some(0o444),
            sources: Some(vec![VolumeProjection {
                service_account_token: Some(ServiceAccountTokenProjection {
                    audience: Some(config.enrol_audience().to_owned()),
                    expiration_seconds: Some(config.token_expiration_seconds()),
                    path: config.token_file().to_owned(),
                }),
                ..VolumeProjection::default()
            }]),
        }),
        ..Volume::default()
    };
    let scratch = Volume {
        name: VOLUME_SCRATCH.to_owned(),
        ephemeral: Some(EphemeralVolumeSource {
            volume_claim_template: Some(PersistentVolumeClaimTemplate {
                metadata: Some(ObjectMeta {
                    labels: Some(labels.clone()),
                    ..ObjectMeta::default()
                }),
                spec: PersistentVolumeClaimSpec {
                    access_modes: Some(vec!["ReadWriteOnce".to_owned()]),
                    storage_class_name: Some(config.scratch_storage_class().to_owned()),
                    volume_mode: Some("Block".to_owned()),
                    resources: Some(storage(config.scratch_size())),
                    ..PersistentVolumeClaimSpec::default()
                },
            }),
        }),
        ..Volume::default()
    };
    let home = Volume {
        name: VOLUME_HOME.to_owned(),
        persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
            claim_name: spec.owner().home_pvc_name(),
            read_only: None,
        }),
        ..Volume::default()
    };
    let container = Container {
        name: CONTAINER_NAME.to_owned(),
        image: Some(config.image().as_str().to_owned()),
        command: Some(vec![BOX_COMMAND.to_owned()]),
        security_context: Some(SecurityContext {
            privileged: Some(true),
            ..SecurityContext::default()
        }),
        resources: Some(ResourceRequirements {
            requests: Some(quantities(size.cpu, size.memory)),
            limits: Some(quantities(size.cpu, size.memory)),
            ..ResourceRequirements::default()
        }),
        volume_mounts: Some(vec![
            mount(VOLUME_RUN, "/run", false),
            mount(VOLUME_TMP, "/tmp", false),
            mount(VOLUME_ENROL, config.token_dir(), true),
            mount(VOLUME_HOME, config.home_mount_path(), false),
        ]),
        volume_devices: Some(vec![VolumeDevice {
            name: VOLUME_SCRATCH.to_owned(),
            device_path: SCRATCH_DEVICE_PATH.to_owned(),
        }]),
        ..Container::default()
    };
    Pod {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(config.namespace().to_owned()),
            labels: Some(labels),
            ..ObjectMeta::default()
        },
        spec: Some(PodSpec {
            runtime_class_name: Some(config.runtime_class().to_owned()),
            restart_policy: Some("Never".to_owned()),
            service_account_name: Some(config.service_account().to_owned()),
            automount_service_account_token: Some(false),
            termination_grace_period_seconds: Some(config.termination_grace_seconds()),
            node_selector: Some(BTreeMap::from([(
                SANDBOX_KEY.to_owned(),
                "true".to_owned(),
            )])),
            tolerations: Some(vec![Toleration {
                key: Some(SANDBOX_KEY.to_owned()),
                operator: Some("Equal".to_owned()),
                value: Some("true".to_owned()),
                effect: Some("NoSchedule".to_owned()),
                toleration_seconds: None,
            }]),
            image_pull_secrets: Some(vec![LocalObjectReference {
                name: config.image_pull_secret().to_owned(),
            }]),
            containers: vec![container],
            volumes: Some(vec![
                memory_dir(VOLUME_RUN),
                memory_dir(VOLUME_TMP),
                enrol,
                scratch,
                home,
            ]),
            ..PodSpec::default()
        }),
        status: None,
    }
}

/// The owner's persistent home PVC: `home-<id>`, `ReadWriteOncePod`, `Filesystem`.
pub fn home_pvc(spec: &BoxSpec, config: &BoxesConfig) -> PersistentVolumeClaim {
    PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(spec.owner().home_pvc_name()),
            namespace: Some(config.namespace().to_owned()),
            labels: Some(BTreeMap::from([(
                LABEL_OWNER.to_owned(),
                spec.owner().label_value(),
            )])),
            ..ObjectMeta::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOncePod".to_owned()]),
            storage_class_name: Some(config.home_storage_class().to_owned()),
            volume_mode: Some("Filesystem".to_owned()),
            resources: Some(storage(config.home_size())),
            ..PersistentVolumeClaimSpec::default()
        }),
        status: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boxes::config::BoxesSettings;

    const IMAGE: &str = "registry.example/fleet/fleet-box@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn some<T>(value: Option<T>) -> T {
        let Some(value) = value else {
            unreachable!("fixture field is set")
        };
        value
    }

    fn config() -> BoxesConfig {
        match BoxesConfig::new(BoxesSettings::defaults(IMAGE)) {
            Ok(config) => config,
            Err(err) => unreachable!("default settings are valid: {err}"),
        }
    }

    fn box_spec() -> BoxSpec {
        match BoxSpec::new("sbx-7", 42) {
            Ok(spec) => spec,
            Err(err) => unreachable!("fixture is valid: {err}"),
        }
    }

    fn the_pod() -> Pod {
        pod(&box_spec(), &config())
    }

    fn pod_spec() -> PodSpec {
        some(the_pod().spec)
    }

    fn volume(name: &str) -> Volume {
        some(
            pod_spec()
                .volumes
                .into_iter()
                .flatten()
                .find(|v| v.name == name),
        )
    }

    fn container() -> Container {
        some(pod_spec().containers.into_iter().next())
    }

    fn mount_of(name: &str) -> VolumeMount {
        some(
            container()
                .volume_mounts
                .into_iter()
                .flatten()
                .find(|m| m.name == name),
        )
    }

    #[test]
    fn names_follow_the_sbx_class() {
        for ok in ["sbx-0", "sbx-7", "sbx-1234567890123456789"] {
            assert!(ManagedBoxName::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "sbx-",
            concat!("bo", "x-7"),
            "sbx7",
            "SBX-7",
            "sbx-7a",
            "sbx--7",
            "sbx-+7",
            " sbx-7",
            "sbx-7 ",
            "sbx-7\n",
            "sbx-7\r\n",
            "sbx-7\u{2028}",
            "sbx-\u{661}",
            "sbx-7/../x",
            "sbx-12345678901234567890",
            "sbx-7.x",
            "a/sbx-7",
        ] {
            assert_eq!(
                ManagedBoxName::new(bad).err(),
                Some(SpecError::InvalidBoxName),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn owner_must_be_positive() {
        assert_eq!(OwnerId::new(0).err(), Some(SpecError::InvalidOwner));
        assert_eq!(OwnerId::new(-1).err(), Some(SpecError::InvalidOwner));
        assert_eq!(OwnerId::new(i64::MIN).err(), Some(SpecError::InvalidOwner));
        assert_eq!(OwnerId::new(1).map(OwnerId::get), Ok(1));
        assert_eq!(
            BoxSpec::new("sbx-1", 0).err(),
            Some(SpecError::InvalidOwner)
        );
        assert_eq!(
            BoxSpec::new("nope", 1).err(),
            Some(SpecError::InvalidBoxName)
        );
    }

    #[test]
    fn owner_label_is_a_truncated_digest() {
        assert_eq!(
            some(OwnerId::new(1).ok()).label_value(),
            "cd2662154e6d76b2b2b92e70c0cac3cc"
        );
        assert_eq!(
            some(OwnerId::new(42).ok()).label_value(),
            "a6bb133cb1e3638ad7b8a3ff0539668e"
        );
        assert_eq!(some(OwnerId::new(42).ok()).label_value().len(), 32);
    }

    #[test]
    fn metadata_name_namespace_and_labels() {
        let pod = the_pod();
        assert_eq!(pod.metadata.name.as_deref(), Some("sbx-7"));
        assert_eq!(pod.metadata.namespace.as_deref(), Some("fleet-boxes"));
        let labels = some(pod.metadata.labels);
        assert_eq!(labels.len(), 2);
        assert_eq!(
            labels.get(LABEL_MANAGED_BOX).map(String::as_str),
            Some("sbx-7")
        );
        assert_eq!(
            labels.get(LABEL_OWNER).map(String::as_str),
            Some("a6bb133cb1e3638ad7b8a3ff0539668e")
        );
    }

    #[test]
    fn labels_never_carry_the_raw_owner_id() {
        let labels = some(the_pod().metadata.labels);
        assert!(labels.values().all(|v| v != "42"));
    }

    #[test]
    fn runtime_restart_and_account_fields() {
        let spec = pod_spec();
        assert_eq!(spec.runtime_class_name.as_deref(), Some("kata-qemu"));
        assert_eq!(spec.restart_policy.as_deref(), Some("Never"));
        assert_eq!(spec.service_account_name.as_deref(), Some("fleet-box"));
        assert_eq!(spec.automount_service_account_token, Some(false));
        assert_eq!(spec.termination_grace_period_seconds, Some(60));
    }

    #[test]
    fn scheduling_fields() {
        let spec = pod_spec();
        let selector = some(spec.node_selector);
        assert_eq!(selector.len(), 1);
        assert_eq!(
            selector.get("fleet.dev/sandbox").map(String::as_str),
            Some("true")
        );
        let tolerations = some(spec.tolerations);
        assert_eq!(tolerations.len(), 1);
        let t = &tolerations[0];
        assert_eq!(t.key.as_deref(), Some("fleet.dev/sandbox"));
        assert_eq!(t.operator.as_deref(), Some("Equal"));
        assert_eq!(t.value.as_deref(), Some("true"));
        assert_eq!(t.effect.as_deref(), Some("NoSchedule"));
        assert_eq!(t.toleration_seconds, None);
    }

    #[test]
    fn pull_secret_is_a_name_only() {
        let secrets = some(pod_spec().image_pull_secrets);
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets[0].name, "harbor-registry");
    }

    #[test]
    fn container_image_command_and_privilege() {
        let c = container();
        assert_eq!(c.name, "box");
        assert_eq!(c.image.as_deref(), Some(IMAGE));
        assert_eq!(c.command, Some(vec!["/sbin/init".to_owned()]));
        assert_eq!(some(c.security_context).privileged, Some(true));
    }

    #[test]
    fn resources_are_one_cpu_and_two_gi_with_requests_equal_limits() {
        let r = some(container().resources);
        let want = quantities("1", "2Gi");
        assert_eq!(r.requests, Some(want.clone()));
        assert_eq!(r.limits, Some(want));
    }

    #[test]
    fn enrol_token_is_projected_audience_bound_and_read_only() {
        let v = volume(VOLUME_ENROL);
        let sources = some(some(v.projected).sources);
        assert_eq!(sources.len(), 1);
        let token = some(sources[0].service_account_token.clone());
        assert_eq!(token.audience.as_deref(), Some("fleet-server-enrol"));
        assert_eq!(token.expiration_seconds, Some(600));
        assert_eq!(token.path, "token");
        let m = mount_of(VOLUME_ENROL);
        assert_eq!(m.mount_path, "/run/box-enrol");
        assert_eq!(m.read_only, Some(true));
    }

    #[test]
    fn run_and_tmp_are_memory_dirs() {
        for (name, path) in [(VOLUME_RUN, "/run"), (VOLUME_TMP, "/tmp")] {
            let dir = some(volume(name).empty_dir);
            assert_eq!(dir.medium.as_deref(), Some("Memory"));
            assert_eq!(dir.size_limit, None);
            let m = mount_of(name);
            assert_eq!(m.mount_path, path);
            assert_eq!(m.read_only, None);
        }
    }

    #[test]
    fn run_is_mounted_before_the_enrol_directory_beneath_it() {
        let names: Vec<String> = some(container().volume_mounts)
            .into_iter()
            .map(|m| m.name)
            .collect();
        let run = some(names.iter().position(|n| n == VOLUME_RUN));
        let enrol = some(names.iter().position(|n| n == VOLUME_ENROL));
        assert!(run < enrol);
    }

    #[test]
    fn scratch_is_an_ephemeral_block_claim_at_the_docker_device() {
        let template = some(some(volume(VOLUME_SCRATCH).ephemeral).volume_claim_template);
        let s = template.spec;
        assert_eq!(s.volume_mode.as_deref(), Some("Block"));
        assert_eq!(s.access_modes, Some(vec!["ReadWriteOnce".to_owned()]));
        assert_eq!(s.storage_class_name.as_deref(), Some("fleet-box-scratch"));
        let requests = some(some(s.resources).requests);
        assert_eq!(requests.get("storage"), Some(&Quantity("8Gi".to_owned())));
        let devices = some(container().volume_devices);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, VOLUME_SCRATCH);
        assert_eq!(devices[0].device_path, "/dev/docker-data");
        assert!(mount_of_opt(VOLUME_SCRATCH).is_none());
    }

    fn mount_of_opt(name: &str) -> Option<VolumeMount> {
        container()
            .volume_mounts
            .into_iter()
            .flatten()
            .find(|m| m.name == name)
    }

    #[test]
    fn scratch_claim_template_carries_the_owner_labels() {
        let template = some(some(volume(VOLUME_SCRATCH).ephemeral).volume_claim_template);
        let labels = some(some(template.metadata).labels);
        assert_eq!(
            labels.get(LABEL_MANAGED_BOX).map(String::as_str),
            Some("sbx-7")
        );
    }

    #[test]
    fn home_volume_claims_the_owner_pvc_and_mounts_read_write() {
        let claim = some(volume(VOLUME_HOME).persistent_volume_claim);
        assert_eq!(claim.claim_name, "home-42");
        assert_eq!(claim.read_only, None);
        let m = mount_of(VOLUME_HOME);
        assert_eq!(m.mount_path, "/home/box");
        assert_eq!(m.read_only, None);
        assert_eq!(m.sub_path, None);
    }

    #[test]
    fn home_pvc_fields() {
        let pvc = home_pvc(&box_spec(), &config());
        assert_eq!(pvc.metadata.name.as_deref(), Some("home-42"));
        assert_eq!(pvc.metadata.namespace.as_deref(), Some("fleet-boxes"));
        let labels = some(pvc.metadata.labels);
        assert_eq!(labels.len(), 1);
        assert_eq!(
            labels.get(LABEL_OWNER).map(String::as_str),
            Some("a6bb133cb1e3638ad7b8a3ff0539668e")
        );
        let s = some(pvc.spec);
        assert_eq!(s.access_modes, Some(vec!["ReadWriteOncePod".to_owned()]));
        assert_eq!(s.volume_mode.as_deref(), Some("Filesystem"));
        assert_eq!(s.storage_class_name.as_deref(), Some("fleet-box-home"));
        let requests = some(some(s.resources).requests);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests.get("storage"), Some(&Quantity("2Gi".to_owned())));
    }

    #[test]
    fn home_pvc_is_shared_by_two_boxes_of_one_owner() -> Result<(), SpecError> {
        let a = home_pvc(&BoxSpec::new("sbx-1", 5)?, &config());
        let b = home_pvc(&BoxSpec::new("sbx-2", 5)?, &config());
        assert_eq!(a, b);
        Ok(())
    }

    #[test]
    fn config_values_flow_through() -> Result<(), crate::boxes::ConfigError> {
        let mut settings = BoxesSettings::defaults(IMAGE);
        settings.namespace = "other-ns".into();
        settings.runtime_class = "kata-other".into();
        settings.service_account = "other-sa".into();
        settings.enrol_audience = "other-aud".into();
        settings.token_expiration_seconds = 900;
        settings.token_path = "/run/enrol/jwt".into();
        settings.home_mount_path = "/home/user".into();
        settings.home_size = "3Gi".into();
        settings.scratch_size = "9Gi".into();
        settings.home_storage_class = "home-class".into();
        settings.scratch_storage_class = "scratch-class".into();
        settings.image_pull_secret = "pull".into();
        settings.termination_grace_seconds = 90;
        let config = BoxesConfig::new(settings)?;
        let p = pod(&box_spec(), &config);
        assert_eq!(p.metadata.namespace.as_deref(), Some("other-ns"));
        let json = serde_json::to_string(&p).unwrap_or_default();
        for want in [
            "kata-other",
            "other-sa",
            "other-aud",
            "\"expirationSeconds\":900",
            "\"path\":\"jwt\"",
            "/run/enrol",
            "/home/user",
            "9Gi",
            "scratch-class",
            "\"name\":\"pull\"",
            "\"terminationGracePeriodSeconds\":90",
        ] {
            assert!(json.contains(want), "{want}");
        }
        let pvc = home_pvc(&box_spec(), &config);
        let json = serde_json::to_string(&pvc).unwrap_or_default();
        for want in ["other-ns", "3Gi", "home-class"] {
            assert!(json.contains(want), "{want}");
        }
        Ok(())
    }

    #[test]
    fn whole_spec_invariants() {
        let p = the_pod();
        let spec = some(p.spec.clone());
        assert_eq!(spec.containers.len(), 1);
        assert!(spec.init_containers.is_none());
        assert!(spec.ephemeral_containers.is_none());
        assert_eq!(some(spec.containers[0].image.clone()), IMAGE);
        let r = some(spec.containers[0].resources.clone());
        assert_eq!(r.requests, r.limits);
        for v in some(spec.volumes.clone()) {
            assert!(v.secret.is_none(), "{}", v.name);
            assert!(v.host_path.is_none(), "{}", v.name);
            assert!(v.config_map.is_none(), "{}", v.name);
            assert!(v.nfs.is_none(), "{}", v.name);
        }
        assert_eq!(spec.host_network, None);
        assert_eq!(spec.host_pid, None);
        assert_eq!(spec.host_ipc, None);
        assert_eq!(spec.node_name, None);
        assert_eq!(spec.share_process_namespace, None);
        let json = serde_json::to_string(&p).unwrap_or_default();
        for banned in [
            "secret",
            "hostPath",
            "hostNetwork",
            "hostPID",
            "hostIPC",
            "hostPort",
            "nodeName",
            "hostUsers",
        ] {
            assert!(!json.contains(banned), "{banned}");
        }
        let names: Vec<String> = some(spec.volumes).into_iter().map(|v| v.name).collect();
        assert_eq!(names, ["run", "tmp", "box-enrol", "docker-data", "home"]);
    }

    #[test]
    fn every_mount_and_device_names_a_declared_volume() {
        let declared: Vec<String> = pod_spec()
            .volumes
            .into_iter()
            .flatten()
            .map(|v| v.name)
            .collect();
        let c = container();
        for m in c.volume_mounts.into_iter().flatten() {
            assert!(declared.contains(&m.name), "{}", m.name);
        }
        for d in c.volume_devices.into_iter().flatten() {
            assert!(declared.contains(&d.name), "{}", d.name);
        }
    }

    #[test]
    fn label_keys_are_the_wire_strings() {
        assert_eq!(LABEL_MANAGED_BOX, "fleet.dev/managed-box");
        assert_eq!(LABEL_OWNER, "fleet.dev/owner");
    }

    #[test]
    fn spec_errors_have_fixed_reasons_and_display_them() {
        assert_eq!(SpecError::InvalidBoxName.reason(), "box name invalid");
        assert_eq!(SpecError::InvalidOwner.reason(), "box owner invalid");
        assert_eq!(SpecError::InvalidBoxName.to_string(), "box name invalid");
        assert_eq!(SpecError::InvalidOwner.to_string(), "box owner invalid");
    }

    #[test]
    fn box_name_displays_its_value() {
        assert_eq!(box_spec().box_name().to_string(), "sbx-7");
    }

    #[test]
    fn quantities_sit_under_their_own_keys() {
        let r = some(container().resources);
        for map in [some(r.requests), some(r.limits)] {
            assert_eq!(map.len(), 2);
            assert_eq!(map.get("cpu").map(|q| q.0.as_str()), Some("1"));
            assert_eq!(map.get("memory").map(|q| q.0.as_str()), Some("2Gi"));
        }
    }

    #[test]
    fn enrol_projection_is_world_readable_for_the_box_user() {
        let projected = some(volume(VOLUME_ENROL).projected);
        assert_eq!(projected.default_mode, Some(0o444));
    }

    #[test]
    fn mounts_are_listed_in_the_fixed_order() {
        let names: Vec<String> = some(container().volume_mounts)
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(
            names,
            [VOLUME_RUN, VOLUME_TMP, VOLUME_ENROL, VOLUME_HOME].map(str::to_owned)
        );
    }

    #[test]
    fn pod_serialises_with_the_kube_wire_names() {
        let value = serde_json::to_value(the_pod()).unwrap_or_default();
        assert_eq!(value["apiVersion"], "v1");
        assert_eq!(value["kind"], "Pod");
        assert_eq!(value["spec"]["runtimeClassName"], "kata-qemu");
        assert_eq!(
            value["spec"]["containers"][0]["volumeDevices"][0]["devicePath"],
            "/dev/docker-data"
        );
    }
}
