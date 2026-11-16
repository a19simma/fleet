//! `fleet profile push`: uploads Local refs to the server with `CreateProfile`; `pull` (in
//! [`pull`]) downloads one, [`batch`] the one a Batch Job pins; [`all`] runs either over every
//! Profile.
//!
//! Every ref is read hash-verified from the store and passes the capture checks again before
//! the first call, so a refusal of a named ref sends nothing. `--all` reports a refused ref and
//! sends the rest. Server failures map to fixed messages that echo no server text.

use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;

use fleet_core::ProfileHash;
use fleet_proto::v1::{CreateProfileRequest, ProfileVersion};
use tonic::{Code, Status};

use crate::profile::ProfilesClient;

pub mod all;
pub mod batch;
pub mod pull;
use crate::profile::local::{self, INVALID, LocalEnv, UNKNOWN_REF};
use crate::{CliError, Scrub};
use all::Failures;
pub use pull::PullArgs;

/// Exit 1: the server denied the caller this profile or its contents.
pub const PERMISSION_DENIED: &str =
    "the server refused the push: permission denied for this profile or its contents";
/// Exit 1: the server could not be reached or is shutting down.
pub const UNAVAILABLE: &str = "the server is unavailable: retry the push";
/// Exit 1: the request or the reply exceeds the profile message size limit.
pub const OVERSIZED: &str = "the push or the server reply exceeds the profile size limit";
/// Exit 1: the server refused the name or the content as invalid.
pub const REJECTED: &str = "the server refused the profile or its name as invalid";
/// Exit 1: the server refused the client token.
pub const UNAUTHENTICATED: &str = "the server refused the client token";
/// Exit 1: any other server failure.
pub const FAILED: &str = "the server failed the push";
/// Exit 5: the server reports a hash other than the one of the bytes sent.
pub const MISMATCH: &str =
    "refused: the server reported a profile hash that differs from the local one";

