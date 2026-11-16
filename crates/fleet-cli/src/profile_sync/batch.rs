//! `fleet profile pull --from-batch <id> (--job <id> | --profile <name>)`: pulls the Profile a
//! Job of a Batch pins and checks the pulled bytes against that pin.
//!
//! `GetBatch` lists the Batch Jobs, at most [`MAX_BATCH_JOBS`]; `GetJobPins` reads each pin the
//! server shows this caller (owner or admin). The Profile then comes from `GetProfile` at the
//! pinned name and version, and the shared pull refuses it unless name, version and hash equal
//! the pin. The ref records the Batch and Job as its provenance. Layer pins are printed and never
//! applied. Output is written only after the store succeeds, so a refusal prints nothing.

use std::fmt::Write as _;
use std::io::Write;

use fleet_core::ProfileHash;
use fleet_core::profile::pull::ProfilePin;
use fleet_proto::v1::{GetBatchRequest, GetJobPinsReply, GetJobPinsRequest, LayerPin};
use tonic::{Code, Status};

use super::UNAUTHENTICATED;
use super::all::PULL_NAME;
use super::pull::{self, Item, PullArgs, REPLY_OVERSIZED};
use crate::batch::BatchesClient;
use crate::profile::ProfilesClient;
use crate::profile::local::{self, LocalEnv, RESERVED};
use crate::profile_store::{RefName, Store};
use crate::{CliError, Client};

/// Most Jobs of one Batch the pull reads; a longer Batch is refused before any pin is read.
/// Equals the server's per-Batch Profile cap with one Job per Profile.
pub const MAX_BATCH_JOBS: usize = 16;
/// Exit 1: `GetBatch` answered `NOT_FOUND`: the Batch is absent or another User's.
pub const BATCH_NOT_FOUND: &str = "no batch with this id is visible to this token";
/// Exit 1: the Batch lists no such Job, or `GetJobPins` answered `NOT_FOUND`.
pub const JOB_NOT_IN_BATCH: &str = "the batch has no job with this id visible to this token";
/// Exit 1: no Job of the Batch pins a Profile with the `--profile` name.
pub const PROFILE_NOT_IN_BATCH: &str = "no job in the batch pins a profile with this name";
/// Exit 1: the Job pins no Profile.
pub const NO_PROFILE_PIN: &str = "the job pins no profile";
/// Exit 1: the server refused the Batch or pin read for this token.
pub const BATCH_PERMISSION_DENIED: &str =
    "the server refused the batch read: this token may not read job pins";
/// Exit 1: the server is unreachable or could not read the Batch.
pub const BATCH_UNAVAILABLE: &str = "the server is unavailable or could not read the batch";
/// Exit 1: any other server failure of `GetBatch` or `GetJobPins`.
pub const BATCH_FAILED: &str = "the server failed the batch read";
/// Exit 5: the Batch lists more than [`MAX_BATCH_JOBS`] Jobs.
pub const BATCH_TOO_LARGE: &str = "refused: the batch lists more jobs than the pull reads";
/// Exit 2: Jobs of the Batch pin different versions or hashes under the `--profile` name.
pub const BATCH_AMBIGUOUS: &str =
    "refused: jobs in the batch pin different versions of this profile";
/// Exit 5: the pin hash is malformed, or the pulled Profile differs from the pin.
pub const PIN_MISMATCH: &str = "refused: the pulled profile does not match the batch pin";

/// Provenance prefix of a ref pulled from a Batch: `batch=<id> job=<id>`.
pub const PROVENANCE_PREFIX: &str = "batch=";

#[derive(Debug)]
enum Pick {
    Job(String),
    Profile(String),
}

/// A checked `--from-batch` request and the store it writes to.
#[derive(Debug)]
pub struct Prepared {
    batch: String,
    pick: Pick,
    local: Option<RefName>,
    store: Store,
}

/// Reads the Batch id, the pick and the local name and opens the store. Nothing is sent.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a bad or reserved local name and [`CliError::Content`] for
/// a store that fails verification.
pub fn prepare(args: &PullArgs, env: &LocalEnv) -> Result<Prepared, CliError> {
    let batch = args.from_batch.clone().unwrap_or_default();
    let pick = match (&args.job, &args.profile) {
        (Some(job), _) => Pick::Job(job.clone()),
        (None, Some(name)) => Pick::Profile(name.clone()),
        (None, None) => return Err(CliError::Usage("--job or --profile is required".into())),
    };
    let named = match (&args.as_name, &pick) {
        (Some(raw), _) | (None, Pick::Profile(raw)) => Some(raw.as_str()),
        (None, Pick::Job(_)) => None,
    };
    let local = named.map(local::parse_ref).transpose()?;
    if local.as_ref().is_some_and(local::is_reserved) {
        return Err(CliError::Usage(RESERVED.into()));
    }
    let (store, _) = local::open_refs(args.store.as_deref(), env)?;
    Ok(Prepared {
        batch,
        pick,
        local,
        store,
    })
}

