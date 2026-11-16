//! `fleet profile pull`: reads a server Profile with `GetProfile`, verifies it with the shared
//! [`fleet_core::profile::pull`] and stores it under a Local ref.
//!
//! The local name and the store are checked before the connection opens. The object and the ref
//! are written only after every check passes, so a refusal stores nothing. Server failures map to
//! fixed messages that echo no server text.

use std::fmt::Write as _;
use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use fleet_core::profile::pull::{
    self as core_pull, Fetched, ProfilePin, ProfileSource, PullError, Pulled, SnapshotPolicy,
    SourceError,
};
use fleet_proto::v1::GetProfileRequest;
use tonic::Code;

use super::UNAUTHENTICATED;
use crate::CliError;
use crate::profile::ProfilesClient;
use crate::profile::local::{self, LocalEnv, NAME_TAKEN, RESERVED};
use crate::profile_store::{AddRef, PulledOrigin, RefEntry, RefName, RefreshRef, Store};

/// Exit 1: `GetProfile` answered `NOT_FOUND`: the name or version is absent, or the Profile is
/// another User's private one.
pub const NOT_FOUND: &str = "no server profile with this name and version is visible to this token";
/// Exit 1: `GetProfile` answered `PERMISSION_DENIED`: the token's scope does not cover profiles.
pub const PULL_PERMISSION_DENIED: &str =
    "the server refused the pull: this token may not read profiles";
/// Exit 1: `GetProfile` answered `UNAVAILABLE`: the server is unreachable, its storage failed, or
/// it could not read the stored version.
pub const PULL_UNAVAILABLE: &str =
    "the server is unavailable or could not read the stored profile: retry the pull";
/// Exit 1: `GetProfile` answered `INVALID_ARGUMENT`: the name is invalid, or the stored version
/// holds content the server no longer serves.
pub const PULL_REJECTED: &str =
    "the server refused the profile name or the stored profile as invalid";
/// Exit 1: any other server failure.
pub const PULL_FAILED: &str = "the server failed the pull";
/// Exit 5: the reply exceeds the message cap or its Profile exceeds the Profile JSON cap.
pub const REPLY_OVERSIZED: &str = "refused: the server reply exceeds the profile size limit";
/// Exit 5: the Profile hash differs from the reply hash, or the reply hash is malformed.
pub const HASH_MISMATCH: &str =
    "refused: the pulled profile does not match the hash the server reported";
/// Exit 5: the reply bytes are not the canonical JSON of the Profile they encode.
pub const NOT_CANONICAL: &str = "refused: the pulled profile bytes are not canonical";
/// Exit 5: a refresh served a version at or below the stored one, a rollback or a replay.
pub const STALE: &str = "refused: the server version is not newer than the stored pulled ref";
/// Exit 5: the reply bytes are not a Profile: bad JSON, a repeated key or an unknown field.
pub const MALFORMED: &str = "refused: the pulled profile is not valid profile JSON";
/// Exit 5: the shared validator refused the Profile.
pub const PULL_INVALID: &str = "refused: the pulled profile fails validation";
/// Exit 5: the strict path guard refused a path or skill name.
pub const PULL_PATH: &str =
    "refused: a pulled path or skill name is not allowed or collides with another";
/// Exit 5: the reply names another Profile or version than the one requested.
pub const WRONG_PROFILE: &str =
    "refused: the server returned a profile other than the one requested";
/// Usage: the version after `@` is not a positive decimal number.
pub const BAD_VERSION: &str = "the version after @ must be a positive number";
/// Usage: the server name before `@` is empty.
pub const NO_NAME: &str = "the server profile name is empty";

/// Provenance of a pulled ref.
pub const PROVENANCE: &str = "pull";

/// Arguments of `fleet profile pull`.
#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("batch_pick").multiple(false)))]
pub struct PullArgs {
    /// Server profile name, with `@<version>` for one version; the latest when absent.
    #[arg(
        required_unless_present_any = ["all", "from_batch"],
        conflicts_with_all = ["all", "from_batch"]
    )]
    pub name: Option<String>,
    /// Pull the latest version of every server profile this token can read.
    #[arg(long)]
    pub all: bool,
    /// Pull the Profile a Job of this Batch pins; needs `--job` or `--profile`.
    #[arg(
        long,
        value_name = "BATCH_ID",
        conflicts_with = "all",
        requires = "batch_pick"
    )]
    pub from_batch: Option<String>,
    /// With `--from-batch`: the Job whose pinned Profile to pull.
    #[arg(
        long,
        value_name = "JOB_ID",
        group = "batch_pick",
        requires = "from_batch"
    )]
    pub job: Option<String>,
    /// With `--from-batch`: the pinned Profile name to pull.
    #[arg(
        long,
        value_name = "NAME",
        group = "batch_pick",
        requires = "from_batch"
    )]
    pub profile: Option<String>,
    /// Local profile name; the server name when absent.
    #[arg(long = "as", value_name = "LOCAL_NAME", conflicts_with = "all")]
    pub as_name: Option<String>,
    /// Store root; beats `FLEET_PROFILE_STORE`.
    #[arg(long)]
    pub store: Option<PathBuf>,
    /// Fetch and verify, print what would be stored and store nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// A checked pull request and the store it writes to.
