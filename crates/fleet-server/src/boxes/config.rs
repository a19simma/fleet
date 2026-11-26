//! Typed configuration for Managed Box pods.
//!
//! [`BoxesSettings`] holds raw values with the ADR-0088 defaults. [`BoxesConfig::new`] validates
//! every field once, so the pure builders in [`super::spec`] cannot see a hostile or malformed
//! value. [`ImageRef`] accepts only `<repository>@sha256:<64 lowercase hex>`; a tag is refused.
//! Reading these values from the environment is the server wiring's job.

use std::fmt;

/// Longest accepted repository part of an image reference, in bytes (the OCI limit).
pub const MAX_REPOSITORY_BYTES: usize = 255;

/// Longest accepted image reference, in bytes.
pub const MAX_IMAGE_BYTES: usize = MAX_REPOSITORY_BYTES + "@sha256:".len() + 64;

/// Longest accepted Kubernetes object name, in bytes.
pub const MAX_NAME_BYTES: usize = 253;

/// Shortest `expirationSeconds` the API server accepts for a projected token.
pub const MIN_TOKEN_EXPIRATION_SECONDS: i64 = 600;

/// Longest accepted `expirationSeconds`, in seconds (24 hours).
pub const MAX_TOKEN_EXPIRATION_SECONDS: i64 = 86_400;

/// Longest accepted pod termination grace period, in seconds.
pub const MAX_TERMINATION_GRACE_SECONDS: i64 = 3600;

/// The `RuntimeClass` values [`BoxesConfig::new`] accepts. A box pod is privileged inside its
/// guest, so only the Kata class that isolates it from the node may run it.
pub const ALLOWED_RUNTIME_CLASSES: [&str; 1] = ["kata-qemu"];

/// Largest scratch request in MiB, the cap of the claim policy (ADR-0111).
pub const MAX_SCRATCH_MIB: u64 = 15 * 1024;

/// Largest box CPU request and limit, in cores. The node has 24 cores, and each box also costs
/// the Kata guest base, so this cap and [`MAX_BOX_MEMORY_MIB`] fit four boxes (ADR-0088).
pub const MAX_BOX_CPU: u32 = 4;

/// Largest box memory request and limit in MiB, 8Gi.
pub const MAX_BOX_MEMORY_MIB: u64 = 8 * 1024;

/// Pause delay after a checkpoint ack on an open Ask, in seconds (ADR-0111).
pub const DEFAULT_PAUSE_AFTER_ASK_SECS: i64 = 10 * 60;

/// Pause delay after the last Job finished, in seconds (ADR-0111).
pub const DEFAULT_PAUSE_AFTER_IDLE_SECS: i64 = 15 * 60;

const DIGEST_PREFIX: &str = "sha256:";
const DIGEST_HEX_LEN: usize = 64;

/// Why a configuration value was refused. Carries no client or environment value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigError {
    /// The image reference is longer than [`MAX_IMAGE_BYTES`].
    ImageTooLong,
    /// The image reference holds whitespace, a control character, uppercase or a non-ASCII byte.
    ImageCharacters,
    /// The image reference has no `@sha256:<64 lowercase hex>` suffix, or has a tag.
    ImageNotDigestPinned,
    /// The repository part is empty, has no registry path, or has an empty path segment.
    ImageRepository,
    /// The named configuration field holds an invalid value.
    InvalidField(&'static str),
}

impl ConfigError {
    /// A fixed reason for logs and tests.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::ImageTooLong => "image reference too long",
            Self::ImageCharacters => "image reference has forbidden characters",
            Self::ImageNotDigestPinned => "image reference is not digest pinned",
            Self::ImageRepository => "image repository invalid",
            Self::InvalidField(_) => "boxes config field invalid",
        }
    }

    /// The field name for [`ConfigError::InvalidField`].
    pub const fn field(self) -> Option<&'static str> {
        match self {
            Self::InvalidField(field) => Some(field),
            _ => None,
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidField(field) => write!(f, "{}: {field}", self.reason()),
            _ => f.write_str(self.reason()),
        }
    }
}

