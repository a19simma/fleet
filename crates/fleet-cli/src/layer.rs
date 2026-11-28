//! `fleet layer show` and `fleet layer pull`: read the Platform layer or one of the caller's Box
//! layers with `GetPlatformLayer` or `GetBoxLayer` (ADR-0080, ADR-0081).
//!
//! Every reply is checked before anything is printed or stored: the text against
//! [`MAX_LAYER_TEXT_BYTES`], the hash against the sha256 of the text, the version against the
//! one asked for and the Box mode against the known modes. `show` prints the text scrubbed with
//! [`fleet_core::text`]; `pull` stores the raw text as a layer object keyed by its hash and a
//! layer ref, apart from the Profile refs. Server failures map to fixed messages that echo no
//! server text or client input.

use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;

use crate::trace::TracedChannel;
use fleet_core::{
    BoxLayer, BoxLayerMode, BoxName, LayerHash, MAX_LAYER_TEXT_BYTES, PlatformLayer,
    PlatformLayerText,
};
use fleet_proto::v1::fleet_layers_client::FleetLayersClient;
use fleet_proto::v1::{BoxLayerMode as WireMode, GetBoxLayerRequest, GetPlatformLayerRequest};
use tonic::Code;
use tonic::service::interceptor::InterceptedService;

use crate::profile::local::{self, LocalEnv};
use crate::profile_apply::Layers;
use crate::profile_store::{LayerDigest, LayerKind, LayerRefEntry, LayerRefs, RefName, Store};
use crate::profile_sync::UNAUTHENTICATED;
use crate::{Bearer, CliError, Scrub};

/// The layers `profile use --with-layer` composes and the report that shows them.
#[derive(Debug)]
pub struct Pulled {
    /// The layers to compose.
    pub layers: Layers,
    /// Per layer: kind, version, mode, hash, a blank line and the scrubbed text.
    pub report: String,
}

/// The client for the layer RPCs.
pub type LayersClient = FleetLayersClient<InterceptedService<TracedChannel, Bearer>>;

/// The decode cap on one layer reply: the layer text cap plus room for the other fields.
pub const MAX_LAYER_REPLY_BYTES: usize = MAX_LAYER_TEXT_BYTES + 1024;

/// Exit 1: the layer or version is absent, or the Box layer belongs to another User.
pub const NOT_FOUND: &str = "no layer with this name and version is visible to this token";
/// Exit 1: the server refused the token for layer reads.
pub const PERMISSION_DENIED: &str =
    "the server refused the layer read: layers need a per-user API token";
/// Exit 1: the server could not be reached or could not read the layer.
pub const UNAVAILABLE: &str = "the server is unavailable or could not read the layer: retry";
/// Exit 1: the server refused the request as invalid.
pub const REJECTED: &str = "the server refused the layer request as invalid";
/// Exit 1: any other server failure.
pub const FAILED: &str = "the server failed the layer read";
/// Exit 5: the reply or its text exceeds the layer size limit.
pub const REPLY_OVERSIZED: &str = "refused: the server reply exceeds the layer size limit";
/// Exit 5: the layer text does not hash to the hash the server reported.
pub const HASH_MISMATCH: &str =
    "refused: the layer text does not match the hash the server reported";
/// Exit 5: the reply holds another version than the one requested.
pub const WRONG_LAYER: &str =
    "refused: the server returned a layer version other than the one requested";
/// Exit 5: the reply has no valid version or Box mode.
pub const MALFORMED: &str = "refused: the server reply is not a valid layer";
/// Exit 4: the local layer name holds another layer.
pub const NAME_TAKEN: &str = "a local layer with this name holds another layer";
/// Usage: `--version` is not a positive number in range.
pub const BAD_VERSION: &str = "the layer version must be a positive number";
/// Usage: `box` without a Box name.
pub const NEEDS_BOX_NAME: &str = "a box layer needs the box name";
/// Usage: `platform` with a name.
pub const PLATFORM_HAS_NO_NAME: &str = "the platform layer takes no name";
/// Usage: the Box name is not `box-` and digits.
pub const INVALID_BOX: &str = "the box name must be box- followed by digits";
/// `profile use --with-layer` names a layer that is not pulled into the store, or a local name
/// that holds the other kind.
pub const LAYER_NOT_PULLED: &str =
    "refused: the layer is not pulled into the local store: run fleet layer pull first";

