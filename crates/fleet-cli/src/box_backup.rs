//! `fleet box backup`, `backup list`, `backup purge` and `restore` for the managed box login
//! backup (ADR-0131).
//!
//! `StartBoxBackup` and `RestoreBoxBackup` return when fleetd has finished, so the call waits up
//! to [`fleet_core::box_backup::BOX_BACKUP_TASK_TTL`] plus a margin and then ends with a fixed
//! notice. Every server-supplied field prints through [`Scrub`]. A refusal prints fixed text and
//! never a server message or an input. The commands need a per-user API token.

use std::future::Future;
use std::io::Write;
use std::time::Duration;

use clap::Subcommand;
use fleet_core::BoxName;
use fleet_core::box_backup::{BOX_BACKUP_KEY_OFF_TEXT, BOX_BACKUP_TASK_TTL};
use fleet_core::stamp::utc_stamp;
use fleet_proto::v1::fleet_box_backups_client::FleetBoxBackupsClient;
use fleet_proto::v1::{
    BoxBackupInfo, ListBoxBackupsRequest, ListMyBoxesRequest, PurgeBoxBackupsRequest,
    RestoreBoxBackupRequest, StartBoxBackupRequest,
};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::{Code, Status};

use crate::box_cmd::{MyBoxClient, refuse_own};
use crate::{Bearer, CliError, Scrub};

/// A `FleetBoxBackups` client carrying the bearer token.
pub(crate) type BackupsClient = FleetBoxBackupsClient<InterceptedService<Channel, Bearer>>;

const LIST_HEADER: &str = "id\tcreated\tsize";

/// How long past the server's own task wait the client keeps waiting for the reply.
const WAIT_MARGIN: Duration = Duration::from_secs(15);

const BAD_BOX_NAME: &str = "box name is invalid";
const BAD_FROM: &str = "--from: latest or a backup id";
const NO_BOX: &str = "you have no box, run: fleet box add";
const NO_LIVE_BOX_TO_PURGE: &str = "you have no live box, name the box whose backups to purge";

const BACKUP_TIMED_OUT: &str =
    "backup gave up waiting, check whether it was stored with: fleet box backup list";
const RESTORE_TIMED_OUT: &str =
    "restore gave up waiting, the box may or may not have been restored, check its login files";

/// A `fleet box backup` action. Without one, take a backup.
#[derive(Debug, Subcommand)]
pub enum BackupAction {
    /// List your backups of a box, newest first: id, created time and size.
    List {
        /// Box name. Without it, your only box.
        #[arg(allow_hyphen_values = true)]
        name: Option<String>,
    },
    /// Delete every backup of yours for the named box. The box may be deleted, so name it when
    /// you have no live box.
    Purge {
        /// Box name. Without it, your only live box.
        #[arg(allow_hyphen_values = true)]
        name: Option<String>,
    },
}

/// Which backup a restore reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// The newest backup of yours across all your boxes, deleted ones included.
    Latest,
    /// The backup with this id.
    Id(u64),
}

impl Source {
    /// Reads the `--from` flag: `latest` or a positive whole number.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] with fixed text for anything else.
    pub(crate) fn parse(raw: &str) -> Result<Self, CliError> {
        if raw == "latest" {
            return Ok(Self::Latest);
        }
        Some(raw)
            .filter(|raw| !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|id| *id > 0)
            .map(Self::Id)
            .ok_or_else(|| CliError::Usage(BAD_FROM.to_owned()))
    }

    fn id(self) -> Option<u64> {
        match self {
            Self::Latest => None,
            Self::Id(id) => Some(id),
        }
    }
}

fn refuse(status: &Status, op: &Refusals) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required to manage box backups",
        Code::NotFound => op.not_found,
        Code::FailedPrecondition if status.message() == BOX_BACKUP_KEY_OFF_TEXT => {
            "box backup is not configured on this server"
        }
        Code::Aborted => op.aborted,
        Code::FailedPrecondition => op.precondition,
        Code::DeadlineExceeded => op.timed_out,
        Code::ResourceExhausted => "the login files are too large to back up",
        Code::InvalidArgument => "the server refused the box name",
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server is unavailable",
        _ => op.failed,
    })
}

struct Refusals {
    not_found: &'static str,
    precondition: &'static str,
    timed_out: &'static str,
    aborted: &'static str,
    failed: &'static str,
}

const BACKUP_REFUSALS: Refusals = Refusals {
    not_found: "backup refused: you have no such box",
    precondition: "backup refused: the box is busy or not ready, it needs no running Job, no open shell and no pending task",
    aborted: "backup failed: the box could not finish the task",
    timed_out: "backup refused: the box did not take the task in time, is it online?",
    failed: "backup failed",
};

const RESTORE_REFUSALS: Refusals = Refusals {
    not_found: "restore refused: no such box or backup of yours, list backups with: fleet box backup list",
    precondition: "restore refused: the box is busy or not ready, it needs no running Job and no open shell",
    aborted: "restore failed: the box could not finish the task",
    timed_out: "restore refused: the box did not take the task in time, is it online?",
    failed: "restore failed",
};