impl std::error::Error for ConfigError {}

/// A container image pinned by digest: `<repository>@sha256:<64 lowercase hex>`.
///
/// The repository is `host[:port]/path` with lowercase ASCII letters, digits, `.`, `_`, `-` and
/// `/`. Only the first segment may hold a `:port`, so a tag cannot be smuggled in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageRef(String);

impl ImageRef {
    /// Validates and wraps an image reference.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigError`] naming the class of defect, never the input.
    pub fn new(raw: &str) -> Result<Self, ConfigError> {
        if raw.len() > MAX_IMAGE_BYTES {
            return Err(ConfigError::ImageTooLong);
        }
        if !raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-/:@".contains(&b))
        {
            return Err(ConfigError::ImageCharacters);
        }
        let (repository, digest) = raw
            .split_once('@')
            .ok_or(ConfigError::ImageNotDigestPinned)?;
        let hex = digest
            .strip_prefix(DIGEST_PREFIX)
            .ok_or(ConfigError::ImageNotDigestPinned)?;
        let hex_ok = hex.len() == DIGEST_HEX_LEN
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !hex_ok {
            return Err(ConfigError::ImageNotDigestPinned);
        }
        Self::check_repository(repository)?;
        Ok(Self(raw.to_owned()))
    }

    fn check_repository(repository: &str) -> Result<(), ConfigError> {
        if repository.len() > MAX_REPOSITORY_BYTES || repository.contains('@') {
            return Err(ConfigError::ImageRepository);
        }
        let mut segments = repository.split('/');
        let host = segments.next().unwrap_or_default();
        let rest: Vec<&str> = segments.collect();
        if rest.is_empty() || !Self::host_ok(host) {
            return Err(ConfigError::ImageRepository);
        }
        let path_ok = rest.iter().all(|segment| {
            !segment.is_empty()
                && !segment.contains(':')
                && segment
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
                && segment
                    .bytes()
                    .last()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
        });
        if path_ok {
            Ok(())
        } else {
            Err(ConfigError::ImageRepository)
        }
    }

    fn host_ok(host: &str) -> bool {
        let (name, port) = match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        };
        let port_ok = port
            .is_none_or(|p| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
        port_ok
            && !name.is_empty()
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            && name
                .bytes()
                .last()
                .is_some_and(|b| b.is_ascii_alphanumeric())
    }

    /// The reference as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The `sha256:<hex>` part after the `@`.
    pub fn digest(&self) -> &str {
        self.0.split_once('@').map_or("", |(_, digest)| digest)
    }

    /// The repository part, up to the `@`, for the admission policy's registry prefix.
    pub fn repository(&self) -> &str {
        self.0
            .split_once('@')
            .map_or("", |(repository, _)| repository)
    }
}