/// The layer subcommands.
#[derive(Debug, clap::Subcommand)]
pub enum LayerAction {
    /// Print one layer version: kind, version, mode, hash and the text.
    Show(ShowArgs),
    /// Store one layer version in the local profile store under a layer name.
    Pull(PullArgs),
}

/// Which layer.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Kind {
    /// The global Platform layer.
    Platform,
    /// One of your Box layers.
    Box,
}

/// The layer and version to read.
#[derive(Debug, clap::Args)]
pub struct Which {
    /// `platform` or `box`.
    #[arg(value_enum)]
    pub kind: Kind,
    /// The Box name, with `box` only.
    pub name: Option<String>,
    /// The version to read; the newest when absent.
    #[arg(long)]
    pub version: Option<u32>,
}

/// Arguments of `fleet layer show`.
#[derive(Debug, clap::Args)]
pub struct ShowArgs {
    /// The layer to show.
    #[command(flatten)]
    pub which: Which,
}

/// Arguments of `fleet layer pull`.
#[derive(Debug, clap::Args)]
pub struct PullArgs {
    /// The layer to pull.
    #[command(flatten)]
    pub which: Which,
    /// Local layer name; `platform` or the Box name when absent.
    #[arg(long = "as", value_name = "LOCAL_NAME")]
    pub as_name: Option<String>,
    /// Store root; beats `FLEET_PROFILE_STORE`.
    #[arg(long)]
    pub store: Option<PathBuf>,
    /// Fetch and verify the layer and report what would be stored; write nothing.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug)]
enum Target {
    Platform,
    Box(BoxName),
}

/// A checked layer request. Nothing is sent to build it.
#[derive(Debug)]
pub struct Request {
    target: Target,
    version: Option<i32>,
}

/// Checks the kind, the Box name and the version.
///
/// # Errors
///
/// Returns [`CliError::Usage`] with a fixed message for a missing or extra name, an invalid Box
/// name or a version that is zero or out of range.
pub fn request(which: &Which) -> Result<Request, CliError> {
    let target = match (which.kind, which.name.as_deref()) {
        (Kind::Platform, None) => Target::Platform,
        (Kind::Platform, Some(_)) => return Err(CliError::Usage(PLATFORM_HAS_NO_NAME.into())),
        (Kind::Box, None) => return Err(CliError::Usage(NEEDS_BOX_NAME.into())),
        (Kind::Box, Some(raw)) => Target::Box(
            fleet_proto::validate_box(raw).map_err(|_| CliError::Usage(INVALID_BOX.into()))?,
        ),
    };
    let version = which
        .version
        .map(|v| {
            i32::try_from(v)
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| CliError::Usage(BAD_VERSION.into()))
        })
        .transpose()?;
    Ok(Request { target, version })
}

/// Checks the Box name of `profile use --with-layer <box>` and returns its local layer name.
///
/// # Errors
///
/// Returns [`CliError::Usage`] with [`INVALID_BOX`] for a name that is not `box-` and digits.
pub fn use_box_name(raw: &str) -> Result<RefName, CliError> {
    let name: BoxName =
        fleet_proto::validate_box(raw).map_err(|_| CliError::Usage(INVALID_BOX.into()))?;
    Ok(RefName::from(&name))
}

fn pulled_entry<'a>(
    refs: &'a LayerRefs,
    name: &RefName,
    kind: LayerKind,
) -> Result<&'a LayerRefEntry, CliError> {
    refs.get(name)
        .filter(|entry| entry.kind == kind)
        .ok_or(CliError::Refused(LAYER_NOT_PULLED))
}

/// Reads the layers `profile use --with-layer` composes from the local store.
///
/// It never connects to the server. The Platform layer comes from the local name `platform` and
/// is read only when `toggle` is on; the Box layer comes from the local name `box_ref`. Each
/// object is re-hashed on read. The report shows each layer's version, hash and scrubbed text.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with [`LAYER_NOT_PULLED`] for a missing entry or an entry of
/// the other kind, and [`CliError::Content`] for a tampered or oversized object or ref file.
pub fn pulled(
    store: &Store,
    toggle: PlatformLayer,
    box_ref: Option<&RefName>,
) -> Result<Pulled, CliError> {
    let refs = store.read_layer_refs().map_err(local::store_error)?;
    let mut report = String::new();
    let platform = if toggle.is_on() {
        let entry = pulled_entry(&refs, &RefName::platform(), LayerKind::Platform)?;
        let text = store
            .get_layer(LayerKind::Platform, &entry.hash)
            .map_err(local::store_error)?;
        describe(&mut report, entry, &text);
        Some(PlatformLayerText::new(text).map_err(|_| CliError::Content(local::CAP))?)
    } else {
        None
    };
    let box_layer = match box_ref {
        Some(name) => {
            let entry = pulled_entry(&refs, name, LayerKind::Box)?;
            let mode = entry.mode.ok_or(CliError::Refused(LAYER_NOT_PULLED))?;
            let text = store
                .get_layer(LayerKind::Box, &entry.hash)
                .map_err(local::store_error)?;
            describe(&mut report, entry, &text);
            Some(BoxLayer::new(mode, text).map_err(|_| CliError::Content(local::CAP))?)
        }
        None => None,
    };
    Ok(Pulled {
        layers: Layers {
            platform,
            box_layer,
        },
        report,
    })
}

