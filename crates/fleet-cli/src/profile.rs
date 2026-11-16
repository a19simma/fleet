//! `fleet profile`: create, list, show, share, unshare and edit named agent profiles.

use std::io::{Read, Write};

use fleet_core::{Profile, PromptText};
use fleet_proto::MAX_PROFILE_JSON_BYTES;
use fleet_proto::v1::fleet_profiles_client::FleetProfilesClient;
use fleet_proto::v1::{
    CreateProfileRequest, GetProfileRequest, ListProfilesRequest, ProfileSummary, ProfileVersion,
    ProfileVisibility, ShareProfileRequest, UnshareProfileRequest,
};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;

use super::{Bearer, CliError, Scrub};

/// A `FleetProfiles` client carrying the bearer token.
pub(crate) type ProfilesClient = FleetProfilesClient<InterceptedService<Channel, Bearer>>;

/// Profiles asked for per `ListProfiles` call. The server honours at most 200.
const LIST_PAGE: u32 = 200;

/// Most pages `list` follows: one million profiles at the page size. A server that keeps
/// returning new names past this is treated as hostile.
const MAX_LIST_PAGES: usize = 5_000;
const TOO_LARGE: &str = "profile JSON is larger than the allowed maximum";
const TOO_MANY_PAGES: &str = "server returned too many profile list pages";
const BAD_PROMPT: &str = "invalid prompt: at most 65536 bytes, no control characters but newline and tab, no CR, U+2028, U+2029 or bidirectional control";
const BAD_STORED: &str = "server returned a profile this client cannot edit";
const BAD_RESULT: &str = "the edited profile is not valid";
const BAD_TARGET: &str =
    "invalid profile: use <name> or <name>@<version> with a version of 1 or more";

/// Splits `name` or `name@version` into the name and the optional version.
///
/// A profile name never holds `@`, so the first one separates the version. An empty name,
/// an empty or non-numeric version and version 0 are usage errors. The message never
/// repeats the input. The name itself is validated by the server.
///
/// # Errors
/// Returns [`CliError::Usage`] for any target outside that grammar.
pub(crate) fn split_target(target: &str) -> Result<(&str, Option<u32>), CliError> {
    let usage = || CliError::Usage(BAD_TARGET.into());
    let Some((name, version)) = target.split_once('@') else {
        return Ok((target, None));
    };
    if name.is_empty() || version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) {
        return Err(usage());
    }
    match version.parse::<u32>() {
        Ok(v) if v >= 1 => Ok((name, Some(v))),
        _ => Err(usage()),
    }
}

/// Reads at most `MAX_PROFILE_JSON_BYTES` from `source`.
///
/// # Errors
/// Returns [`CliError::Usage`] with a fixed message when the source holds more bytes.
fn read_bounded(source: &mut impl Read) -> Result<String, CliError> {
    let mut text = String::new();
    source
        .take(MAX_PROFILE_JSON_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > MAX_PROFILE_JSON_BYTES {
        return Err(CliError::Usage(TOO_LARGE.into()));
    }
    Ok(text)
}

/// Reads the profile JSON from `path`, or from `stdin` when `path` is `-`.
///
/// The read stops one byte past `MAX_PROFILE_JSON_BYTES`, so no input is read unbounded.
pub(crate) fn read_source(path: &str, stdin: &mut impl Read) -> Result<String, CliError> {
    if path == "-" {
        read_bounded(stdin)
    } else {
        read_bounded(&mut std::fs::File::open(path)?)
    }
}

/// Reads an authored prompt from `path`, or from `stdin` when `path` is `-`, and checks it.
///
/// The read stops one byte past `PromptText::MAX_BYTES`. Empty input gives `None`, which
/// clears the prompt. A file that is not UTF-8 is an I/O error.
///
/// # Errors
/// Returns [`CliError::Usage`] with a fixed message for a refused character. An over-long
/// text is [`CliError::Usage`] too, except when the cap falls inside a multibyte character,
/// which is [`CliError::Io`] like any non-UTF-8 input. [`CliError::Io`] also covers a source
/// that cannot be read.
pub(crate) fn read_prompt(
    path: &str,
    stdin: &mut impl Read,
) -> Result<Option<PromptText>, CliError> {
    let limit = PromptText::MAX_BYTES as u64 + 1;
    let mut text = String::new();
    if path == "-" {
        stdin.take(limit).read_to_string(&mut text)?;
    } else {
        std::fs::File::open(path)?
            .take(limit)
            .read_to_string(&mut text)?;
    }
    PromptText::new(&text).map_err(|_| CliError::Usage(BAD_PROMPT.into()))
}

fn parse_stored(content_json: &str) -> Result<Profile, CliError> {
    Profile::from_stored_json(content_json.as_bytes())
        .map_err(|_| CliError::Usage(BAD_STORED.into()))
}

/// Returns `content_json` with its authored prompt replaced by `text`, or cleared for `None`.
///
/// # Errors
/// Returns [`CliError::Usage`] when the stored content cannot be parsed.
pub(crate) fn set_prompt(content_json: &str, text: Option<PromptText>) -> Result<String, CliError> {
    let mut profile = parse_stored(content_json)?;
    profile.authored_prompt = text;
    canonical(&profile)
}

fn canonical(profile: &Profile) -> Result<String, CliError> {
    String::from_utf8(profile.canonical_json()).map_err(|_| CliError::Usage(BAD_RESULT.into()))
}

/// `fleet profile prompt`: reads the latest version, applies `change` to its content and saves
/// the result through `CreateProfile` with `edit` set, so the server keeps the version when the
/// content hash is unchanged and refuses a profile the caller does not own instead of saving a
/// copy under the caller's name. Prints the version. An edit equal to an older version makes
/// that version the latest again.
///
/// Another save between the read and the write is overwritten: the last writer wins.
///
/// A profile that sets `tools` cannot be saved as JSON, so the server refuses it.
///
/// # Errors
/// `CliError::Rpc` when the server refused the change: `PERMISSION_DENIED` for a shared profile
/// owned by another user and `NOT_FOUND` for an unknown name or someone else's private profile.
pub(crate) async fn edit(
    client: &mut ProfilesClient,
    scrub: &Scrub,
    name: String,
    change: impl FnOnce(&str) -> Result<String, CliError>,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let current = client
        .get_profile(GetProfileRequest {
            name: name.clone(),
            version: None,
        })
        .await?
        .into_inner();
    let content_json = change(&current.content_json)?;
    let reply = client
        .create_profile(CreateProfileRequest {
            name,
            content_json,
            content_toml: String::new(),
            edit: true,
        })
        .await?
        .into_inner();
    write_version(out, scrub, &reply)?;
    writeln!(out, "created: {}", if reply.created { "yes" } else { "no" })?;
    Ok(())
}

fn write_version(
    out: &mut impl Write,
    scrub: &Scrub,
    reply: &ProfileVersion,
) -> std::io::Result<()> {
    writeln!(out, "name: {}", scrub.ident(&reply.name))?;
    writeln!(out, "version: {}", reply.version)?;
    writeln!(out, "hash: {}", scrub.ident(&reply.hash))
}

/// `fleet profile create`: sends the raw JSON and prints the stored version.
pub(crate) async fn create(
    client: &mut ProfilesClient,
    scrub: &Scrub,
    name: String,
    content_json: String,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .create_profile(CreateProfileRequest {
            name,
            content_json,
            content_toml: String::new(),
            edit: false,
        })
        .await?
        .into_inner();
    write_version(out, scrub, &reply)?;
    writeln!(out, "created: {}", if reply.created { "yes" } else { "no" })?;
    Ok(())
}

/// `fleet profile list`: one row per profile, following `after_name` to the last page.
#[expect(
    clippy::needless_pass_by_ref_mut,
    reason = "the call site hands over its one client mutably, like create and show"
)]
pub(crate) async fn list(
    client: &mut ProfilesClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    list_pages(
        |after_name| {
            let mut client = client.clone();
            async move {
                Ok(client
                    .list_profiles(ListProfilesRequest {
                        limit: LIST_PAGE,
                        after_name,
                    })
                    .await?
                    .into_inner()
                    .profiles)
            }
        },
        scrub,
        out,
    )
    .await
}