impl fmt::Display for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Raw Managed Box settings, before validation. [`BoxesSettings::defaults`] holds the ADR-0088
/// and ADR-0091 values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxesSettings {
    /// Namespace every box lives in.
    pub namespace: String,
    /// `RuntimeClass` of the box pod.
    pub runtime_class: String,
    /// `ServiceAccount` of the box pod.
    pub service_account: String,
    /// Audience of the projected enrolment token.
    pub enrol_audience: String,
    /// `expirationSeconds` of the projected enrolment token.
    pub token_expiration_seconds: i64,
    /// Absolute path of the token file in the guest: at least one directory, then a file name.
    pub token_path: String,
    /// Absolute path where the guest mounts the persistent home.
    pub home_mount_path: String,
    /// CPU request and limit of the box pod in whole cores, 1 to [`MAX_BOX_CPU`].
    pub cpu: u32,
    /// Memory request and limit of the box pod, for example `8Gi`, at most [`MAX_BOX_MEMORY_MIB`].
    pub memory: String,
    /// Request size of the home PVC, for example `2Gi`.
    pub home_size: String,
    /// Request size of the scratch block volume, for example `15Gi`.
    pub scratch_size: String,
    /// Storage class of the home PVC.
    pub home_storage_class: String,
    /// Storage class of the scratch block volume.
    pub scratch_storage_class: String,
    /// Access mode of the persistent scratch claim. Ignored while `scratch_persistent` is off.
    pub scratch_access_mode: ScratchAccessMode,
    /// Whether scratch is one persistent per-owner claim (ADR-0111) instead of an ephemeral
    /// volume that dies with the pod.
    pub scratch_persistent: bool,
    /// Name of the image pull secret copied into the namespace.
    pub image_pull_secret: String,
    /// Pod `terminationGracePeriodSeconds`.
    pub termination_grace_seconds: i64,
    /// Digest-pinned box image, parsed by [`ImageRef::new`].
    pub image: String,
    /// `https` URL of the server the box reports to, passed to the guest as `FLEET_SERVER_URL`.
    pub server_url: Option<String>,
    /// `https` URL of the enrolment listener, passed to the guest as `FLEETD_ENROL_URL`.
    pub enrol_url: Option<String>,
}

impl BoxesSettings {
    /// The ADR-0088 defaults around the given image.
    pub fn defaults(image: impl Into<String>) -> Self {
        Self {
            namespace: "fleet-boxes".to_owned(),
            runtime_class: "kata-qemu".to_owned(),
            service_account: "fleet-box".to_owned(),
            enrol_audience: "fleet-server-enrol".to_owned(),
            token_expiration_seconds: MIN_TOKEN_EXPIRATION_SECONDS,
            token_path: "/run/box-enrol/token".to_owned(),
            home_mount_path: "/home/box".to_owned(),
            cpu: MAX_BOX_CPU,
            memory: "8Gi".to_owned(),
            home_size: "2Gi".to_owned(),
            scratch_size: "15Gi".to_owned(),
            home_storage_class: "fleet-box-home".to_owned(),
            scratch_storage_class: "fleet-box-scratch".to_owned(),
            scratch_access_mode: ScratchAccessMode::ReadWriteOncePod,
            scratch_persistent: false,
            image_pull_secret: "harbor-registry".to_owned(),
            termination_grace_seconds: 60,
            image: image.into(),
            server_url: None,
            enrol_url: None,
        }
    }
}

/// Access mode of the persistent scratch claim.
///
/// `ReadWriteOncePod` keeps a second pod off the claim. Whether the lvm driver supports it for
/// `Block` volumes is unverified, so `ReadWriteOnce` is the documented fallback and the
/// claim policy in `deploy/boxes` must then admit it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScratchAccessMode {
    /// `ReadWriteOncePod`.
    #[default]
    ReadWriteOncePod,
    /// `ReadWriteOnce`.
    ReadWriteOnce,
}

impl ScratchAccessMode {
    /// The Kubernetes access mode string.
    pub const fn as_k8s(self) -> &'static str {
        match self {
            Self::ReadWriteOncePod => "ReadWriteOncePod",
            Self::ReadWriteOnce => "ReadWriteOnce",
        }
    }
}

/// The box lifecycle timers (ADR-0111), global for now. The server reads every timestamp from
/// the Postgres clock, so a test shifts stored timestamps and shortens these values instead of
/// faking a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleConfig {
    /// Seconds after the checkpoint ack of an open Ask before the box pauses.
    pub pause_after_ask_secs: i64,
    /// Seconds after the last Job finished before the box pauses.
    pub pause_after_idle_secs: i64,
    /// Seconds after the pod is gone before the scratch claim is deleted.
    pub scratch_ttl_secs: i64,
    /// Seconds after the pod is gone before the home volume is deleted.
    pub home_ttl_secs: i64,
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        Self {
            pause_after_ask_secs: DEFAULT_PAUSE_AFTER_ASK_SECS,
            pause_after_idle_secs: DEFAULT_PAUSE_AFTER_IDLE_SECS,
            scratch_ttl_secs: crate::box_volume::DEFAULT_SCRATCH_TTL_SECS,
            home_ttl_secs: crate::box_volume::DEFAULT_HOME_TTL_SECS,
        }
    }
}