fn describe(report: &mut String, entry: &LayerRefEntry, text: &str) {
    let _ = writeln!(report, "layer: {}", entry.kind.as_str());
    let _ = writeln!(report, "version: {}", entry.version);
    if let Some(mode) = entry.mode {
        let _ = writeln!(report, "mode: {}", mode.as_str());
    }
    let _ = writeln!(report, "hash: {}", entry.hash);
    report.push('\n');
    report.push_str(&Scrub::default().text(text));
    if !report.ends_with('\n') {
        report.push('\n');
    }
}

fn refusal(code: Code) -> CliError {
    match code {
        Code::ResourceExhausted | Code::OutOfRange => CliError::Content(REPLY_OVERSIZED),
        Code::NotFound => CliError::Refused(NOT_FOUND),
        Code::PermissionDenied => CliError::Refused(PERMISSION_DENIED),
        Code::Unavailable => CliError::Refused(UNAVAILABLE),
        Code::InvalidArgument => CliError::Refused(REJECTED),
        Code::Unauthenticated => CliError::Refused(UNAUTHENTICATED),
        _ => CliError::Refused(FAILED),
    }
}

/// One verified layer version.
#[derive(Debug)]
struct Fetched {
    kind: LayerKind,
    version: u32,
    mode: Option<BoxLayerMode>,
    text: String,
    hash: LayerHash,
}

fn verified(
    request: &Request,
    version: i32,
    mode: Option<BoxLayerMode>,
    text: String,
    reported: &str,
) -> Result<Fetched, CliError> {
    let oversized = |_| CliError::Content(REPLY_OVERSIZED);
    let (kind, hash, text) = match mode {
        None => {
            let layer = PlatformLayerText::new(text).map_err(oversized)?;
            (LayerKind::Platform, layer.hash(), layer.text().to_owned())
        }
        Some(mode) => {
            let layer = BoxLayer::new(mode, text).map_err(oversized)?;
            (LayerKind::Box, layer.hash(), layer.text().to_owned())
        }
    };
    if hash.to_string() != reported {
        return Err(CliError::Content(HASH_MISMATCH));
    }
    let served = u32::try_from(version)
        .ok()
        .filter(|v| *v > 0)
        .ok_or(CliError::Content(MALFORMED))?;
    if request.version.is_some_and(|asked| asked != version) {
        return Err(CliError::Content(WRONG_LAYER));
    }
    Ok(Fetched {
        kind,
        version: served,
        mode,
        text,
        hash,
    })
}

async fn fetch(client: &mut LayersClient, request: &Request) -> Result<Fetched, CliError> {
    match &request.target {
        Target::Platform => {
            let reply = client
                .get_platform_layer(GetPlatformLayerRequest {
                    version: request.version,
                })
                .await
                .map_err(|s| refusal(s.code()))?
                .into_inner();
            verified(request, reply.version, None, reply.text, &reply.hash)
        }
        Target::Box(name) => {
            let reply = client
                .get_box_layer(GetBoxLayerRequest {
                    r#box: name.as_str().to_owned(),
                    version: request.version,
                })
                .await
                .map_err(|s| refusal(s.code()))?
                .into_inner();
            let mode = match WireMode::try_from(reply.mode) {
                Ok(WireMode::Append) => BoxLayerMode::Append,
                Ok(WireMode::Replace) => BoxLayerMode::Replace,
                _ => return Err(CliError::Content(MALFORMED)),
            };
            verified(request, reply.version, Some(mode), reply.text, &reply.hash)
        }
    }
}

