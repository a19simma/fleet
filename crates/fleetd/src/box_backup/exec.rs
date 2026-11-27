//! Runs the collect and restore children as the box user.
//!
//! fleetd never reads or writes the box home itself. [`Exec`] starts `fleetd box-backup collect`
//! or `fleetd box-backup restore` in a transient systemd unit under the box uid, or as a plain
//! child where there is no systemd (tests and hosts without it). A child prints nothing fleetd
//! forwards: its exit code carries the outcome and its stderr is dropped.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use fleet_core::box_backup::MAX_BOX_BACKUP_ARCHIVE_BYTES;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::archive::BackupError;
use crate::login_status::StatusAccount;

/// Exit code of a child that stopped on [`BackupError::TooLarge`].
pub const EXIT_TOO_LARGE: i32 = 3;

/// Exit code of a child that stopped on any other [`BackupError`].
pub const EXIT_FAILED: i32 = 1;

/// Longest a child may run, inside the 120 second task time to live.
pub const CHILD_TIMEOUT: Duration = Duration::from_secs(90);

/// Name of the transient unit. One task runs at a time.
pub const UNIT: &str = "fleet-box-backup.service";

/// How the child starts.
#[derive(Debug, Clone)]
pub enum Sandbox {
    /// A child of fleetd, under fleetd's own uid.
    Local,
    /// A transient systemd unit under the box uid.
    Systemd {
        /// Absolute path of `systemd-run`.
        systemd_run: PathBuf,
        /// The box account.
        account: StatusAccount,
        /// Group of the login directories, kept as a supplementary group of the unit.
        login_gid: Option<u32>,
    },
}

/// Starts the backup children.
#[derive(Debug, Clone)]
pub struct Exec {
    fleetd: PathBuf,
    home: PathBuf,
    sandbox: Sandbox,
}

impl Exec {
    /// An executor that runs `fleetd` against `home`.
    #[must_use]
    pub const fn new(fleetd: PathBuf, home: PathBuf, sandbox: Sandbox) -> Self {
        Self {
            fleetd,
            home,
            sandbox,
        }
    }

    pub(crate) fn argv(&self, verb: &str) -> Vec<String> {
        let mut args = vec!["box-backup".to_owned(), verb.to_owned()];
        args.push(format!("--home={}", self.home.display()));
        if verb == "restore"
            && let Sandbox::Systemd {
                login_gid: Some(gid),
                ..
            } = &self.sandbox
        {
            args.push(format!("--login-gid={gid}"));
        }
        args
    }

    fn command(&self, verb: &str) -> Command {
        let mut command = match &self.sandbox {
            Sandbox::Local => Command::new(&self.fleetd),
            Sandbox::Systemd {
                systemd_run,
                account,
                login_gid,
            } => {
                let mut command = Command::new(systemd_run);
                command
                    .args(unit_args(self, *account, *login_gid))
                    .arg(&self.fleetd);
                command
            }
        };
        command
            .args(self.argv(verb))
            .env_clear()
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// Runs the collect child and returns the archive it prints.
    ///
    /// # Errors
    ///
    /// [`BackupError::TooLarge`] when the child reports it or prints more than the archive cap,
    /// [`BackupError::Io`] on any other failure, including [`CHILD_TIMEOUT`].
    pub async fn collect(&self) -> Result<Vec<u8>, BackupError> {
        let mut command = self.command("collect");
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        let mut child = command.spawn().map_err(|_| BackupError::Io)?;
        let stdout = child.stdout.take().ok_or(BackupError::Io)?;
        let work = async {
            let mut archive = Vec::new();
            stdout
                .take(MAX_BOX_BACKUP_ARCHIVE_BYTES as u64 + 1)
                .read_to_end(&mut archive)
                .await
                .map_err(|_| BackupError::Io)?;
            if archive.len() > MAX_BOX_BACKUP_ARCHIVE_BYTES {
                let _ = child.kill().await;
                return Err(BackupError::TooLarge);
            }
            let status = child.wait().await.map_err(|_| BackupError::Io)?;
            match status.code() {
                Some(0) => Ok(archive),
                Some(EXIT_TOO_LARGE) => Err(BackupError::TooLarge),
                _ => Err(BackupError::Io),
            }
        };
        tokio::time::timeout(CHILD_TIMEOUT, work)
            .await
            .unwrap_or(Err(BackupError::Io))
    }

    /// Runs the restore child with `archive` on its stdin.
    ///
    /// # Errors
    ///
    /// [`BackupError::TooLarge`] when the child reports it, [`BackupError::Io`] on any other
    /// failure, including [`CHILD_TIMEOUT`].
    pub async fn restore(&self, archive: Vec<u8>) -> Result<(), BackupError> {
        let mut command = self.command("restore");
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        let mut child = command.spawn().map_err(|_| BackupError::Io)?;
        let mut stdin = child.stdin.take().ok_or(BackupError::Io)?;
        let work = async {
            let feed = async move {
                let _ = stdin.write_all(&archive).await;
                let _ = stdin.shutdown().await;
            };
            let (status, ()) = tokio::join!(child.wait(), feed);
            match status.map_err(|_| BackupError::Io)?.code() {
                Some(0) => Ok(()),
                Some(EXIT_TOO_LARGE) => Err(BackupError::TooLarge),
                _ => Err(BackupError::Io),
            }
        };
        tokio::time::timeout(CHILD_TIMEOUT, work)
            .await
            .unwrap_or(Err(BackupError::Io))
    }
}

fn unit_args(exec: &Exec, account: StatusAccount, login_gid: Option<u32>) -> Vec<String> {
    let mut args: Vec<String> = [
        "--wait".to_owned(),
        "--pipe".to_owned(),
        "--quiet".to_owned(),
        "--collect".to_owned(),
        format!("--unit={UNIT}"),
        format!("--uid={}", account.uid),
        format!("--gid={}", account.gid),
    ]
    .into();
    if let Some(gid) = login_gid {
        args.push(format!("--property=SupplementaryGroups={gid}"));
    }
    args.extend([
        "--property=ProtectSystem=strict".to_owned(),
        format!("--property=ReadWritePaths={}", exec.home.display()),
        "--property=PrivateTmp=yes".to_owned(),
        "--property=NoNewPrivileges=yes".to_owned(),
        "--property=CapabilityBoundingSet=".to_owned(),
        "--property=KillMode=control-group".to_owned(),
        format!("--property=RuntimeMaxSec={}", CHILD_TIMEOUT.as_secs() + 10),
        "--".to_owned(),
    ]);
    args
}