impl LifecycleConfig {
    /// The owner volume clocks that start when a pod goes away.
    pub const fn volume_ttls(&self) -> crate::box_volume::VolumeTtls {
        crate::box_volume::VolumeTtls {
            scratch_secs: self.scratch_ttl_secs,
            home_secs: self.home_ttl_secs,
        }
    }
}

/// Validated Managed Box configuration. Every field passed [`BoxesConfig::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxesConfig {
    lifecycle: LifecycleConfig,
    namespace: String,
    runtime_class: String,
    service_account: String,
    enrol_audience: String,
    token_expiration_seconds: i64,
    token_dir: String,
    token_file: String,
    home_mount_path: String,
    cpu: u32,
    memory: String,
    home_size: String,
    scratch_size: String,
    home_storage_class: String,
    scratch_storage_class: String,
    scratch_access_mode: ScratchAccessMode,
    scratch_persistent: bool,
    roll_image: bool,
    image_pull_secret: String,
    termination_grace_seconds: i64,
    image: ImageRef,
    server_url: Option<String>,
    enrol_url: Option<String>,
}

fn dns_subdomain(value: &str) -> bool {
    let edge = |b: Option<u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    value.len() <= MAX_NAME_BYTES
        && edge(value.bytes().next())
        && edge(value.bytes().last())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

fn audience(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_NAME_BYTES
        && value.bytes().all(|b| b.is_ascii_graphic())
}

fn https_origin(value: &str) -> bool {
    let Some(host) = value.strip_prefix("https://") else {
        return false;
    };
    value.len() <= MAX_NAME_BYTES
        && !host.is_empty()
        && host.bytes().all(|b| b.is_ascii_graphic())
        && !host.contains(['/', '@', '?', '#', '\\'])
}

fn bad_origin(server_url: Option<&str>, enrol_url: Option<&str>) -> Option<&'static str> {
    [("server_url", server_url), ("enrol_url", enrol_url)]
        .into_iter()
        .find(|(_, value)| value.is_some_and(|v| !https_origin(v)))
        .map(|(field, _)| field)
}

fn quantity(value: &str) -> bool {
    let digits = value
        .strip_suffix("Mi")
        .or_else(|| value.strip_suffix("Gi"))
        .unwrap_or("");
    (1..=6).contains(&digits.len())
        && !digits.starts_with('0')
        && digits.bytes().all(|b| b.is_ascii_digit())
}

fn mebibytes(value: &str) -> u64 {
    let (digits, unit) = value
        .strip_suffix("Gi")
        .map_or_else(|| (value.trim_end_matches("Mi"), 1), |gi| (gi, 1024));
    digits
        .parse::<u64>()
        .unwrap_or(u64::MAX)
        .saturating_mul(unit)
}