/// Follows pages from `fetch` until an empty one, a page that does not advance, or
/// `MAX_LIST_PAGES`.
async fn list_pages<F, Fut>(
    mut fetch: F,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<Vec<ProfileSummary>, CliError>>,
{
    let mut after_name = None;
    for _ in 0..MAX_LIST_PAGES {
        let page = fetch(after_name.clone()).await?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        if after_name.as_ref().is_some_and(|prev| last.name <= *prev) {
            return Err(CliError::Usage(
                "server returned a profile list that does not advance".into(),
            ));
        }
        for profile in &page {
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}",
                scrub.ident(&profile.name),
                profile.latest_version,
                scrub.ident(&profile.hash),
                scrub.ident(&profile.owner),
                visibility_label(profile.visibility)
            )?;
        }
        after_name = Some(last.name.clone());
    }
    Err(CliError::Usage(TOO_MANY_PAGES.into()))
}

/// `fleet profile show`: canonical content, version and hash of one profile version.
///
/// Prints the version, hash and `used-by`, then the owner, visibility and authored prompt (or
/// `-`), then the canonical content. The
/// server has no per-version job count, so `used-by` prints `-`: the count is unknown, never
/// zero.
pub(crate) async fn show(
    client: &mut ProfilesClient,
    scrub: &Scrub,
    name: String,
    version: Option<u32>,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .get_profile(GetProfileRequest { name, version })
        .await?
        .into_inner();
    write_version(out, scrub, &reply)?;
    writeln!(out, "used-by: -")?;
    write_detail(out, scrub, &reply)?;
    write_content(out, scrub, &reply)?;
    Ok(())
}

/// `fleet profile share` and `unshare`: sets the visibility and prints the result.
///
/// An unknown or not-owned profile is an error and nothing is printed.
pub(crate) async fn set_shared(
    client: &mut ProfilesClient,
    scrub: &Scrub,
    name: String,
    shared: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = if shared {
        client.share_profile(ShareProfileRequest { name }).await
    } else {
        client.unshare_profile(UnshareProfileRequest { name }).await
    }?
    .into_inner();
    writeln!(out, "name: {}", scrub.ident(&reply.name))?;
    writeln!(out, "visibility: {}", visibility_label(reply.visibility))?;
    Ok(())
}

/// The lowercase word for a wire visibility, or `unknown` for any other value.
fn visibility_label(value: i32) -> &'static str {
    match ProfileVisibility::try_from(value) {
        Ok(ProfileVisibility::Private) => "private",
        Ok(ProfileVisibility::Shared) => "shared",
        _ => "unknown",
    }
}

fn write_detail(
    out: &mut impl Write,
    scrub: &Scrub,
    reply: &ProfileVersion,
) -> std::io::Result<()> {
    writeln!(out, "owner: {}", scrub.ident(&reply.owner))?;
    writeln!(out, "visibility: {}", visibility_label(reply.visibility))?;
    let prompt = scrub.ident(&reply.authored_prompt);
    writeln!(
        out,
        "prompt: {}",
        if prompt.is_empty() { "-" } else { &prompt }
    )
}

fn write_content(
    out: &mut impl Write,
    scrub: &Scrub,
    reply: &ProfileVersion,
) -> std::io::Result<()> {
    writeln!(out, "content: {}", scrub.ident(&reply.content_json))
}

/// Local verbs of `fleet profile`: capture, local, diff and rm. None opens a connection.
///
/// Refusals use fixed messages that never echo Target content, paths or ref names: exit 4
/// for a local conflict, exit 5 for refused content.
pub mod local {
    use std::borrow::Cow;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::{self, Write as _};
    use std::io::{ErrorKind, Read, Write};
    use std::path::{Path, PathBuf};

    use fleet_core::profile::projection::{
        self, AGENTS_DIR, CLAUDE_MD, CTX_DIR, CaptureError, FrontmatterGrant, SKILLS_DIR,
        TargetKind, TargetSnapshot, Trust, frontmatter_grants,
    };
    use fleet_core::text::{Cap, sanitise_lines, sanitise_text};
    use fleet_core::{MAX_FILE_BYTES, MAX_TOTAL_BYTES, Profile, ProfileHash, ProfileInvalid};
    use fleet_proto::MAX_PROFILE_JSON_BYTES;
    use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
    use serde::{Deserialize, Serialize};
    use serde_json::{Map, Value};
    use sha2::{Digest, Sha256};

    use crate::CliError;
    use crate::profile_apply::{self, DriftMode, RealFs, Recovered, SwitchOptions};
    use crate::profile_store::{
        AddRef, RefEntry, RefName, Refs, STORE_VAR, Store, StoreError, StoreLock, StoreRoot,
        resolve_store_root,
    };

    /// Finishes every interrupted switch before a store write verb: the one on `target` first,
    /// then every journal that names its Target (ADR-0075).
    ///
    /// # Errors
    ///
    /// Returns the errors of [`profile_apply::recover`] and [`profile_apply::recover_all`].
    pub(crate) fn recover_first(
        store: &Store,
        lock: &StoreLock,
        target: Option<&Path>,
    ) -> Result<(), CliError> {
        if let Some(target) = target {
            profile_apply::recover(&RealFs, store, lock, target)?;
        }
        profile_apply::recover_all(&RealFs, store, lock)?;
        Ok(())
    }

    /// Exit 4: another fleet process holds the store lock.
    pub const LOCK_HELD: &str = "the local profile store is locked by another fleet process";
    /// Exit 4: capture would move an existing ref.
    pub const NAME_TAKEN: &str =
        "a local profile with this name exists: remove it with fleet profile rm first";
    /// Exit 4: rm of a ref that is active on a Target, without `--force`.
    pub const ACTIVE_REF: &str =
        "the local profile is active on a target: pass --force to remove it";
    /// Exit 4: rm of a Baseline, without `--force`.
    pub const BASELINE_REF: &str = "the local profile is a baseline: pass --force to remove it";
    /// Exit 5: a captured text matches a secret pattern. Names no value.
    pub const SECRET: &str =
        "refused: a captured text looks like a secret (the check is best effort)";
    /// Exit 5: the Target exceeds a Profile size or count limit.
    pub const CAP: &str = "refused: the target exceeds a profile size limit";
    /// Exit 5: a captured path or file name is refused or two paths collide.
    pub const HOSTILE_PATH: &str =
        "refused: a captured path is not allowed or collides with another";
    /// Exit 4 when the Target root is a symlink, exit 5 when an entry in it is a symlink or not a
    /// regular file.
    pub const SYMLINK: &str = "refused: the target holds a symbolic link or a special file";
    /// Exit 5: `settings.json` is not JSON, not an object, or repeats a key.
    pub const SETTINGS: &str = "refused: settings.json is not a JSON object without repeated keys";
    /// Exit 5: `CLAUDE.md` holds a malformed managed block.
    pub const MANAGED_BLOCK: &str = "refused: CLAUDE.md holds a malformed managed block";
    /// Exit 5: the captured Profile fails validation for another reason.
    pub const INVALID: &str = "refused: the captured profile is not valid";
    /// Exit 5: a store object, `refs.json` or an active pointer fails verification.
    pub const TAMPERED: &str = "refused: the local profile store failed verification";
    /// Exit 2: `baseline` names the ref captured before the first `use`.
    pub const RESERVED: &str =
        "the name baseline is reserved for the profile captured before the first use";
    /// Exit 1: no ref has the name.
    pub const UNKNOWN_REF: &str = "no local profile has this name";
    /// Exit 1: `diff` without names and no active ref on the Target.
    pub const NO_ACTIVE: &str = "no local profile is active on the target";
    /// Exit 1: the Target is missing or not a directory.
    pub const NOT_DIR: &str = "the target is not a directory";
    /// Exit 2: `HOME` is unset or relative.
    pub const NO_HOME: &str = "HOME must be set to an absolute path";
    /// Exit 5: `use` of a ref whose origin is not this machine, without `--trust`.
    pub const FOREIGN: &str =
        "refused: the profile did not originate on this machine: pass --trust to apply it";
    /// Exit 5: `use` of a Profile with `allow` rules, without `--trust`.
    pub const ALLOW_NEEDS_TRUST: &str =
        "refused: the profile holds allow rules: pass --trust to apply it";
    /// Exit 5: `use` of a Profile whose skill or agent frontmatter sets `allowed-tools`,
    /// without `--trust`.
    pub const ALLOWED_TOOLS_NEEDS_TRUST: &str =
        "refused: a skill or agent frontmatter sets allowed-tools: pass --trust to apply it";
    /// Exit 5: `use` of a Profile whose skill or agent frontmatter sets `permissionMode`,
    /// without `--trust`.
    pub const PERMISSION_MODE_NEEDS_TRUST: &str =
        "refused: a skill or agent frontmatter sets permissionMode: pass --trust to apply it";
    /// Exit 5: `use` of a Profile whose skill or agent frontmatter sets `hooks`, without
    /// `--trust`.
    pub const HOOKS_NEEDS_TRUST: &str =
        "refused: a skill or agent frontmatter sets hooks: pass --trust to apply it";
    /// Exit 5: `use` of a Profile whose skill or agent frontmatter has a key the scan cannot
    /// read, without `--trust`.
    pub const FRONTMATTER_NEEDS_TRUST: &str =
        "refused: a skill or agent frontmatter key is unreadable: pass --trust to apply it";
    /// Exit 1: `restore` on a Target that has no Baseline.
    pub const NO_BASELINE: &str = "no baseline was captured for the target";