#[derive(Debug)]
pub struct Prepared {
    server: String,
    version: Option<u32>,
    local: RefName,
    store: Store,
}

/// Parses `name[@version]` and the local name and opens the store. Nothing is sent.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for an empty name, a bad version or a bad or reserved local
/// name, and [`CliError::Content`] for a store that fails verification.
pub fn prepare(args: &PullArgs, env: &LocalEnv) -> Result<Prepared, CliError> {
    let raw = args.name.as_deref().unwrap_or_default();
    let (server, version) = match raw.rsplit_once('@') {
        Some((name, raw)) => (name, Some(parse_version(raw)?)),
        None => (raw, None),
    };
    if server.is_empty() {
        return Err(CliError::Usage(NO_NAME.into()));
    }
    let local = local::parse_ref(args.as_name.as_deref().unwrap_or(server))?;
    if local::is_reserved(&local) {
        return Err(CliError::Usage(RESERVED.into()));
    }
    let (store, _) = local::open_refs(args.store.as_deref(), env)?;
    Ok(Prepared {
        server: server.to_owned(),
        version,
        local,
        store,
    })
}

fn parse_version(raw: &str) -> Result<u32, CliError> {
    raw.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| raw.parse::<u32>().ok())
        .flatten()
        .filter(|v| *v > 0)
        .ok_or_else(|| CliError::Usage(BAD_VERSION.into()))
}

struct GetProfileSource {
    client: ProfilesClient,
    request: GetProfileRequest,
    code: Mutex<Option<Code>>,
    owner: Mutex<String>,
}

impl GetProfileSource {
    fn code(&self) -> Option<Code> {
        self.code.lock().ok().and_then(|code| *code)
    }

    fn owner(&self) -> String {
        self.owner.lock().map(|o| o.clone()).unwrap_or_default()
    }
}

impl ProfileSource for GetProfileSource {
    type Body = Cursor<Vec<u8>>;

    fn fetch(&self) -> impl Future<Output = Result<Fetched<Self::Body>, SourceError>> + Send {
        let mut client = self.client.clone();
        let request = self.request.clone();
        async move {
            match client.get_profile(request).await {
                Ok(reply) => {
                    let reply = reply.into_inner();
                    if let Ok(mut owner) = self.owner.lock() {
                        *owner = reply.owner;
                    }
                    Ok(Fetched {
                        pin: ProfilePin {
                            name: reply.name,
                            version: reply.version,
                            hash: reply.hash,
                        },
                        body: Cursor::new(reply.content_json.into_bytes()),
                        snapshot: Vec::new(),
                    })
                }
                Err(status) => {
                    if let Ok(mut code) = self.code.lock() {
                        *code = Some(status.code());
                    }
                    Err(match status.code() {
                        Code::NotFound => SourceError::NotFound,
                        Code::PermissionDenied => SourceError::PermissionDenied,
                        _ => SourceError::Unavailable,
                    })
                }
            }
        }
    }
}

pub(super) fn status_refusal(code: Code) -> CliError {
    match code {
        Code::ResourceExhausted | Code::OutOfRange => CliError::Content(REPLY_OVERSIZED),
        Code::NotFound => CliError::Refused(NOT_FOUND),
        Code::PermissionDenied => CliError::Refused(PULL_PERMISSION_DENIED),
        Code::Unavailable => CliError::Refused(PULL_UNAVAILABLE),
        Code::InvalidArgument => CliError::Refused(PULL_REJECTED),
        Code::Unauthenticated => CliError::Refused(UNAUTHENTICATED),
        _ => CliError::Refused(PULL_FAILED),
    }
}

fn pull_refusal(err: PullError, code: Option<Code>) -> CliError {
    match (err, code) {
        (PullError::NotFound | PullError::PermissionDenied | PullError::Unavailable, Some(c)) => {
            status_refusal(c)
        }
        (PullError::NotFound, None) => CliError::Refused(NOT_FOUND),
        (PullError::PermissionDenied, None) => CliError::Refused(PULL_PERMISSION_DENIED),
        (PullError::Unavailable, None) => CliError::Refused(PULL_UNAVAILABLE),
        (PullError::TooLarge, _) => CliError::Content(REPLY_OVERSIZED),
        (PullError::RefHash | PullError::HashMismatch, _) => CliError::Content(HASH_MISMATCH),
        (PullError::NotCanonical, _) => CliError::Content(NOT_CANONICAL),
        (PullError::PinMismatch, _) => CliError::Content(WRONG_PROFILE),
        (PullError::Invalid(_), _) => CliError::Content(PULL_INVALID),
        (PullError::Path(_), _) => CliError::Content(PULL_PATH),
        _ => CliError::Content(MALFORMED),
    }
}