fn absolute_path(value: &str) -> Option<Vec<&str>> {
    let rest = value.strip_prefix('/')?;
    if !value.bytes().all(|b| b.is_ascii_graphic()) || value.len() > 255 {
        return None;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    let clean = parts
        .iter()
        .all(|p| !p.is_empty() && *p != "." && *p != "..");
    clean.then_some(parts)
}

impl BoxesConfig {
    /// Validates every field of `settings`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidField`] naming the first bad field, or an image error.
    pub fn new(settings: BoxesSettings) -> Result<Self, ConfigError> {
        let BoxesSettings {
            namespace,
            runtime_class,
            service_account,
            enrol_audience,
            token_expiration_seconds,
            token_path,
            home_mount_path,
            cpu,
            memory,
            home_size,
            scratch_size,
            home_storage_class,
            scratch_storage_class,
            scratch_access_mode,
            scratch_persistent,
            image_pull_secret,
            termination_grace_seconds,
            image,
            server_url,
            enrol_url,
        } = settings;
        let image = ImageRef::new(&image)?;
        let bad = ConfigError::InvalidField;
        if !ALLOWED_RUNTIME_CLASSES.contains(&runtime_class.as_str()) {
            return Err(bad("runtime_class"));
        }
        for (field, value) in [
            ("namespace", &namespace),
            ("runtime_class", &runtime_class),
            ("service_account", &service_account),
            ("home_storage_class", &home_storage_class),
            ("scratch_storage_class", &scratch_storage_class),
            ("image_pull_secret", &image_pull_secret),
        ] {
            if !dns_subdomain(value) {
                return Err(bad(field));
            }
        }
        if !audience(&enrol_audience) {
            return Err(bad("enrol_audience"));
        }
        if !(MIN_TOKEN_EXPIRATION_SECONDS..=MAX_TOKEN_EXPIRATION_SECONDS)
            .contains(&token_expiration_seconds)
        {
            return Err(bad("token_expiration_seconds"));
        }
        let (token_dir, token_file) = match absolute_path(&token_path).as_deref() {
            Some([dirs @ .., file]) if !dirs.is_empty() => {
                (format!("/{}", dirs.join("/")), (*file).to_owned())
            }
            _ => return Err(bad("token_path")),
        };
        if absolute_path(&home_mount_path).is_none() {
            return Err(bad("home_mount_path"));
        }
        if !(1..=MAX_BOX_CPU).contains(&cpu) {
            return Err(bad("cpu"));
        }
        if !quantity(&memory) || mebibytes(&memory) > MAX_BOX_MEMORY_MIB {
            return Err(bad("memory"));
        }
        if !quantity(&home_size) {
            return Err(bad("home_size"));
        }
        if !quantity(&scratch_size) || mebibytes(&scratch_size) > MAX_SCRATCH_MIB {
            return Err(bad("scratch_size"));
        }
        if !(1..=MAX_TERMINATION_GRACE_SECONDS).contains(&termination_grace_seconds) {
            return Err(bad("termination_grace_seconds"));
        }
        if let Some(field) = bad_origin(server_url.as_deref(), enrol_url.as_deref()) {
            return Err(bad(field));
        }
        Ok(Self {
            lifecycle: LifecycleConfig::default(),
            namespace,
            runtime_class,
            service_account,
            enrol_audience,
            token_expiration_seconds,
            token_dir,
            token_file,
            home_mount_path,
            cpu,
            memory,
            home_size,
            scratch_size,
            home_storage_class,
            scratch_storage_class,
            scratch_access_mode,
            scratch_persistent,
            roll_image: true,
            image_pull_secret,
            termination_grace_seconds,
            image,
            server_url,
            enrol_url,
        })
    }

    /// Turns the persistent per-owner scratch claim on or off (ADR-0111).
    #[must_use]
    pub const fn with_scratch_persistent(mut self, persistent: bool) -> Self {
        self.scratch_persistent = persistent;
        self
    }

    /// Turns the image roll on or off (ADR-0130). It is on by default.
    #[must_use]
    pub const fn with_roll_image(mut self, roll: bool) -> Self {
        self.roll_image = roll;
        self
    }

    /// Replaces the lifecycle timers.
    #[must_use]
    pub const fn with_lifecycle(mut self, lifecycle: LifecycleConfig) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    /// The lifecycle timers. The lifecycle runs only while [`Self::scratch_persistent`] is on.
    pub const fn lifecycle(&self) -> LifecycleConfig {
        self.lifecycle
    }

    /// Namespace every box lives in.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// `RuntimeClass` of the box pod.
    pub fn runtime_class(&self) -> &str {
        &self.runtime_class
    }

    /// `ServiceAccount` of the box pod.
    pub fn service_account(&self) -> &str {
        &self.service_account
    }

    /// Audience of the projected enrolment token.
    pub fn enrol_audience(&self) -> &str {
        &self.enrol_audience
    }

    /// `expirationSeconds` of the projected enrolment token.
    pub const fn token_expiration_seconds(&self) -> i64 {
        self.token_expiration_seconds
    }

    /// Directory of the token file in the guest, the mount point of the projected volume.
    pub fn token_dir(&self) -> &str {
        &self.token_dir
    }

    /// File name of the token inside [`BoxesConfig::token_dir`].
    pub fn token_file(&self) -> &str {
        &self.token_file
    }

    /// Where the guest mounts the persistent home.
    pub fn home_mount_path(&self) -> &str {
        &self.home_mount_path
    }

    /// CPU request and limit of the box pod in whole cores.
    pub const fn cpu(&self) -> u32 {
        self.cpu
    }

    /// Memory request and limit of the box pod.
    pub fn memory(&self) -> &str {
        &self.memory
    }

    /// Request size of the home PVC.
    pub fn home_size(&self) -> &str {
        &self.home_size
    }

    /// Request size of the scratch block volume.
    pub fn scratch_size(&self) -> &str {
        &self.scratch_size
    }

    /// Storage class of the home PVC.
    pub fn home_storage_class(&self) -> &str {
        &self.home_storage_class
    }

    /// Storage class of the scratch block volume.
    pub fn scratch_storage_class(&self) -> &str {
        &self.scratch_storage_class
    }

    /// Access mode of the persistent scratch claim.
    pub const fn scratch_access_mode(&self) -> ScratchAccessMode {
        self.scratch_access_mode
    }

    /// Whether scratch is one persistent claim per box instead of an ephemeral volume.
    pub const fn scratch_persistent(&self) -> bool {
        self.scratch_persistent
    }

    /// Whether the reconciler moves boxes with an older image to the configured one.
    pub const fn roll_image(&self) -> bool {
        self.roll_image
    }

    /// Name of the image pull secret.
    pub fn image_pull_secret(&self) -> &str {
        &self.image_pull_secret
    }

    /// Pod `terminationGracePeriodSeconds`.
    pub const fn termination_grace_seconds(&self) -> i64 {
        self.termination_grace_seconds
    }

    /// `https` URL of the server the box reports to, when set.
    pub fn server_url(&self) -> Option<&str> {
        self.server_url.as_deref()
    }

    /// `https` URL of the enrolment listener, when set.
    pub fn enrol_url(&self) -> Option<&str> {
        self.enrol_url.as_deref()
    }

    /// The digest-pinned box image.
    pub const fn image(&self) -> &ImageRef {
        &self.image
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn image(repo: &str) -> String {
        format!("{repo}@sha256:{HEX}")
    }

    #[test]
    fn accepts_digest_pinned_references() {
        for repo in [
            "registry.example/fleet/fleet-box",
            "registry.example:5000/fleet/fleet-box",
            "registry.example/a",
            "r.example/a_b/c.d-e",
        ] {
            assert!(ImageRef::new(&image(repo)).is_ok(), "{repo}");
        }
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one flat table of cases")]
    fn refuses_hostile_references() {
        let long = format!("registry.example/{}", "a".repeat(MAX_REPOSITORY_BYTES));
        let table: Vec<(String, ConfigError)> = vec![
            (
                "registry.example/fleet/fleet-box:0.1.9".to_owned(),
                ConfigError::ImageNotDigestPinned,
            ),
            (
                image("registry.example/fleet/fleet-box:tag"),
                ConfigError::ImageRepository,
            ),
            (
                image("registry.example/fleet:tag/fleet-box"),
                ConfigError::ImageRepository,
            ),
            (
                format!("registry.example/fleet/fleet-box@sha256:{}", &HEX[..63]),
                ConfigError::ImageNotDigestPinned,
            ),
            (
                format!("registry.example/fleet/fleet-box@sha256:{HEX}0"),
                ConfigError::ImageNotDigestPinned,
            ),
            (
                format!(
                    "registry.example/fleet/fleet-box@sha256:{}",
                    HEX.replace('a', "g")
                ),
                ConfigError::ImageNotDigestPinned,
            ),
            (
                format!("registry.example/fleet/fleet-box@sha512:{HEX}"),
                ConfigError::ImageNotDigestPinned,
            ),
            (
                format!(
                    "registry.example/fleet/fleet-box@sha256:{}",
                    HEX.to_uppercase()
                ),
                ConfigError::ImageCharacters,
            ),
            (
                image("Registry.example/fleet/fleet-box"),
                ConfigError::ImageCharacters,
            ),
            (
                image("registry.example/fleet/fleet box"),
                ConfigError::ImageCharacters,
            ),
            (
                image("registry.example/fleet/fleet-box\n"),
                ConfigError::ImageCharacters,
            ),
            (
                image("registry.example/fleet/fleet-box\r\n"),
                ConfigError::ImageCharacters,
            ),
            (
                image("registry.example/fleet/fleet-box\u{2028}"),
                ConfigError::ImageCharacters,
            ),
            (
                image("registry.example/fleet/fleet-box\u{85}"),
                ConfigError::ImageCharacters,
            ),
            (
                image("registry.example/fleet/fleet\0box"),
                ConfigError::ImageCharacters,
            ),
            (
                image("registry.example/fleet/\u{e9}"),
                ConfigError::ImageCharacters,
            ),
            (
                image("user@registry.example/fleet/fleet-box"),
                ConfigError::ImageNotDigestPinned,
            ),
            (
                image("registry.example\\fleet/fleet-box"),
                ConfigError::ImageCharacters,
            ),
            (image("[::1]/fleet/fleet-box"), ConfigError::ImageCharacters),
            (
                image("registry.example//fleet-box"),
                ConfigError::ImageRepository,
            ),
            (
                image("registry.example/fleet/"),
                ConfigError::ImageRepository,
            ),
            (image("/fleet/fleet-box"), ConfigError::ImageRepository),
            (image("registry.example"), ConfigError::ImageRepository),
            (
                image("registry.example:/fleet/fleet-box"),
                ConfigError::ImageRepository,
            ),
            (
                image("registry.example:123456/fleet/fleet-box"),
                ConfigError::ImageRepository,
            ),
            (
                image("registry.example:80a/fleet/fleet-box"),
                ConfigError::ImageRepository,
            ),
            (
                image("registry.example/-fleet/fleet-box"),
                ConfigError::ImageRepository,
            ),
            (image(""), ConfigError::ImageRepository),
            (String::new(), ConfigError::ImageNotDigestPinned),
            (format!("{long}@sha256:{HEX}"), ConfigError::ImageTooLong),
            (
                format!(
                    "registry.example/{}@sha256:{HEX}",
                    "a".repeat(MAX_IMAGE_BYTES)
                ),
                ConfigError::ImageTooLong,
            ),
        ];
        for (raw, want) in table {
            assert_eq!(ImageRef::new(&raw).err(), Some(want), "{raw:?}");
        }
    }

    #[test]
    fn repository_part_excludes_digest() {
        let parsed = ImageRef::new(&image("registry.example/fleet/fleet-box"))
            .map(|i| i.repository().to_owned());
        assert_eq!(parsed.as_deref(), Ok("registry.example/fleet/fleet-box"));
    }

    fn settings() -> BoxesSettings {
        BoxesSettings::defaults(image("registry.example/fleet/fleet-box"))
    }

    #[test]
    fn defaults_validate_and_match_the_adrs() -> Result<(), ConfigError> {
        let config = BoxesConfig::new(settings())?;
        assert_eq!(config.namespace(), "fleet-boxes");
        assert_eq!(config.runtime_class(), "kata-qemu");
        assert_eq!(config.service_account(), "fleet-box");
        assert_eq!(config.enrol_audience(), "fleet-server-enrol");
        assert_eq!(config.token_expiration_seconds(), 600);
        assert_eq!(config.token_dir(), "/run/box-enrol");
        assert_eq!(config.token_file(), "token");
        assert_eq!(config.home_size(), "2Gi");
        assert_eq!(config.scratch_size(), "15Gi");
        Ok(())
    }

    #[test]
    fn each_bad_field_is_refused_by_name() {
        type Edit = fn(&mut BoxesSettings);
        let table: [(&str, Edit); 15] = [
            ("namespace", |s| s.namespace = "Fleet-Boxes".into()),
            ("namespace", |s| s.namespace = String::new()),
            ("runtime_class", |s| s.runtime_class = "kata qemu".into()),
            ("runtime_class", |s| s.runtime_class = "kata-other".into()),
            ("service_account", |s| s.service_account = "-box".into()),
            ("home_storage_class", |s| {
                s.home_storage_class = "a\nb".into();
            }),
            ("scratch_storage_class", |s| {
                s.scratch_storage_class = "x".repeat(254);
            }),
            ("image_pull_secret", |s| s.image_pull_secret = "a/b".into()),
            ("enrol_audience", |s| s.enrol_audience = "a b".into()),
            ("token_expiration_seconds", |s| {
                s.token_expiration_seconds = 599;
            }),
            ("token_expiration_seconds", |s| {
                s.token_expiration_seconds = 86_401;
            }),
            ("token_path", |s| s.token_path = "/token".into()),
            ("token_path", |s| s.token_path = "run/token".into()),
            ("home_mount_path", |s| {
                s.home_mount_path = "/home/../etc".into();
            }),
            ("termination_grace_seconds", |s| {
                s.termination_grace_seconds = 0;
            }),
        ];
        for (field, edit) in table {
            let mut s = settings();
            edit(&mut s);
            assert_eq!(
                BoxesConfig::new(s).err().and_then(ConfigError::field),
                Some(field),
                "{field}"
            );
        }
    }

    #[test]
    fn sizes_must_be_plain_mi_or_gi() {
        for bad in [
            "",
            "0Gi",
            "02Gi",
            "2G",
            "2gi",
            "-2Gi",
            "2.5Gi",
            "1234567Mi",
            "2Gi ",
        ] {
            let mut s = settings();
            s.home_size = bad.into();
            assert_eq!(
                BoxesConfig::new(s).err(),
                Some(ConfigError::InvalidField("home_size")),
                "{bad:?}"
            );
            let mut s = settings();
            s.scratch_size = bad.into();
            assert_eq!(
                BoxesConfig::new(s).err(),
                Some(ConfigError::InvalidField("scratch_size")),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn scratch_is_capped_at_the_claim_policy_size() {
        for (size, ok) in [
            ("15Gi", true),
            ("15360Mi", true),
            ("16Gi", false),
            ("15361Mi", false),
        ] {
            let mut s = settings();
            s.scratch_size = size.into();
            assert_eq!(BoxesConfig::new(s).is_ok(), ok, "{size}");
        }
    }

    #[test]
    fn box_size_is_capped_at_the_node_budget() {
        for (cpu, memory, field) in [
            (4, "8Gi", None),
            (1, "1Gi", None),
            (4, "8192Mi", None),
            (5, "8Gi", Some("cpu")),
            (0, "8Gi", Some("cpu")),
            (4, "9Gi", Some("memory")),
            (4, "8193Mi", Some("memory")),
            (4, "8G", Some("memory")),
            (4, "0Gi", Some("memory")),
        ] {
            let mut s = settings();
            s.cpu = cpu;
            s.memory = memory.into();
            assert_eq!(
                BoxesConfig::new(s).err().and_then(ConfigError::field),
                field,
                "{cpu} {memory}"
            );
        }
    }

    #[test]
    fn display_carries_no_input() {
        let err = ImageRef::new("secret-looking value").err();
        assert_eq!(
            err.map(|e| e.to_string()).as_deref(),
            Some("image reference has forbidden characters")
        );
    }
}