fn header(text: &mut String, layer: &Fetched) {
    let _ = writeln!(text, "kind: {}", layer.kind.as_str());
    let _ = writeln!(text, "version: {}", layer.version);
    if let Some(mode) = layer.mode {
        let _ = writeln!(text, "mode: {}", mode.as_str());
    }
    let _ = writeln!(text, "hash: {}", layer.hash);
}

/// `fleet layer show`: fetches and verifies one layer version and prints its kind, version,
/// mode, hash, a blank line and the scrubbed text. Prints nothing on a refusal.
pub(crate) async fn show(
    client: &mut LayersClient,
    scrub: &Scrub,
    request: &Request,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let layer = fetch(client, request).await?;
    let mut text = String::new();
    header(&mut text, &layer);
    text.push('\n');
    text.push_str(&scrub.text(&layer.text));
    if !text.ends_with('\n') {
        text.push('\n');
    }
    out.write_all(text.as_bytes())?;
    Ok(())
}

/// A checked layer pull and the store it writes to.
#[derive(Debug)]
pub struct Prepared {
    request: Request,
    local: RefName,
    store: Store,
    dry_run: bool,
}

/// Checks the request and the local name and opens the store. Nothing is sent.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a bad request, local name or store root.
pub fn prepare(args: &PullArgs, env: &LocalEnv) -> Result<Prepared, CliError> {
    let request = request(&args.which)?;
    let local = match (args.as_name.as_deref(), &request.target) {
        (Some(raw), _) => local::parse_ref(raw)?,
        (None, Target::Platform) => RefName::platform(),
        (None, Target::Box(name)) => RefName::from(name),
    };
    let store = local::open_store(args.store.as_deref(), env)?;
    Ok(Prepared {
        request,
        local,
        store,
        dry_run: args.dry_run,
    })
}

fn provenance(server_url: &str, request: &Request, version: u32) -> String {
    match &request.target {
        Target::Platform => format!("server={} version={version}", local::one_line(server_url)),
        Target::Box(name) => format!(
            "server={} box={name} version={version}",
            local::one_line(server_url)
        ),
    }
}

fn store(prepared: &Prepared, layer: &Fetched, entry: LayerRefEntry) -> Result<bool, CliError> {
    let store = &prepared.store;
    let lock = if prepared.dry_run {
        None
    } else {
        Some(store.lock().map_err(local::store_error)?)
    };
    let mut refs = store.read_layer_refs().map_err(local::store_error)?;
    if let Some(existing) = refs.get(&prepared.local) {
        if *existing != entry {
            return Err(CliError::Conflict(NAME_TAKEN));
        }
        store
            .get_layer(entry.kind, &entry.hash)
            .map_err(local::store_error)?;
        return Ok(false);
    }
    let Some(lock) = lock else {
        return Ok(true);
    };
    let written = store
        .put_layer(&lock, layer.kind, &layer.text)
        .map_err(local::store_error)?;
    let read = store
        .get_layer(layer.kind, &written)
        .map_err(local::store_error)?;
    if written != entry.hash || read != layer.text {
        return Err(CliError::Content(local::TAMPERED));
    }
    refs.insert(prepared.local.clone(), entry);
    store
        .write_layer_refs(&lock, &refs)
        .map_err(local::store_error)?;
    Ok(true)
}

/// `fleet layer pull`: fetches and verifies one layer version, writes the raw text as a layer
/// object under its hash, reads it back re-hashed, and records the layer ref. The same ref again
/// stores nothing; another layer under the name is a conflict. Prints the result. A dry run
/// takes no lock, writes nothing and prints whether the pull would store.
pub(crate) async fn pull(
    client: &mut LayersClient,
    server_url: &str,
    prepared: Prepared,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let layer = fetch(client, &prepared.request).await?;
    let entry = LayerRefEntry {
        kind: layer.kind,
        version: layer.version,
        mode: layer.mode,
        hash: LayerDigest::of(&layer.hash),
        provenance: provenance(server_url, &prepared.request, layer.version),
    };
    let stored = store(&prepared, &layer, entry)?;
    let mut text = String::new();
    let _ = writeln!(text, "local: {}", prepared.local.as_str());
    header(&mut text, &layer);
    let label = if prepared.dry_run {
        "would store"
    } else {
        "stored"
    };
    let _ = writeln!(text, "{label}: {}", if stored { "yes" } else { "no" });
    out.write_all(text.as_bytes())?;
    Ok(())
}