    const LOCAL_ORIGIN: &str = "local";
    const NONE: &str = "-";

    const BASELINE: &str = "baseline";
    const SETTINGS_FILE: &str = "settings.json";
    const DEFAULT_TARGET: &str = ".claude";
    const TARGETS_DIR: &str = "targets";
    const ACTIVE_FILE: &str = "active";
    const MAX_WALK_ENTRIES: usize = 1024;
    const MAX_TARGETS: usize = 4096;
    const MAX_ACTIVE_BYTES: usize = 4096;
    const HASH_PREFIX: usize = 12;
    const LABEL_BYTES: usize = 200;
    const CONTEXT_LINES: usize = 3;

    /// The environment the local verbs read, taken once from the variable lookup.
    #[derive(Debug, Clone, Default)]
    pub struct LocalEnv {
        home: Option<String>,
        store: Option<String>,
        xdg_data_home: Option<String>,
        cwd: Option<PathBuf>,
    }

    impl LocalEnv {
        /// Reads `HOME`, `FLEET_PROFILE_STORE` and `XDG_DATA_HOME` through `lookup`.
        ///
        /// The working directory comes from the process and resolves a relative `--target` or
        /// `--store`.
        pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
            Self {
                home: lookup("HOME"),
                store: lookup(STORE_VAR),
                xdg_data_home: lookup("XDG_DATA_HOME"),
                cwd: std::env::current_dir().ok(),
            }
        }
    }

    struct Paths {
        home: PathBuf,
        cwd: PathBuf,
    }

    impl Paths {
        fn new(env: &LocalEnv) -> Result<Self, CliError> {
            let home = env
                .home
                .as_deref()
                .map(PathBuf::from)
                .filter(|h| h.is_absolute())
                .ok_or_else(|| CliError::Usage(NO_HOME.into()))?;
            Ok(Self {
                home,
                cwd: env
                    .cwd
                    .clone()
                    .ok_or_else(|| std::io::Error::other("no working directory"))?,
            })
        }

        fn store_root(&self, env: &LocalEnv, flag: Option<&Path>) -> Result<StoreRoot, CliError> {
            resolve_store_root(
                flag,
                env.store.as_deref().map(std::ffi::OsStr::new),
                env.xdg_data_home.as_deref().map(std::ffi::OsStr::new),
                &self.home,
                &self.cwd,
            )
            .map_err(store_error)
        }

        fn target_input(&self, flag: Option<&Path>) -> PathBuf {
            flag.map_or_else(
                || self.home.join(DEFAULT_TARGET),
                |path| self.cwd.join(path),
            )
        }

        fn target(&self, flag: Option<&Path>) -> Result<PathBuf, CliError> {
            let joined = self.target_input(flag);
            let meta =
                std::fs::symlink_metadata(&joined).map_err(|_| CliError::Refused(NOT_DIR))?;
            if meta.file_type().is_symlink() {
                return Err(CliError::Conflict(SYMLINK));
            }
            if !meta.is_dir() {
                return Err(CliError::Refused(NOT_DIR));
            }
            Ok(std::fs::canonicalize(&joined)?)
        }
    }

    impl From<StoreError> for CliError {
        /// Maps a store failure to its exit class: a held lock is a conflict (4), a failed
        /// verification or a cap is refused content (5), a bad name or root is usage (2).
        fn from(e: StoreError) -> Self {
            match e {
                StoreError::LockHeld => Self::Conflict(LOCK_HELD),
                StoreError::Tampered
                | StoreError::NotRegularFile
                | StoreError::MissingObject
                | StoreError::InvalidRefs => Self::Content(TAMPERED),
                StoreError::TooLarge => Self::Content(CAP),
                StoreError::InvalidRefName
                | StoreError::NotAbsolute
                | StoreError::ForbiddenRoot => Self::Usage(e.to_string()),
                StoreError::Io(kind) => Self::Io(kind.into()),
            }
        }
    }

    /// [`CliError::from`] for a [`StoreError`], kept for `map_err` call sites.
    pub(crate) fn store_error(e: StoreError) -> CliError {
        CliError::from(e)
    }

    pub(crate) fn capture_refusal(e: CaptureError) -> CliError {
        CliError::Content(match e {
            CaptureError::SettingsShape => SETTINGS,
            CaptureError::ManagedBlock => MANAGED_BLOCK,
            CaptureError::Path(_) => HOSTILE_PATH,
            CaptureError::Invalid(ProfileInvalid::SecretLike) => SECRET,
            CaptureError::Invalid(
                ProfileInvalid::TooManyEntries
                | ProfileInvalid::TotalTooLarge
                | ProfileInvalid::FileTooLarge,
            ) => CAP,
            _ => INVALID,
        })
    }

    fn ref_name(raw: &str) -> Result<RefName, CliError> {
        RefName::new(raw).map_err(store_error)
    }

    pub(crate) fn is_reserved(name: &RefName) -> bool {
        name.as_str().eq_ignore_ascii_case(BASELINE)
    }

    pub(crate) fn is_baseline(name: &RefName, entry: &RefEntry) -> bool {
        name.as_str().eq_ignore_ascii_case(BASELINE) || entry.origin == BASELINE
    }

    /// The id of a Target: the lowercase hex sha256 of its canonical absolute path.
    pub fn target_id(target: &Path) -> String {
        let digest = Sha256::digest(target.as_os_str().as_encoded_bytes());
        digest.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }

    /// The active pointer file of a Target: `<store>/targets/<target-id>/active`.
    ///
    /// The file holds `{"name": <ref name>, "hash": <Profile hash>}`.
    pub fn active_path(store: &Path, target: &Path) -> PathBuf {
        store
            .join(TARGETS_DIR)
            .join(target_id(target))
            .join(ACTIVE_FILE)
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WireActive {
        name: String,
        hash: String,
    }

    #[cfg(unix)]
    fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                    .bits()
                    .cast_signed(),
            )
            .open(path)
    }

    #[cfg(not(unix))]
    fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
        std::fs::File::open(path)
    }

    fn read_capped(path: &Path, cap: usize, over: CliError) -> Result<Vec<u8>, CliError> {
        let file = open_no_follow(path).map_err(|_| CliError::Content(SYMLINK))?;
        if !file.metadata()?.is_file() {
            return Err(CliError::Content(SYMLINK));
        }
        let mut bytes = Vec::new();
        file.take(u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() > cap {
            return Err(over);
        }
        Ok(bytes)
    }

    fn read_active(path: &Path) -> Result<Option<(RefName, ProfileHash)>, CliError> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let tampered = || CliError::Content(TAMPERED);
        let bytes = read_capped(path, MAX_ACTIVE_BYTES, tampered()).map_err(|_| tampered())?;
        let Strict(value) = serde_json::from_slice(&bytes).map_err(|_| tampered())?;
        let wire: WireActive = serde_json::from_value(value).map_err(|_| tampered())?;
        let name = RefName::new(&wire.name).map_err(|_| tampered())?;
        let hash = ProfileHash::from_hex(&wire.hash).map_err(|_| tampered())?;
        Ok(Some((name, hash)))
    }

    fn active_anywhere(root: &Path, name: &RefName, hash: &ProfileHash) -> Result<bool, CliError> {
        let entries = match std::fs::read_dir(root.join(TARGETS_DIR)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        for (seen, entry) in entries.enumerate() {
            if seen >= MAX_TARGETS {
                return Err(CliError::Content(TAMPERED));
            }
            let pointer = read_active(&entry?.path().join(ACTIVE_FILE))?;
            if pointer.is_some_and(|(n, h)| n == *name && h == *hash) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    struct Strict(Value);

    impl<'de> Deserialize<'de> for Strict {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(StrictVisitor).map(Strict)
        }
    }

    struct StrictVisitor;

    impl<'de> Visitor<'de> for StrictVisitor {
        type Value = Value;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("JSON without repeated keys")
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
            Ok(Value::Bool(v))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
            Ok(Value::from(v))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
            Ok(Value::from(v))
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
            Ok(Value::from(v))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
            Ok(Value::String(v.to_owned()))
        }

        fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
            Ok(Value::String(v))
        }

        fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
            let mut out = Vec::new();
            while let Some(Strict(v)) = seq.next_element()? {
                out.push(v);
            }
            Ok(Value::Array(out))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            let mut out = Map::new();
            while let Some((key, Strict(v))) = map.next_entry::<String, Strict>()? {
                if out.insert(key, v).is_some() {
                    return Err(de::Error::custom("repeated key"));
                }
            }
            Ok(Value::Object(out))
        }
    }

    #[derive(Default)]
    struct Walk {
        files: BTreeMap<String, Vec<u8>>,
        entries: usize,
        total: usize,
    }

    impl Walk {
        fn visit(&mut self, root: &Path, rel: &str) -> Result<(), CliError> {
            let path = root.join(rel);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            if meta.is_dir() {
                let mut names = Vec::new();
                for entry in std::fs::read_dir(&path)? {
                    let name = entry?.file_name();
                    let name = name.to_str().ok_or(CliError::Content(HOSTILE_PATH))?;
                    self.entries += 1;
                    if self.entries > MAX_WALK_ENTRIES {
                        return Err(CliError::Content(CAP));
                    }
                    names.push(format!("{rel}/{name}"));
                }
                names.sort();
                for child in names {
                    self.visit(root, &child)?;
                }
                return Ok(());
            }
            let bytes = read_capped(&path, MAX_FILE_BYTES, CliError::Content(CAP))?;
            self.total += bytes.len();
            if self.total > MAX_TOTAL_BYTES {
                return Err(CliError::Content(CAP));
            }
            self.files.insert(rel.to_owned(), bytes);
            Ok(())
        }
    }

    fn read_settings(root: &Path) -> Result<Option<Value>, CliError> {
        let path = root.join(SETTINGS_FILE);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let bytes = read_capped(&path, MAX_PROFILE_JSON_BYTES, CliError::Content(CAP))?;
        let Strict(value) =
            serde_json::from_slice(&bytes).map_err(|_| CliError::Content(SETTINGS))?;
        Ok(Some(value))
    }

    fn read_target(root: &Path) -> Result<TargetSnapshot, CliError> {
        let mut walk = Walk::default();
        for area in [CLAUDE_MD, SKILLS_DIR, AGENTS_DIR, CTX_DIR] {
            walk.visit(root, area)?;
        }
        Ok(TargetSnapshot {
            files: walk.files,
            settings: read_settings(root)?,
        })
    }

    fn secret_scanner() -> fleet_core::Redactor {
        fleet_core::Redactor::new(None::<String>)
            .with_installation_tokens()
            .with_box_tokens()
    }

    fn strings(value: &Value, found: &mut dyn FnMut(&str) -> bool) -> bool {
        match value {
            Value::String(s) => found(s),
            Value::Array(items) => items.iter().any(|v| strings(v, found)),
            Value::Object(map) => map.iter().any(|(k, v)| found(k) || strings(v, found)),
            _ => false,
        }
    }

    pub(crate) fn scan_secrets(profile: &Profile) -> Result<(), CliError> {
        let scanner = secret_scanner();
        let value: Value = serde_json::from_slice(&profile.canonical_json())
            .map_err(|_| CliError::Content(INVALID))?;
        let mut hit = |text: &str| matches!(scanner.redact_str(text), Cow::Owned(_));
        if strings(&value, &mut hit) {
            return Err(CliError::Content(SECRET));
        }
        Ok(())
    }

    /// Opens the store a reading verb such as `push` names and reads its refs.
    pub(crate) fn open_refs(
        store: Option<&Path>,
        env: &LocalEnv,
    ) -> Result<(Store, Refs), CliError> {
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, store)?;
        let opened = Store::open(&root).map_err(store_error)?;
        let refs = opened.read_refs().map_err(store_error)?;
        Ok((opened, refs))
    }

    /// Resolves and opens the store without reading `refs.json`.
    pub(crate) fn open_store(store: Option<&Path>, env: &LocalEnv) -> Result<Store, CliError> {
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, store)?;
        Store::open(&root).map_err(store_error)
    }

    /// Parses a ref name, refusing an invalid one as a usage error.
    pub(crate) fn parse_ref(raw: &str) -> Result<RefName, CliError> {
        ref_name(raw)
    }

    /// Reads the hash-verified object `entry` names and re-runs the validation and secret
    /// checks of capture on it.
    pub(crate) fn checked(store: &Store, entry: &RefEntry) -> Result<Profile, CliError> {
        let profile = store.get(&entry.hash).map_err(store_error)?;
        profile
            .validate()
            .map_err(|e| capture_refusal(CaptureError::Invalid(e)))?;
        scan_secrets(&profile)?;
        Ok(profile)
    }

    fn capture_live(target: &Path) -> Result<projection::Captured, CliError> {
        let snapshot = read_target(target)?;
        let captured = projection::capture(TargetKind::User, &snapshot).map_err(capture_refusal)?;
        scan_secrets(&captured.profile)?;
        Ok(captured)
    }

    /// Arguments of `fleet profile capture`.
    #[derive(Debug)]
    pub struct CaptureArgs {
        /// The ref name.
        pub name: String,
        /// The Target directory, `~/.claude` when absent.
        pub target: Option<PathBuf>,
        /// The store root flag.
        pub store: Option<PathBuf>,
        /// Print the result without storing.
        pub dry_run: bool,
    }

    /// `fleet profile capture`: project the Target into a Profile and store it under a new ref.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Content`] for a secret, a cap, a symlink, bad settings or an invalid
    /// Profile, [`CliError::Conflict`] when the name exists or the store is locked, and
    /// [`CliError::Usage`] for a bad or reserved name.
    pub fn capture(
        args: &CaptureArgs,
        env: &LocalEnv,
        out: &mut impl Write,
    ) -> Result<(), CliError> {
        let name = ref_name(&args.name)?;
        if name.as_str().eq_ignore_ascii_case(BASELINE) {
            return Err(CliError::Usage(RESERVED.into()));
        }
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, args.store.as_deref())?;
        let target = paths.target(args.target.as_deref())?;
        let lock = if args.dry_run {
            if root.path().exists() {
                let store = Store::open(&root).map_err(store_error)?;
                if profile_apply::pending(&RealFs, &store, &target)? != Recovered::Nothing {
                    return Err(CliError::Conflict(profile_apply::PENDING));
                }
            }
            None
        } else {
            let store = Store::open(&root).map_err(store_error)?;
            let lock = store.lock().map_err(store_error)?;
            recover_first(&store, &lock, Some(&target))?;
            Some((store, lock))
        };
        let captured = capture_live(&target)?;
        let hash = captured.profile.hash();
        let mut report = String::new();
        for dropped in &captured.dropped {
            let _ = writeln!(
                report,
                "dropped {}: {}",
                dropped.item,
                dropped.reason.message()
            );
        }
        let Some((store, lock)) = lock else {
            let _ = writeln!(report, "would capture {} {hash}", name.as_str());
            out.write_all(report.as_bytes())?;
            return Ok(());
        };
        let label = name.as_str().to_owned();
        let entry = RefEntry {
            hash,
            origin: "local".into(),
            provenance: "capture".into(),
        };
        match store
            .add_ref(&lock, name, &captured.profile, entry)
            .map_err(store_error)?
        {
            AddRef::New => {}
            AddRef::Same | AddRef::NameTaken => return Err(CliError::Conflict(NAME_TAKEN)),
        }
        let _ = writeln!(report, "captured {label} {hash}");
        out.write_all(report.as_bytes())?;
        Ok(())
    }

    pub(crate) fn one_line(text: &str) -> String {
        sanitise_text(
            &fleet_core::Redactor::new(None::<String>),
            text,
            Cap::Bytes(LABEL_BYTES),
        )
        .text
    }

    #[derive(Serialize)]
    struct LocalRow<'a> {
        name: &'a str,
        hash: String,
        origin: String,
        provenance: String,
        active: bool,
    }

    /// `fleet profile local`: list refs, `*` on the one active on the Target.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Content`] when the store or the active pointer fails verification.
    pub fn local(
        target: Option<&Path>,
        store: Option<&Path>,
        json: bool,
        env: &LocalEnv,
        out: &mut impl Write,
    ) -> Result<(), CliError> {
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, store)?;
        let opened = Store::open(&root).map_err(store_error)?;
        let refs = opened.read_refs().map_err(store_error)?;
        let active = match paths.target(target) {
            Ok(target) => read_active(&active_path(root.path(), &target))?,
            Err(_) => None,
        };
        let rows: Vec<LocalRow<'_>> = refs
            .iter()
            .map(|(name, entry)| LocalRow {
                name: name.as_str(),
                hash: entry.hash.to_string(),
                origin: one_line(&entry.origin),
                provenance: one_line(&entry.provenance),
                active: active
                    .as_ref()
                    .is_some_and(|(n, h)| n == name && *h == entry.hash),
            })
            .collect();
        let mut text = String::new();
        if json {
            text = serde_json::to_string_pretty(&rows).map_err(|_| CliError::Content(INVALID))?;
            text.push('\n');
        } else {
            for row in &rows {
                let _ = writeln!(
                    text,
                    "{} {} {} {} {}",
                    if row.active { '*' } else { ' ' },
                    row.name,
                    row.hash.get(..HASH_PREFIX).unwrap_or(&row.hash),
                    row.origin,
                    row.provenance
                );
            }
        }
        out.write_all(text.as_bytes())?;
        Ok(())
    }

    fn view(profile: &Profile) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let Ok(Value::Object(map)) = serde_json::from_slice(&profile.canonical_json()) else {
            return out;
        };
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_default(),
        };
        let files = |v: &Value| -> Vec<(String, String)> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| Some((f.get("path")?.as_str()?.to_owned(), text(f.get("text")?))))
                .collect()
        };
        for (key, value) in &map {
            match key.as_str() {
                "claude_md" => {
                    out.insert(CLAUDE_MD.to_owned(), text(value));
                }
                "context_files" => {
                    for (path, body) in files(value) {
                        out.insert(format!("{CTX_DIR}/{path}"), body);
                    }
                }
                "skills" => {
                    for skill in value.as_array().into_iter().flatten() {
                        let name = skill
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        for (path, body) in files(skill.get("files").unwrap_or(&Value::Null)) {
                            out.insert(format!("{SKILLS_DIR}/{name}/{path}"), body);
                        }
                    }
                }
                "settings" => {
                    for (inner, v) in value.as_object().into_iter().flatten() {
                        out.insert(format!("settings.{inner}"), text(v));
                    }
                }
                _ => {
                    out.insert(key.clone(), text(value));
                }
            }
        }
        out
    }

    fn line_diff(left: &str, right: &str, out: &mut String) {
        let a: Vec<&str> = left.lines().collect();
        let b: Vec<&str> = right.lines().collect();
        let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
        let room = a.len().min(b.len()) - pre;
        let suf = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take(room)
            .take_while(|(x, y)| x == y)
            .count();
        for line in a.iter().take(pre).skip(pre.saturating_sub(CONTEXT_LINES)) {
            let _ = writeln!(out, " {line}");
        }
        for line in a.iter().skip(pre).take(a.len() - pre - suf) {
            let _ = writeln!(out, "-{line}");
        }
        for line in b.iter().skip(pre).take(b.len() - pre - suf) {
            let _ = writeln!(out, "+{line}");
        }
        for line in a.iter().skip(a.len() - suf).take(CONTEXT_LINES) {
            let _ = writeln!(out, " {line}");
        }
    }

    fn render_diff(left: (&str, &Profile), right: (&str, &Profile)) -> String {
        let scanner = secret_scanner();
        let clean = |t: &str| sanitise_lines(&scanner, t, Cap::Bytes(usize::MAX)).text;
        let (lv, rv) = (view(left.1), view(right.1));
        let keys: BTreeSet<&String> = lv.keys().chain(rv.keys()).collect();
        let mut out = String::new();
        for key in keys {
            let (l, r) = (lv.get(key), rv.get(key));
            if l == r {
                continue;
            }
            let key = one_line(key);
            let side = |label: &str, present: bool| {
                if present {
                    format!("{label}/{key}")
                } else {
                    "/dev/null".to_owned()
                }
            };
            let _ = writeln!(out, "--- {}", side(left.0, l.is_some()));
            let _ = writeln!(out, "+++ {}", side(right.0, r.is_some()));
            line_diff(
                &clean(l.map_or("", String::as_str)),
                &clean(r.map_or("", String::as_str)),
                &mut out,
            );
        }
        out
    }

    fn load(store: &Store, refs: &Refs, raw: &str) -> Result<(String, Profile), CliError> {
        let name = ref_name(raw)?;
        let entry = refs.get(&name).ok_or(CliError::Refused(UNKNOWN_REF))?;
        let profile = store.get(&entry.hash).map_err(store_error)?;
        Ok((name.as_str().to_owned(), profile))
    }

    /// Arguments of `fleet profile diff`.
    #[derive(Debug)]
    pub struct DiffArgs {
        /// The left ref; the active ref when absent.
        pub a: Option<String>,
        /// The right ref; the live Target when absent.
        pub b: Option<String>,
        /// The Target directory, `~/.claude` when absent.
        pub target: Option<PathBuf>,
        /// The store root flag.
        pub store: Option<PathBuf>,
    }

    /// `fleet profile diff`: two refs, a ref and the live Target, or the active ref and the
    /// live Target. Text is sanitised before printing.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Refused`] for an unknown name or no active ref, and the capture
    /// refusals when the live Target is read.
    pub fn diff(args: &DiffArgs, env: &LocalEnv, out: &mut impl Write) -> Result<(), CliError> {
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, args.store.as_deref())?;
        let store = Store::open(&root).map_err(store_error)?;
        let refs = store.read_refs().map_err(store_error)?;
        let live = || -> Result<(String, Profile), CliError> {
            let target = paths.target(args.target.as_deref())?;
            Ok(("live".to_owned(), capture_live(&target)?.profile))
        };
        let (left, right) = match (&args.a, &args.b) {
            (Some(a), Some(b)) => (load(&store, &refs, a)?, load(&store, &refs, b)?),
            (Some(a), None) => (load(&store, &refs, a)?, live()?),
            (None, _) => {
                let target = paths.target(args.target.as_deref())?;
                let (name, hash) = read_active(&active_path(root.path(), &target))?
                    .ok_or(CliError::Refused(NO_ACTIVE))?;
                let profile = store.get(&hash).map_err(store_error)?;
                ((name.as_str().to_owned(), profile), live()?)
            }
        };
        let text = render_diff((&left.0, &left.1), (&right.0, &right.1));
        out.write_all(text.as_bytes())?;
        Ok(())
    }

    /// `fleet profile rm`: remove a ref. The active ref and a Baseline need `force`.
    ///
    /// Interrupted switches are finished first. With `dry_run` it takes no lock, runs no
    /// recovery and only prints what it would remove.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Conflict`] for the active ref or a Baseline without `force`, a held
    /// lock or an invalid journal, and [`CliError::Refused`] for an unknown name.
    pub fn rm(
        name: &str,
        store: Option<&Path>,
        force: bool,
        dry_run: bool,
        env: &LocalEnv,
        out: &mut impl Write,
    ) -> Result<(), CliError> {
        let name = ref_name(name)?;
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, store)?;
        let opened = Store::open(&root).map_err(store_error)?;
        let lock = if dry_run {
            None
        } else {
            let lock = opened.lock().map_err(store_error)?;
            recover_first(&opened, &lock, None)?;
            Some(lock)
        };
        let refs = opened.read_refs_for_repair().map_err(store_error)?;
        let entry = refs.get(&name).ok_or(CliError::Refused(UNKNOWN_REF))?;
        if !force {
            if is_baseline(&name, entry) {
                return Err(CliError::Conflict(BASELINE_REF));
            }
            if active_anywhere(root.path(), &name, &entry.hash)? {
                return Err(CliError::Conflict(ACTIVE_REF));
            }
        }
        let Some(lock) = lock else {
            writeln!(out, "would remove {}", name.as_str())?;
            return Ok(());
        };
        let mut kept = Refs::default();
        for (n, e) in refs.iter().filter(|(n, _)| **n != name) {
            kept.insert(n.clone(), e.clone());
        }
        opened.write_refs(&lock, &kept).map_err(store_error)?;
        writeln!(out, "removed {}", name.as_str())?;
        Ok(())
    }

    /// `fleet profile gc`: under the store lock, delete every object that no ref names and no
    /// file under `targets/` mentions, or with `dry_run` only list them.
    ///
    /// Without `dry_run` it finishes interrupted switches first.
    ///
    /// Any 64-digit lowercase hex run in a Target state file (active pointer, Applied manifest,
    /// journal, aside copies) keeps the object of that hash.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Conflict`] for a held lock, and [`CliError::Content`] for invalid
    /// refs, a symlink or special file under `targets/`, or a state file or tree past its cap.
    pub fn gc(
        store: Option<&Path>,
        dry_run: bool,
        env: &LocalEnv,
        out: &mut impl Write,
    ) -> Result<(), CliError> {
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, store)?;
        let opened = Store::open(&root).map_err(store_error)?;
        let lock = opened.lock().map_err(store_error)?;
        if !dry_run {
            recover_first(&opened, &lock, None)?;
        }
        let mut keep: BTreeSet<String> = opened
            .read_refs()
            .map_err(store_error)?
            .iter()
            .map(|(_, entry)| entry.hash.to_string())
            .collect();
        let mut seen = 0;
        state_hashes(&root.path().join(TARGETS_DIR), 0, &mut seen, &mut keep)?;
        for hash in opened.objects().map_err(store_error)? {
            if keep.contains(&hash.to_string()) {
                continue;
            }
            if dry_run {
                writeln!(out, "would remove {hash}")?;
            } else {
                opened.remove_object(&lock, &hash).map_err(store_error)?;
                writeln!(out, "removed {hash}")?;
            }
        }
        Ok(())
    }

    /// Arguments of `fleet profile use`.
    #[derive(Debug, clap::Args)]
    pub struct UseArgs {
        /// Local profile name.
        pub name: String,
        /// Target directory; `~/.claude` when absent. A relative path is resolved once.
        #[arg(long)]
        pub target: Option<PathBuf>,
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        pub store: Option<PathBuf>,
        /// Plan the switch and print it without writing anything.
        #[arg(long)]
        pub dry_run: bool,
        /// On Drift, capture the live target as a new local profile of this name first.
        #[arg(long, value_name = "NAME", conflicts_with = "discard_drift")]
        pub capture_drift: Option<String>,
        /// On Drift, overwrite the drifted files and keys.
        #[arg(long)]
        pub discard_drift: bool,
        /// Apply a profile from another origin, its allow rules and imports outside the target.
        #[arg(long)]
        pub trust: bool,
        /// Compose the pulled Platform layer, and the pulled Box layer of BOX when named, into
        /// CLAUDE.md. Off by default; layers come from `fleet layer pull`.
        #[arg(long, value_name = "BOX", num_args = 0..=1)]
        pub with_layer: Option<Option<String>>,
    }

    /// Arguments of `fleet profile restore`.
    #[derive(Debug, clap::Args)]
    pub struct RestoreArgs {
        /// Target directory; `~/.claude` when absent. A relative path is resolved once.
        #[arg(long)]
        pub target: Option<PathBuf>,
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        pub store: Option<PathBuf>,
        /// Plan the switch and print it without writing anything.
        #[arg(long)]
        pub dry_run: bool,
        /// Apply imports outside the target held in the baseline.
        #[arg(long)]
        pub trust: bool,
    }

    struct Apply<'a> {
        store: &'a Store,
        target: &'a Path,
        name: &'a RefName,
        mode: DriftMode,
        trust: bool,
        dry_run: bool,
        with_layer: Option<WithLayer>,
    }

    struct WithLayer {
        box_ref: Option<RefName>,
    }

    fn layer_line(report: &mut String, layers: Option<&profile_apply::Layers>) {
        let Some(layers) = layers else {
            return;
        };
        let mut names = Vec::new();
        if layers.platform.is_some() {
            names.push("platform");
        }
        if layers.box_layer.is_some() {
            names.push("box");
        }
        if names.is_empty() {
            names.push("none");
        }
        let _ = writeln!(report, "with layers: {}", names.join(", "));
    }

    fn has_allow(profile: &Profile) -> bool {
        !profile.allow.is_empty()
            || profile
                .settings
                .as_ref()
                .and_then(|s| s.permissions.as_ref())
                .is_some_and(|p| !p.allow.is_empty())
    }

    const fn grant_refusal(grant: FrontmatterGrant) -> &'static str {
        match grant {
            FrontmatterGrant::AllowedTools => ALLOWED_TOOLS_NEEDS_TRUST,
            FrontmatterGrant::PermissionMode => PERMISSION_MODE_NEEDS_TRUST,
            FrontmatterGrant::Hooks => HOOKS_NEEDS_TRUST,
            FrontmatterGrant::Unreadable => FRONTMATTER_NEEDS_TRUST,
        }
    }

    fn write_drift(report: &mut String, label: &str, drift: &[String]) {
        for path in drift {
            let _ = writeln!(report, "{label}: {}", one_line(path));
        }
    }

    fn apply(job: &Apply<'_>, out: &mut impl Write) -> Result<(), CliError> {
        let lock = if job.dry_run {
            None
        } else {
            Some(job.store.lock().map_err(store_error)?)
        };
        let refs = job.store.read_refs().map_err(store_error)?;
        let entry = refs.get(job.name).ok_or(CliError::Refused(UNKNOWN_REF))?;
        let profile = checked(job.store, entry)?;
        let foreign = entry.origin != LOCAL_ORIGIN && entry.origin != BASELINE;
        if !job.trust && foreign {
            return Err(CliError::Content(FOREIGN));
        }
        if !job.trust && has_allow(&profile) {
            return Err(CliError::Content(ALLOW_NEEDS_TRUST));
        }
        if !job.trust
            && let Some(grant) = frontmatter_grants(&profile).first()
        {
            return Err(CliError::Content(grant_refusal(*grant)));
        }
        let trust = if job.trust {
            Trust::Trusted
        } else {
            Trust::Untrusted
        };
        let pulled = job
            .with_layer
            .as_ref()
            .map(|ask| {
                crate::layer::pulled(job.store, profile.platform_layer, ask.box_ref.as_ref())
            })
            .transpose()?;
        let (layers, shown) = match pulled {
            Some(pulled) => (Some(pulled.layers), pulled.report),
            None => (None, String::new()),
        };
        let options = SwitchOptions {
            mode: job.mode.clone(),
            layers,
        };
        let label = job.name.as_str();
        let mut report = String::new();
        if foreign {
            report.push_str(&render_diff(
                ("none", &Profile::default()),
                (label, &profile),
            ));
        }
        let Some(lock) = lock else {
            let preview = profile_apply::preview_layered(
                &RealFs, job.store, job.target, job.name, trust, &options,
            )
            .inspect_err(|e| drift_refused(job, e, out))?;
            write_drift(&mut report, "drift", &preview.drift);
            if let (DriftMode::Capture(new), false) = (&job.mode, preview.drift.is_empty()) {
                let _ = writeln!(report, "would capture {}", new.as_str());
            }
            if preview.first {
                let _ = writeln!(report, "would capture a baseline");
            }
            layer_line(&mut report, options.layers.as_ref());
            report.push_str(&shown);
            let _ = writeln!(report, "would use {label} {}", preview.hash);
            out.write_all(report.as_bytes())?;
            return Ok(());
        };
        let applied = profile_apply::switch_layered(
            &RealFs, job.store, &lock, job.target, job.name, trust, &options,
        )
        .inspect_err(|e| drift_refused(job, e, out))?;
        if let (DriftMode::Capture(new), Some(hash)) = (&job.mode, applied.captured) {
            let _ = writeln!(report, "captured {} {hash}", new.as_str());
        }
        layer_line(&mut report, options.layers.as_ref());
        report.push_str(&shown);
        let _ = writeln!(report, "using {label} {}", applied.hash);
        out.write_all(report.as_bytes())?;
        Ok(())
    }

    fn drift_refused(job: &Apply<'_>, e: &CliError, out: &mut impl Write) {
        if !matches!(e, CliError::Conflict(m) if *m == profile_apply::DRIFT) {
            return;
        }
        if let Ok(drift) = profile_apply::drifted_paths(&RealFs, job.store, job.target) {
            let mut report = String::new();
            write_drift(&mut report, "drift", &drift);
            let _ = out.write_all(report.as_bytes());
        }
    }

    /// `fleet profile use`: apply a Local ref to the Target through the journaled switch.
    ///
    /// A ref whose origin is not `local` or a Baseline, or a Profile with `allow` rules, needs
    /// `trust`. A foreign Profile is printed in full, sanitised, before it is applied. On a
    /// Drift refusal the drifted paths are printed, sanitised, never their content.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Conflict`] for Drift, a held lock, an unowned collision, a taken
    /// capture name or a pending journal on a dry run, [`CliError::Content`] for a missing
    /// `--trust`, a secret, a cap or a refused plan, [`CliError::Refused`] for an unknown ref,
    /// and [`CliError::Usage`] for a bad or reserved name.
    pub fn use_ref(args: &UseArgs, env: &LocalEnv, out: &mut impl Write) -> Result<(), CliError> {
        let name = ref_name(&args.name)?;
        let mode = match (&args.capture_drift, args.discard_drift) {
            (Some(raw), _) => {
                let new = ref_name(raw)?;
                if is_reserved(&new) {
                    return Err(CliError::Usage(RESERVED.into()));
                }
                DriftMode::Capture(new)
            }
            (None, true) => DriftMode::Discard,
            (None, false) => DriftMode::Refuse,
        };
        let with_layer = match &args.with_layer {
            None => None,
            Some(raw) => Some(WithLayer {
                box_ref: raw.as_deref().map(crate::layer::use_box_name).transpose()?,
            }),
        };
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, args.store.as_deref())?;
        let target = paths.target(args.target.as_deref())?;
        let store = Store::open(&root).map_err(store_error)?;
        apply(
            &Apply {
                store: &store,
                target: &target,
                name: &name,
                mode,
                trust: args.trust,
                dry_run: args.dry_run,
                with_layer,
            },
            out,
        )
    }

    /// `fleet profile restore`: `use` of the Baseline captured for the Target.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Refused`] with [`NO_BASELINE`] when the Target has none, and the
    /// errors of [`use_ref`] otherwise.
    pub fn restore(
        args: &RestoreArgs,
        env: &LocalEnv,
        out: &mut impl Write,
    ) -> Result<(), CliError> {
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, args.store.as_deref())?;
        let target = paths.target(args.target.as_deref())?;
        let store = Store::open(&root).map_err(store_error)?;
        let id = target_id(&target);
        let refs = store.read_refs().map_err(store_error)?;
        let name = refs
            .iter()
            .find(|(_, e)| e.origin == BASELINE && e.provenance == id)
            .map(|(n, _)| n.clone())
            .ok_or(CliError::Refused(NO_BASELINE))?;
        apply(
            &Apply {
                store: &store,
                target: &target,
                name: &name,
                mode: DriftMode::Refuse,
                trust: args.trust,
                dry_run: args.dry_run,
                with_layer: None,
            },
            out,
        )
    }

    /// `fleet profile current`: the Active ref of the Target, its hash, origin and provenance,
    /// and the drifted paths. Text is sanitised; file content is never printed.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Refused`] with [`NO_ACTIVE`] when no ref is active, and
    /// [`CliError::Content`] for a tampered pointer, manifest or store.
    pub fn current(
        target: Option<&Path>,
        store: Option<&Path>,
        env: &LocalEnv,
        out: &mut impl Write,
    ) -> Result<(), CliError> {
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, store)?;
        let target = paths.target(target)?;
        let opened = Store::open(&root).map_err(store_error)?;
        let (name, hash) =
            read_active(&active_path(root.path(), &target))?.ok_or(CliError::Refused(NO_ACTIVE))?;
        let refs = opened.read_refs().map_err(store_error)?;
        let entry = refs.get(&name).filter(|e| e.hash == hash);
        let drift = profile_apply::drifted_paths(&RealFs, &opened, &target)?;
        let mut report = String::new();
        let _ = writeln!(report, "ref: {}", name.as_str());
        let _ = writeln!(report, "hash: {hash}");
        let _ = writeln!(
            report,
            "origin: {}",
            entry.map_or_else(|| NONE.to_owned(), |e| one_line(&e.origin))
        );
        let _ = writeln!(
            report,
            "provenance: {}",
            entry.map_or_else(|| NONE.to_owned(), |e| one_line(&e.provenance))
        );
        if drift.is_empty() {
            let _ = writeln!(report, "drift: none");
        }
        write_drift(&mut report, "drift", &drift);
        out.write_all(report.as_bytes())?;
        Ok(())
    }

    /// `fleet profile recover`: under the store lock, finish or roll back an interrupted
    /// switch on the Target and print what happened. With `dry_run` it takes no lock, writes
    /// nothing and prints what it would do.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Conflict`] for a held lock or an invalid journal, which is kept.
    pub fn recover(
        target: Option<&Path>,
        store: Option<&Path>,
        dry_run: bool,
        env: &LocalEnv,
        out: &mut impl Write,
    ) -> Result<(), CliError> {
        let paths = Paths::new(env)?;
        let root = paths.store_root(env, store)?;
        let target = paths.target(target)?;
        let opened = Store::open(&root).map_err(store_error)?;
        if dry_run {
            let word = match profile_apply::pending(&RealFs, &opened, &target)? {
                Recovered::Nothing => "nothing",
                Recovered::RolledBack => "roll back",
                Recovered::RolledForward => "roll forward",
            };
            writeln!(out, "would recover: {word}")?;
            return Ok(());
        }
        let lock = opened.lock().map_err(store_error)?;
        let done = profile_apply::recover(&RealFs, &opened, &lock, &target)?;
        let word = match done {
            Recovered::Nothing => "nothing",
            Recovered::RolledBack => "rolled back",
            Recovered::RolledForward => "rolled forward",
        };
        writeln!(out, "recovered: {word}")?;
        Ok(())
    }

    const MAX_STATE_ENTRIES: usize = 65_536;
    const MAX_STATE_DEPTH: usize = 8;
    const HASH_HEX: usize = 64;

    fn state_hashes(
        dir: &Path,
        depth: usize,
        seen: &mut usize,
        keep: &mut BTreeSet<String>,
    ) -> Result<(), CliError> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if depth == 0 && e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            *seen += 1;
            if *seen > MAX_STATE_ENTRIES || depth >= MAX_STATE_DEPTH {
                return Err(CliError::Content(CAP));
            }
            let path = entry?.path();
            let kind = std::fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                state_hashes(&path, depth + 1, seen, keep)?;
            } else if kind.is_file() {
                hex_runs(&read_state(&path)?, keep);
            } else {
                return Err(CliError::Content(TAMPERED));
            }
        }
        Ok(())
    }

    fn read_state(path: &Path) -> Result<Vec<u8>, CliError> {
        let cap = u64::try_from(MAX_PROFILE_JSON_BYTES).map_err(|_| CliError::Content(CAP))?;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(cap + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_PROFILE_JSON_BYTES {
            return Err(CliError::Content(CAP));
        }
        Ok(bytes)
    }

    fn hex_runs(bytes: &[u8], keep: &mut BTreeSet<String>) {
        for run in bytes.split(|b| !matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            if run.len() == HASH_HEX {
                keep.insert(String::from_utf8_lossy(run).into_owned());
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use fleet_core::profile::local_path::LocalPathRefusal;

        #[test]
        fn a_relative_target_resolves_against_the_injected_cwd() {
            let home = tempfile::tempdir().unwrap();
            let cwd = tempfile::tempdir().unwrap();
            std::fs::create_dir(cwd.path().join("t")).unwrap();
            let env = LocalEnv {
                home: Some(home.path().to_str().unwrap().to_owned()),
                cwd: Some(cwd.path().to_path_buf()),
                ..LocalEnv::default()
            };
            let target = Paths::new(&env)
                .unwrap()
                .target(Some(Path::new("t")))
                .unwrap();
            assert_eq!(target, std::fs::canonicalize(cwd.path().join("t")).unwrap());
        }

        fn shown(e: &CliError) -> (u8, String) {
            (e.exit_code(), e.to_string())
        }

        #[test]
        fn a_capture_path_collision_is_refused_content() {
            let e = capture_refusal(CaptureError::Path(LocalPathRefusal::CaseCollision));
            assert_eq!(shown(&e), (5, HOSTILE_PATH.to_owned()));
        }

        #[test]
        fn a_kind_mismatch_is_reported_as_invalid() {
            let e = capture_refusal(CaptureError::KindMismatch);
            assert_eq!(shown(&e), (5, INVALID.to_owned()));
        }

        #[test]
        fn a_store_object_failing_its_hash_is_refused_content() {
            for e in [
                StoreError::Tampered,
                StoreError::NotRegularFile,
                StoreError::MissingObject,
                StoreError::InvalidRefs,
            ] {
                assert_eq!(shown(&store_error(e)), (5, TAMPERED.to_owned()));
            }
            assert_eq!(
                shown(&store_error(StoreError::TooLarge)),
                (5, CAP.to_owned())
            );
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_non_utf8_file_name_is_refused_content() {
            use std::os::unix::ffi::OsStrExt;
            let Ok(dir) = tempfile::tempdir() else {
                panic!("tempdir");
            };
            let name = std::ffi::OsStr::from_bytes(b"fleet-ctx/\xff.md");
            let _ = std::fs::create_dir(dir.path().join("fleet-ctx"));
            let _ = std::fs::write(dir.path().join(name), b"x");
            let e = read_target(dir.path()).err();
            assert_eq!(e.as_ref().map(shown), Some((5, HOSTILE_PATH.to_owned())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_name_has_no_version() {
        assert_eq!(split_target("alpha").ok(), Some(("alpha", None)));
    }

    #[test]
    fn a_version_suffix_is_split_off() {
        assert_eq!(split_target("alpha@3").ok(), Some(("alpha", Some(3))));
        assert_eq!(split_target("a@10").ok(), Some(("a", Some(10))));
    }

    #[test]
    fn malformed_suffixes_are_usage_errors() {
        for bad in [
            "a@",
            "a@x",
            "a@0",
            "@1",
            "a@1@2",
            "a@-1",
            "a@+1",
            "a@1.5",
            "a@99999999999",
        ] {
            let err = split_target(bad).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad}");
            assert!(!err.to_string().contains(bad), "{bad}");
        }
    }

    #[test]
    fn dash_reads_stdin_and_a_path_reads_the_file() {
        let mut stdin = &b"{\"a\":1}"[..];
        assert_eq!(
            read_source("-", &mut stdin).ok().as_deref(),
            Some("{\"a\":1}")
        );
        assert!(read_source("/nonexistent/p.json", &mut &b""[..]).is_err());
    }

    #[test]
    fn exactly_the_cap_passes_and_one_more_byte_fails() {
        let cap = MAX_PROFILE_JSON_BYTES;
        let at = vec![b'a'; cap];
        assert_eq!(read_bounded(&mut &at[..]).unwrap().len(), cap);
        let over = vec![b'a'; cap + 1];
        let err = read_bounded(&mut &over[..]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(matches!(err, CliError::Usage(_)));
    }

    #[test]
    fn an_over_cap_stdin_is_a_usage_error() {
        let over = vec![b'a'; MAX_PROFILE_JSON_BYTES + 1];
        let err = read_source("-", &mut &over[..]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }

    #[tokio::test]
    async fn a_pager_that_never_ends_stops_at_the_page_cap() {
        let mut calls = 0usize;
        let mut out = Vec::new();
        let err = list_pages(
            |after| {
                calls += 1;
                let next = after.map_or(0, |n| n.parse::<usize>().unwrap() + 1);
                std::future::ready(Ok(vec![ProfileSummary {
                    name: format!("{next:08}"),
                    latest_version: 1,
                    hash: String::new(),
                    ..ProfileSummary::default()
                }]))
            },
            &Scrub::default(),
            &mut out,
        )
        .await
        .unwrap_err();
        assert_eq!(calls, MAX_LIST_PAGES);
        assert!(!matches!(err, CliError::Io(_)));
        assert_eq!(err.to_string(), TOO_MANY_PAGES);
    }

    const TOKEN: &str = "client-token-0123456789";

    fn detail_text(set: impl FnOnce(&mut ProfileVersion)) -> String {
        let mut reply = ProfileVersion::default();
        set(&mut reply);
        let mut out = Vec::new();
        write_detail(&mut out, &Scrub::new(Some(TOKEN)), &reply).expect("write to a Vec");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn detail_prints_owner_visibility_and_prompt() {
        let text = detail_text(|r| {
            r.owner = "alice".into();
            r.visibility = ProfileVisibility::Shared as i32;
            r.authored_prompt = "do it".into();
        });
        assert_eq!(text, "owner: alice\nvisibility: shared\nprompt: do it\n");
    }

    #[test]
    fn detail_marks_an_empty_prompt_with_a_dash() {
        let text = detail_text(|r| r.visibility = ProfileVisibility::Private as i32);
        assert_eq!(text, "owner: \nvisibility: private\nprompt: -\n");
    }

    #[test]
    fn detail_fields_are_scrubbed_of_the_token() {
        let text = detail_text(|r| {
            r.owner = laden();
            r.authored_prompt = laden();
        });
        assert!(!text.contains(TOKEN), "{text}");
        assert_eq!(text.matches("v-[REDACTED]").count(), 2, "{text}");
    }

    #[test]
    fn visibility_labels() {
        assert_eq!(
            visibility_label(ProfileVisibility::Private as i32),
            "private"
        );
        assert_eq!(visibility_label(ProfileVisibility::Shared as i32), "shared");
        assert_eq!(visibility_label(0), "unknown");
        assert_eq!(visibility_label(99), "unknown");
    }

    fn laden() -> String {
        format!("v-{TOKEN}")
    }

    fn version_text(set: impl FnOnce(&mut ProfileVersion)) -> String {
        let mut reply = ProfileVersion {
            name: "n".into(),
            hash: "h".into(),
            ..ProfileVersion::default()
        };
        set(&mut reply);
        let mut out = Vec::new();
        write_version(&mut out, &Scrub::new(Some(TOKEN)), &reply).expect("write to a Vec");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn profile_version_name_is_scrubbed_of_the_token() {
        let text = version_text(|r| r.name = laden());
        assert!(text.contains("name: v-[REDACTED]\n"), "{text}");
    }

    #[test]
    fn profile_version_hash_is_scrubbed_of_the_token() {
        let text = version_text(|r| r.hash = laden());
        assert!(text.contains("hash: v-[REDACTED]\n"), "{text}");
    }

    #[tokio::test]
    async fn profile_list_name_hash_and_owner_are_scrubbed_of_the_token() {
        let mut done = false;
        let mut out = Vec::new();
        list_pages(
            |_| {
                let page = if done {
                    vec![]
                } else {
                    vec![ProfileSummary {
                        name: laden(),
                        latest_version: 1,
                        hash: laden(),
                        owner: laden(),
                        ..ProfileSummary::default()
                    }]
                };
                done = true;
                std::future::ready(Ok(page))
            },
            &Scrub::new(Some(TOKEN)),
            &mut out,
        )
        .await
        .expect("list");
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(
            text,
            "v-[REDACTED]\t1\tv-[REDACTED]\tv-[REDACTED]\tunknown\n"
        );
    }

    #[test]
    fn profile_show_content_is_scrubbed_of_the_token() {
        let reply = ProfileVersion {
            content_json: format!("{{\"k\":\"{TOKEN}\"}}"),
            ..ProfileVersion::default()
        };
        let mut out = Vec::new();
        write_content(&mut out, &Scrub::new(Some(TOKEN)), &reply).expect("write to a Vec");
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(text, "content: {\"k\":\"[REDACTED]\"}\n");
    }
}