fn origin(server_url: &str, owner: &str, pulled: &Pulled) -> PulledOrigin {
    PulledOrigin::new(
        local::one_line(server_url),
        local::one_line(owner),
        local::one_line(&pulled.pin.name),
        pulled.pin.version,
    )
}

/// One Profile to pull and where it lands.
#[derive(Debug)]
pub(crate) struct Item<'a> {
    pub(crate) server: &'a str,
    pub(crate) version: Option<u32>,
    pub(crate) local: &'a RefName,
    pub(crate) store: &'a Store,
    /// The pin the reply must equal, from a Batch Job; `None` takes any version served.
    pub(crate) pin: Option<&'a ProfilePin>,
    /// Provenance recorded on the ref.
    pub(crate) provenance: &'a str,
    /// Move an existing pulled ref of the same server, owner and name to a newer version instead
    /// of refusing the name.
    pub(crate) refresh: bool,
}

/// `fleet profile pull`: pulls the one Profile `prepared` names with [`fetch`].
pub(crate) async fn pull(
    client: ProfilesClient,
    server_url: &str,
    prepared: Prepared,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let item = Item {
        server: &prepared.server,
        version: prepared.version,
        local: &prepared.local,
        store: &prepared.store,
        pin: None,
        provenance: PROVENANCE,
        refresh: false,
    };
    fetch(client, server_url, &item, dry_run, out).await
}

/// Fetches the Profile with `GetProfile`, runs the shared pull with no snapshot allowed and
/// the item pin as the expected one, checks the reply names the requested Profile and version,
/// and stores the object under its Profile hash and the ref under the local name. Prints the
/// result; with `dry_run` stores nothing.
pub(crate) async fn fetch(
    client: ProfilesClient,
    server_url: &str,
    prepared: &Item<'_>,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let source = GetProfileSource {
        client,
        request: GetProfileRequest {
            name: prepared.server.to_owned(),
            version: prepared.version,
        },
        code: Mutex::new(None),
        owner: Mutex::new(String::new()),
    };
    let pulled = core_pull::pull(&source, prepared.pin, SnapshotPolicy::Refuse)
        .await
        .map_err(|e| match (e, prepared.pin) {
            (PullError::PinMismatch | PullError::RefHash, Some(_)) => {
                CliError::Content(super::batch::PIN_MISMATCH)
            }
            (e, _) => pull_refusal(e, source.code()),
        })?;
    if pulled.pin.name != prepared.server
        || prepared.version.is_some_and(|v| v != pulled.pin.version)
    {
        return Err(CliError::Content(WRONG_PROFILE));
    }
    let mut text = String::new();
    let label = prepared.local.as_str().to_owned();
    if dry_run {
        let _ = writeln!(
            text,
            "would pull {}@{} as {label} {}",
            local::one_line(&pulled.pin.name),
            pulled.pin.version,
            pulled.hash
        );
        out.write_all(text.as_bytes())?;
        return Ok(());
    }
    let stored = store(
        prepared,
        &pulled,
        &origin(server_url, &source.owner(), &pulled),
    )?;
    let _ = writeln!(text, "local: {label}");
    let _ = writeln!(text, "name: {}", local::one_line(&pulled.pin.name));
    let _ = writeln!(text, "version: {}", pulled.pin.version);
    let _ = writeln!(text, "hash: {}", pulled.hash);
    let _ = writeln!(text, "stored: {}", if stored { "yes" } else { "no" });
    out.write_all(text.as_bytes())?;
    Ok(())
}

/// Stores the pulled object and its ref under the store lock, after it finishes every
/// interrupted switch (ADR-0075). With `refresh`, the ref moves
/// through [`Store::refresh_pulled_ref`]; without it, an existing ref of another entry refuses
/// the name.
fn store(prepared: &Item<'_>, pulled: &Pulled, origin: &PulledOrigin) -> Result<bool, CliError> {
    let store = prepared.store;
    let name = prepared.local.clone();
    let lock = store.lock().map_err(local::store_error)?;
    local::recover_first(store, &lock, None)?;
    if prepared.refresh {
        return match store
            .refresh_pulled_ref(
                &lock,
                name,
                &pulled.profile,
                pulled.hash,
                origin,
                prepared.provenance,
            )
            .map_err(local::store_error)?
        {
            RefreshRef::Refreshed => Ok(true),
            RefreshRef::Same => Ok(false),
            RefreshRef::NameTaken => Err(CliError::Conflict(NAME_TAKEN)),
            RefreshRef::Stale => Err(CliError::Content(STALE)),
        };
    }
    let entry = RefEntry {
        hash: pulled.hash,
        origin: origin.to_string(),
        provenance: prepared.provenance.into(),
    };
    match store
        .add_ref(&lock, name, &pulled.profile, entry)
        .map_err(local::store_error)?
    {
        AddRef::New => Ok(true),
        AddRef::Same => Ok(false),
        AddRef::NameTaken => Err(CliError::Conflict(NAME_TAKEN)),
    }
}
