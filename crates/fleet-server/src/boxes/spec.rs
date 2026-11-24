//! Pure builders from a [`BoxSpec`] and a [`BoxesConfig`] to the box [`Pod`] and the per-box
//! home [`PersistentVolumeClaim`] (ADR-0088, ADR-0091, ADR-0092).
//!
//! Nothing here touches the cluster. The pod holds no Secret volume and no `host*` field. The
//! guest enrols with the projected `ServiceAccount` token mounted at the config's token path.
//!
//! Volumes (scratch is the lifecycle flag's switch, ADR-0111):
//!
//! - `run` and `tmp`: memory-backed `emptyDir`, as the static box has.
//! - `box-enrol`: the projected token, read-only.
//! - `docker-data`, lifecycle flag off: a generic ephemeral volume with `volumeMode: Block`, so
//!   its PVC is created with the pod and deleted with it.
//! - `docker-data`, lifecycle flag on: the box's persistent `scratch-<box id>` claim, `Block`,
//!   created by [`scratch_pvc`] and deleted by the server at its expiry. The claim name comes
//!   from the server-side [`BoxId`] only. Either way the guest sees the device at
//!   `/dev/docker-data`, where `docker-data.sh` in the box image expects it.
//! - `home`: the box's persistent `home-<box id>` PVC, mounted at the config's home path.
//!
//! Unverified: whether the lvm driver supports `ReadWriteOncePod` for the `Block` scratch claim.
//! `FLEET_BOXES_SCRATCH_ACCESS_MODE=rwo` falls back to `ReadWriteOnce`.
//!
//! Inferred, not part of the design: a `ReadWriteOncePod` filesystem PV is served to the Kata
//! guest over virtio-fs and Kata honours the access mode. Unverified on the cluster: the static
//! box mounts only block volumes and secrets, so no filesystem PV has run under Kata here yet.
//! Also unverified: the box image has no user home directory at the default home path.

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;

use fleet_core::BoxName;
use k8s_openapi::api::core::v1::{
    Container, EmptyDirVolumeSource, EnvVar, EphemeralVolumeSource, LocalObjectReference,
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

/// Label on a scratch claim; the value is the raw box id, which the claim name carries too. The
/// key keeps the name `owner` because the claim policy reads it (ADR-0111, ADR-0126).
pub const LABEL_SCRATCH_OWNER: &str = "fleet.simonmalm.com/owner";

/// Label that carries the owner digest, never an email or a raw user id.
pub const LABEL_OWNER: &str = "fleet.dev/owner";

/// Label and taint key of the sandbox node.
pub const SANDBOX_KEY: &str = "fleet.dev/sandbox";

/// Bytes of the owner digest kept in [`LABEL_OWNER`]; the label is twice this many hex digits.
pub const OWNER_DIGEST_BYTES: usize = 16;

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
    /// The box name is not a Managed Box name.
    InvalidBoxName,
    /// The owner id is not positive.
    InvalidOwner,
    /// The box id is not positive.
    InvalidBoxId,
}

impl SpecError {
    /// A fixed reason for logs and tests.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::InvalidBoxName => "box name invalid",
            Self::InvalidOwner => "box owner invalid",
            Self::InvalidBoxId => "box id invalid",
        }
    }
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for SpecError {}

/// A validated Managed Box name: generated (`sbx-<hex>`) or chosen by the owner, and a valid
/// DNS label, since it is also the pod name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ManagedBoxName(String);