fn refusal(status: &Status, not_found: &'static str) -> CliError {
    match status.code() {
        Code::NotFound => CliError::Refused(not_found),
        Code::ResourceExhausted | Code::OutOfRange => CliError::Content(REPLY_OVERSIZED),
        Code::PermissionDenied => CliError::Refused(BATCH_PERMISSION_DENIED),
        Code::Unavailable => CliError::Refused(BATCH_UNAVAILABLE),
        Code::Unauthenticated => CliError::Refused(UNAUTHENTICATED),
        _ => CliError::Refused(BATCH_FAILED),
    }
}

async fn pins(jobs: &mut Client, job_id: &str) -> Result<GetJobPinsReply, CliError> {
    Ok(jobs
        .get_job_pins(GetJobPinsRequest {
            job_id: job_id.to_owned(),
        })
        .await
        .map_err(|s| refusal(&s, JOB_NOT_IN_BATCH))?
        .into_inner())
}

fn profile_pin(pins: &GetJobPinsReply) -> Option<ProfilePin> {
    pins.profile
        .as_ref()
        .filter(|p| p.version > 0 && !p.name.is_empty())
        .map(|p| ProfilePin {
            name: p.name.clone(),
            version: p.version,
            hash: p.hash.clone(),
        })
}

async fn pinned(
    batches: &mut BatchesClient,
    jobs: &mut Client,
    prepared: &Prepared,
) -> Result<(ProfilePin, Vec<(String, GetJobPinsReply)>), CliError> {
    let listed = batches
        .get_batch(GetBatchRequest {
            batch_id: prepared.batch.clone(),
        })
        .await
        .map_err(|s| refusal(&s, BATCH_NOT_FOUND))?
        .into_inner()
        .jobs;
    if listed.len() > MAX_BATCH_JOBS {
        return Err(CliError::Content(BATCH_TOO_LARGE));
    }
    match &prepared.pick {
        Pick::Job(id) => {
            if !listed.iter().any(|job| job.job_id == *id) {
                return Err(CliError::Refused(JOB_NOT_IN_BATCH));
            }
            let reply = pins(jobs, id).await?;
            let pin = profile_pin(&reply).ok_or(CliError::Refused(NO_PROFILE_PIN))?;
            Ok((pin, vec![(id.clone(), reply)]))
        }
        Pick::Profile(name) => {
            let mut found: Option<ProfilePin> = None;
            let mut matched = Vec::new();
            for job in &listed {
                let reply = pins(jobs, &job.job_id).await?;
                let Some(pin) = profile_pin(&reply).filter(|p| p.name == *name) else {
                    continue;
                };
                if found.as_ref().is_some_and(|f| *f != pin) {
                    return Err(CliError::Usage(BATCH_AMBIGUOUS.into()));
                }
                found = Some(pin);
                matched.push((job.job_id.clone(), reply));
            }
            let pin = found.ok_or(CliError::Refused(PROFILE_NOT_IN_BATCH))?;
            Ok((pin, matched))
        }
    }
}

fn layer(pin: Option<&LayerPin>) -> String {
    pin.map_or_else(
        || "none".to_owned(),
        |p| format!("{} {}", p.version, local::one_line(&p.hash)),
    )
}

fn describe(matched: &[(String, GetJobPinsReply)]) -> String {
    let mut text = String::new();
    for (job, pins) in matched {
        let platform = if pins.platform_off {
            "off".to_owned()
        } else {
            layer(pins.platform.as_ref())
        };
        let _ = writeln!(text, "job: {}", local::one_line(job));
        let _ = writeln!(text, "platform: {platform}");
        let _ = writeln!(text, "box layer: {}", layer(pins.box_layer.as_ref()));
        let _ = writeln!(
            text,
            "box layer mismatch: {}",
            if pins.box_layer_mismatch { "yes" } else { "no" }
        );
    }
    text
}

/// `fleet profile pull --from-batch`: resolves the pin, prints each matching Job's layer pins
/// and pulls the pinned Profile with the pin as the expected one.
pub(crate) async fn pull(
    profiles: ProfilesClient,
    batches: &mut BatchesClient,
    jobs: &mut Client,
    server_url: &str,
    prepared: Prepared,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let (pin, matched) = pinned(batches, jobs, &prepared).await?;
    ProfileHash::from_hex(&pin.hash).map_err(|_| CliError::Content(PIN_MISMATCH))?;
    let local = match prepared.local {
        Some(local) => local,
        None => local::parse_ref(&pin.name)
            .ok()
            .filter(|name| !local::is_reserved(name))
            .ok_or(CliError::Content(PULL_NAME))?,
    };
    let first = matched.first().map_or("", |(job, _)| job.as_str());
    let provenance = format!(
        "{PROVENANCE_PREFIX}{} job={}",
        local::one_line(&prepared.batch),
        local::one_line(first)
    );
    let item = Item {
        server: &pin.name,
        version: Some(pin.version),
        local: &local,
        store: &prepared.store,
        pin: Some(&pin),
        provenance: &provenance,
        refresh: false,
    };
    let mut pulled = Vec::new();
    pull::fetch(profiles, server_url, &item, dry_run, &mut pulled).await?;
    out.write_all(describe(&matched).as_bytes())?;
    out.write_all(&pulled)?;
    Ok(())
}