/// Arguments of `fleet profile push`.
#[derive(Debug, clap::Args)]
pub struct PushArgs {
    /// Local profile name.
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub name: Option<String>,
    /// Push every local profile; skips baselines and refs pulled from a server or a Batch.
    #[arg(long)]
    pub all: bool,
    /// Server profile name; the local name when absent.
    #[arg(long = "as", value_name = "SERVER_NAME", conflicts_with = "all")]
    pub as_name: Option<String>,
    /// Store root; beats `FLEET_PROFILE_STORE`.
    #[arg(long)]
    pub store: Option<PathBuf>,
    /// Print the canonical JSON that would be sent and send nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// One checked Profile ready to send.
#[derive(Debug)]
pub struct Outgoing {
    local: String,
    server: String,
    hash: ProfileHash,
    content_json: String,
}

/// The refs `push` sends, the refs `--all` skipped with the reason and the refs it refused, in
/// name order.
#[derive(Debug, Default)]
pub struct Plan {
    all: bool,
    outgoing: Vec<Outgoing>,
    skipped: Vec<(String, &'static str)>,
    refused: Vec<(String, CliError)>,
}

/// Finishes every interrupted switch under the store lock (ADR-0075), then reads and checks
/// every ref `args` names. Nothing is sent.
///
/// `--all` skips Baselines and refs with pull or Batch provenance, whose content is a server
/// version, and records a refused ref in the plan instead of failing.
///
/// # Errors
///
/// Returns [`CliError::Content`] for a secret, an invalid Profile or a store that fails
/// verification, [`CliError::Refused`] for an unknown ref and [`CliError::Usage`] for a bad
/// ref name, plus the errors of switch recovery and [`CliError::Conflict`] when another fleet
/// process holds the store lock.
pub fn prepare(args: &PushArgs, env: &LocalEnv) -> Result<Plan, CliError> {
    let store = local::open_store(args.store.as_deref(), env)?;
    let lock = store.lock().map_err(local::store_error)?;
    local::recover_first(&store, &lock, None)?;
    let refs = store.read_refs().map_err(local::store_error)?;
    drop(lock);
    let mut plan = Plan {
        all: args.all,
        ..Plan::default()
    };
    let mut add = |name: &str, entry| -> Result<(), CliError> {
        let profile = local::checked(&store, entry)?;
        let content_json =
            String::from_utf8(profile.canonical_json()).map_err(|_| CliError::Content(INVALID))?;
        plan.outgoing.push(Outgoing {
            local: name.to_owned(),
            server: args.as_name.clone().unwrap_or_else(|| name.to_owned()),
            hash: entry.hash,
            content_json,
        });
        Ok(())
    };
    match &args.name {
        Some(raw) if !args.all => {
            let name = local::parse_ref(raw)?;
            let entry = refs.get(&name).ok_or(CliError::Refused(UNKNOWN_REF))?;
            add(name.as_str(), entry)?;
        }
        _ => {
            let mut refused = Vec::new();
            let mut skipped = Vec::new();
            for (name, entry) in refs.iter() {
                if local::is_baseline(name, entry) {
                    skipped.push((name.as_str().to_owned(), "baseline"));
                } else if entry.provenance == pull::PROVENANCE
                    || entry.provenance.starts_with(batch::PROVENANCE_PREFIX)
                {
                    skipped.push((name.as_str().to_owned(), "pulled"));
                } else if let Err(error) = add(name.as_str(), entry) {
                    refused.push((name.as_str().to_owned(), error));
                }
            }
            plan.skipped = skipped;
            plan.refused = refused;
        }
    }
    Ok(plan)
}

/// `push --dry-run`: prints each ref, the server name, the hash and the exact canonical JSON,
/// then each refused ref.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the output cannot be written, and [`all::PARTIAL`] when
/// `--all` refused a ref.
pub fn print_dry_run(plan: &Plan, out: &mut impl Write) -> Result<(), CliError> {
    let mut text = skipped(plan);
    for item in &plan.outgoing {
        let _ = writeln!(
            text,
            "would push {} as {} {}\n{}",
            item.local,
            local::one_line(&item.server),
            item.hash,
            item.content_json
        );
    }
    out.write_all(text.as_bytes())?;
    let mut failures = Failures::default();
    for (name, error) in &plan.refused {
        failures.report(out, name, error)?;
    }
    failures.finish()
}

fn skipped(plan: &Plan) -> String {
    let mut text = String::new();
    for (name, reason) in &plan.skipped {
        let _ = writeln!(text, "skipped {name}: {reason}");
    }
    text
}

fn refusal(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => PERMISSION_DENIED,
        Code::Unavailable => UNAVAILABLE,
        Code::ResourceExhausted | Code::OutOfRange => OVERSIZED,
        Code::InvalidArgument => REJECTED,
        Code::Unauthenticated => UNAUTHENTICATED,
        _ => FAILED,
    })
}

fn write_reply(
    out: &mut impl Write,
    scrub: &Scrub,
    local: &str,
    reply: &ProfileVersion,
) -> std::io::Result<()> {
    writeln!(out, "local: {local}")?;
    writeln!(out, "name: {}", scrub.ident(&reply.name))?;
    writeln!(out, "version: {}", reply.version)?;
    writeln!(out, "hash: {}", scrub.ident(&reply.hash))?;
    writeln!(out, "created: {}", if reply.created { "yes" } else { "no" })
}

/// `fleet profile push`: sends each checked Profile with `CreateProfile` and prints the server
/// version. One named ref fails with its own error; `--all` reports each refused or failed ref
/// and sends the rest.
pub(crate) async fn push(
    client: &mut ProfilesClient,
    scrub: &Scrub,
    plan: Plan,
    out: &mut impl Write,
) -> Result<(), CliError> {
    out.write_all(skipped(&plan).as_bytes())?;
    let mut failures = Failures::default();
    for (name, error) in &plan.refused {
        failures.report(out, name, error)?;
    }
    for item in plan.outgoing {
        let local = item.local.clone();
        match send(client, scrub, item, out).await {
            Err(error) if plan.all => failures.report(out, &local, &error)?,
            result => result?,
        }
    }
    failures.finish()
}

async fn send(
    client: &mut ProfilesClient,
    scrub: &Scrub,
    item: Outgoing,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .create_profile(CreateProfileRequest {
            name: item.server,
            content_json: item.content_json,
            content_toml: String::new(),
            edit: false,
        })
        .await
        .map_err(|s| refusal(&s))?
        .into_inner();
    if reply.hash != item.hash.to_string() {
        return Err(CliError::Content(MISMATCH));
    }
    write_reply(out, scrub, &item.local, &reply)?;
    Ok(())
}