impl ManagedBoxName {
    /// Validates and wraps a box name.
    ///
    /// # Errors
    ///
    /// Returns [`SpecError::InvalidBoxName`] for a name outside the Managed Box classes.
    pub fn new(raw: &str) -> Result<Self, SpecError> {
        match BoxName::new(raw) {
            Ok(name) if name.is_managed() => Ok(Self(raw.to_owned())),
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

/// A validated Managed Box row id: a positive `managed_box.id`. It names the box's volumes, so
/// two boxes of one owner never share a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BoxId(i64);

impl BoxId {
    /// Validates and wraps a box id.
    ///
    /// # Errors
    ///
    /// Returns [`SpecError::InvalidBoxId`] for zero and negative ids.
    pub const fn new(id: i64) -> Result<Self, SpecError> {
        if id > 0 {
            Ok(Self(id))
        } else {
            Err(SpecError::InvalidBoxId)
        }
    }

    /// The raw id.
    pub const fn get(self) -> i64 {
        self.0
    }

    /// Name of the box's home PVC: `home-<box id>`.
    pub fn home_pvc_name(self) -> String {
        format!("home-{}", self.0)
    }

    /// Name of the box's scratch PVC: `scratch-<box id>`.
    pub fn scratch_pvc_name(self) -> String {
        format!("scratch-{}", self.0)
    }
}

/// What the builders need to know about one box: its name, its id and its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxSpec {
    box_name: ManagedBoxName,
    box_id: BoxId,
    owner: OwnerId,
}

impl BoxSpec {
    /// Validates a box name, the box row id and the owner id.
    ///
    /// # Errors
    ///
    /// Returns a [`SpecError`] for a name outside the Managed Box classes or an id below 1.
    pub fn new(box_name: &str, box_id: i64, owner_id: i64) -> Result<Self, SpecError> {
        Ok(Self {
            box_name: ManagedBoxName::new(box_name)?,
            box_id: BoxId::new(box_id)?,
            owner: OwnerId::new(owner_id)?,
        })
    }

    /// The box name, also the pod name.
    pub const fn box_name(&self) -> &ManagedBoxName {
        &self.box_name
    }

    /// The box row id, which names the box's volumes.
    pub const fn box_id(&self) -> BoxId {
        self.box_id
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

fn guest_env(config: &BoxesConfig) -> Vec<EnvVar> {
    let var = |name: &str, value: &str| EnvVar {
        name: name.to_owned(),
        value: Some(value.to_owned()),
        value_from: None,
    };
    let mut env = vec![var("FLEET_BOXES_IMAGE", config.image().as_str())];
    if let Some(url) = config.server_url() {
        env.push(var("FLEET_SERVER_URL", url));
    }
    if let Some(url) = config.enrol_url() {
        env.push(var("FLEETD_MANAGED", "1"));
        env.push(var("FLEETD_ENROL_URL", url));
    }
    env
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

fn ephemeral_scratch(config: &BoxesConfig, labels: BTreeMap<String, String>) -> Volume {
    Volume {
        name: VOLUME_SCRATCH.to_owned(),
        ephemeral: Some(EphemeralVolumeSource {
            volume_claim_template: Some(PersistentVolumeClaimTemplate {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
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
    let scratch = if config.scratch_persistent() {
        Volume {
            name: VOLUME_SCRATCH.to_owned(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: spec.box_id().scratch_pvc_name(),
                read_only: None,
            }),
            ..Volume::default()
        }
    } else {
        ephemeral_scratch(config, labels.clone())
    };
    let home = Volume {
        name: VOLUME_HOME.to_owned(),
        persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
            claim_name: spec.box_id().home_pvc_name(),
            read_only: None,
        }),
        ..Volume::default()
    };
    let container = Container {
        name: CONTAINER_NAME.to_owned(),
        image: Some(config.image().as_str().to_owned()),
        command: Some(vec![BOX_COMMAND.to_owned()]),
        env: Some(guest_env(config)),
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

/// The box's persistent home PVC: `home-<box id>`, labelled with the owner digest, `ReadWriteOncePod`, `Filesystem`.
pub fn home_pvc(spec: &BoxSpec, config: &BoxesConfig) -> PersistentVolumeClaim {
    PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(spec.box_id().home_pvc_name()),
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

/// The box's persistent scratch PVC: `scratch-<box id>`, `Block`, at most 15Gi, labelled with the
/// box id. The access mode is the config's, `ReadWriteOncePod` by default.
pub fn scratch_pvc(spec: &BoxSpec, config: &BoxesConfig) -> PersistentVolumeClaim {
    PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(spec.box_id().scratch_pvc_name()),
            namespace: Some(config.namespace().to_owned()),
            labels: Some(BTreeMap::from([(
                LABEL_SCRATCH_OWNER.to_owned(),
                spec.box_id().get().to_string(),
            )])),
            ..ObjectMeta::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec![config.scratch_access_mode().as_k8s().to_owned()]),
            storage_class_name: Some(config.scratch_storage_class().to_owned()),
            volume_mode: Some("Block".to_owned()),
            resources: Some(storage(config.scratch_size())),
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

    fn box_spec() -> BoxSpec {
        match BoxSpec::new("sbx-7", 7, 42) {
            Ok(spec) => spec,
            Err(err) => unreachable!("fixture is valid: {err}"),
        }
    }

    #[test]
    fn names_follow_the_managed_classes() {
        for ok in [
            "sbx-0",
            "sbx-7",
            "sbx-0a1b2c",
            "sbx-1234567890123456789",
            "dev",
            concat!("my-box", "-2"),
        ] {
            assert!(ManagedBoxName::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "sbx-",
            concat!("bo", "x-7"),
            "own-7",
            "SBX-7",
            "sbx--7",
            "sbx-+7",
            " sbx-7",
            "sbx-7 ",
            "sbx-7\n",
            "sbx-7\r\n",
            "sbx-7\u{2028}",
            "sbx-\u{661}",
            "sbx-7/../x",
            "sbx-123456789012345678901",
            "sbx-7.x",
            "a/sbx-7",
            "dev.pod",
            "-dev",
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
            BoxSpec::new("sbx-1", 1, 0).err(),
            Some(SpecError::InvalidOwner)
        );
        assert_eq!(
            BoxSpec::new("sbx-1", 0, 1).err(),
            Some(SpecError::InvalidBoxId)
        );
        assert_eq!(
            BoxSpec::new("own-1", 1, 1).err(),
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
    fn labels_never_carry_the_raw_owner_id() {
        let config = match BoxesConfig::new(BoxesSettings::defaults(IMAGE)) {
            Ok(config) => config,
            Err(err) => unreachable!("default settings are valid: {err}"),
        };
        let labels = some(pod(&box_spec(), &config).metadata.labels);
        assert!(labels.values().all(|v| v != "42"));
    }

    fn config(persistent: bool) -> BoxesConfig {
        match BoxesConfig::new(BoxesSettings::defaults(IMAGE)) {
            Ok(config) => config.with_scratch_persistent(persistent),
            Err(err) => unreachable!("default settings are valid: {err}"),
        }
    }

    fn scratch_volume(pod: &Pod) -> Volume {
        let volumes = some(some(pod.spec.clone()).volumes);
        some(volumes.into_iter().find(|v| v.name == VOLUME_SCRATCH))
    }

    #[test]
    fn two_boxes_of_one_owner_name_distinct_scratch_claims() {
        let a = box_spec();
        let b = match BoxSpec::new("sbx-8", 8, 42) {
            Ok(spec) => spec,
            Err(err) => unreachable!("fixture is valid: {err}"),
        };
        let claim = |spec: &BoxSpec| {
            let volume = scratch_volume(&pod(spec, &config(true)));
            assert!(volume.ephemeral.is_none());
            some(volume.persistent_volume_claim).claim_name
        };
        assert_eq!(claim(&a), "scratch-7");
        assert_eq!(claim(&b), "scratch-8");
    }

    #[test]
    fn the_flag_off_keeps_the_ephemeral_scratch() {
        let volume = scratch_volume(&pod(&box_spec(), &config(false)));
        assert!(volume.persistent_volume_claim.is_none());
        assert!(volume.ephemeral.is_some());
    }

    #[test]
    fn the_scratch_claim_is_block_capped_labelled_and_rwop() {
        let pvc = scratch_pvc(&box_spec(), &config(true));
        let labels = some(pvc.metadata.labels.clone());
        assert_eq!(pvc.metadata.name.as_deref(), Some("scratch-7"));
        assert_eq!(
            labels.get(LABEL_SCRATCH_OWNER).map(String::as_str),
            Some("7")
        );
        let claim = some(pvc.spec);
        assert_eq!(claim.volume_mode.as_deref(), Some("Block"));
        assert_eq!(
            claim.access_modes,
            Some(vec!["ReadWriteOncePod".to_owned()])
        );
        let requests = some(some(claim.resources).requests);
        assert_eq!(requests.get("storage").map(|q| q.0.as_str()), Some("15Gi"));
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
}