const PLAIN_REFUSALS: Refusals = Refusals {
    not_found: "you have no such box",
    precondition: "the request was refused",
    aborted: "the request failed",
    timed_out: "the request failed",
    failed: "the request failed",
};

async fn waiting<T>(
    call: impl Future<Output = Result<tonic::Response<T>, Status>>,
    timed_out: &'static str,
) -> Result<Result<T, Status>, CliError> {
    tokio::time::timeout(BOX_BACKUP_TASK_TTL + WAIT_MARGIN, call)
        .await
        .map(|reply| reply.map(tonic::Response::into_inner))
        .map_err(|_| CliError::Refused(timed_out))
}

/// Picks the box a command works on: the validated name, or the caller's only live box.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a bad name or for several boxes with none named,
/// [`CliError::Refused`] with `none` when the caller has no box, and the box list refusal
/// otherwise.
pub(crate) async fn target(
    my_box: &mut MyBoxClient,
    scrub: &Scrub,
    name: Option<&str>,
    none: &'static str,
) -> Result<String, CliError> {
    if let Some(raw) = name {
        return BoxName::new(raw)
            .map(|name| name.as_str().to_owned())
            .map_err(|_| CliError::Usage(BAD_BOX_NAME.to_owned()));
    }
    let reply = my_box
        .list_my_boxes(ListMyBoxesRequest {})
        .await
        .map_err(|status| refuse_own(&status))?
        .into_inner();
    let mut names = reply.boxes.into_iter().map(|info| info.name);
    match (names.next(), names.next()) {
        (None, _) => Err(CliError::Refused(none)),
        (Some(only), None) => Ok(only),
        (Some(first), Some(second)) => {
            let shown: Vec<String> = [first, second]
                .into_iter()
                .chain(names)
                .map(|name| scrub.ident(&name))
                .collect();
            Err(CliError::Usage(fleet_core::box_name_required_text(
                shown.iter().map(String::as_str),
            )))
        }
    }
}

fn size_text(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{}.{} MiB", bytes / MIB, (bytes % MIB) * 10 / MIB)
    } else if bytes >= KIB {
        format!("{}.{} KiB", bytes / KIB, (bytes % KIB) * 10 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn summary(scrub: &Scrub, info: &BoxBackupInfo) -> String {
    format!(
        "backup {} of {}, {}, {}",
        info.id,
        scrub.ident(&info.box_name),
        utc_stamp(info.created_at_ms),
        size_text(info.size_bytes),
    )
}

/// Takes a backup of the box and prints its id, created time and size.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal or a wait that ran out, and
/// [`CliError::Io`] when writing fails.
pub(crate) async fn backup(
    client: &mut BackupsClient,
    scrub: &Scrub,
    box_name: String,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let info = waiting(
        client.start_box_backup(StartBoxBackupRequest { box_name }),
        BACKUP_TIMED_OUT,
    )
    .await?
    .map_err(|status| refuse(&status, &BACKUP_REFUSALS))?;
    writeln!(out, "stored {}", summary(scrub, &info))?;
    Ok(())
}

/// Prints the header and one line per backup of the box, newest first.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn list(
    client: &mut BackupsClient,
    scrub: &Scrub,
    box_name: String,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .list_box_backups(ListBoxBackupsRequest { box_name })
        .await
        .map_err(|status| refuse(&status, &PLAIN_REFUSALS))?
        .into_inner();
    writeln!(out, "{LIST_HEADER}")?;
    for info in &reply.backups {
        writeln!(
            out,
            "{}\t{}\t{}",
            info.id,
            utc_stamp(info.created_at_ms),
            scrub.ident(&size_text(info.size_bytes)),
        )?;
    }
    Ok(())
}

/// Restores a backup into the box and prints which one.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal or a wait that ran out, and
/// [`CliError::Io`] when writing fails.
pub(crate) async fn restore(
    client: &mut BackupsClient,
    scrub: &Scrub,
    box_name: String,
    from: Source,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let info = waiting(
        client.restore_box_backup(RestoreBoxBackupRequest {
            box_name: box_name.clone(),
            backup_id: from.id(),
        }),
        RESTORE_TIMED_OUT,
    )
    .await?
    .map_err(|status| refuse(&status, &RESTORE_REFUSALS))?;
    writeln!(
        out,
        "restored {} into {}",
        summary(scrub, &info),
        scrub.ident(&box_name)
    )?;
    Ok(())
}

/// Deletes every backup of the caller for the box name and prints how many went.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn purge(
    client: &mut BackupsClient,
    scrub: &Scrub,
    box_name: String,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let removed = client
        .purge_box_backups(PurgeBoxBackupsRequest {
            box_name: box_name.clone(),
        })
        .await
        .map_err(|status| refuse(&status, &PLAIN_REFUSALS))?
        .into_inner()
        .removed;
    writeln!(
        out,
        "removed {removed} backups of {}",
        scrub.ident(&box_name)
    )?;
    Ok(())
}

/// The refusal text when a command that needs a live box finds none.
pub(crate) const fn no_box() -> &'static str {
    NO_BOX
}

/// The refusal text when purge names no box and the caller has no live one.
pub(crate) const fn no_live_box_to_purge() -> &'static str {
    NO_LIVE_BOX_TO_PURGE
}
