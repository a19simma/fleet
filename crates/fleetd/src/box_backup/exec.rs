//! Runs the collect and restore children as the box user.
//!
//! fleetd never reads or writes the box home itself. [`Exec`] starts `fleetd box-backup collect`
//! or `fleetd box-backup restore` in a transient systemd unit under the box uid, or as a plain
//! child where there is no systemd (tests and hosts without it). A child prints nothing fleetd
//! forwards: its exit code carries the outcome, and fleetd logs only the fixed words of its stderr
//! (`io_kind`, `where`, `step`, `skipped`).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use fleet_core::box_backup::MAX_BOX_BACKUP_ARCHIVE_BYTES;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::archive::{BackupError, Place};
use crate::login_status::StatusAccount;

/// Exit code of a child that stopped on [`BackupError::TooLarge`].
pub const EXIT_TOO_LARGE: i32 = 3;

/// Exit code of a child that stopped on any other [`BackupError`].
pub const EXIT_FAILED: i32 = 1;

/// Longest one child may run: the whole task deadline of the worker, since a restore spends the
/// rest of the 120 second task time to live on the download and the report.
pub const CHILD_TIMEOUT: Duration = super::worker::TASK_DEADLINE;

/// The one capability the collect unit keeps: read and search past file modes.
///
/// A credential that another account rewrote (Claude writes it with mode 0600 under
/// its own uid) stays readable to the collect, and the unit still holds no write bypass.
pub const READ_CAPABILITY: &str = "CAP_DAC_READ_SEARCH";

/// Name of the transient unit. One task runs at a time.
pub const UNIT: &str = "fleet-box-backup.service";

/// How the child starts.
#[derive(Debug, Clone)]
pub enum Sandbox {
    /// A child of fleetd, under fleetd's own uid. Tests only: the daemon never starts one.
    #[cfg(any(test, feature = "testing"))]
    Local,
    /// A transient systemd unit under the box uid.
    Systemd {
        /// Absolute path of `systemd-run`.
        systemd_run: PathBuf,
        /// Absolute path of `systemctl`, which stops a unit that outlives its task.
        systemctl: PathBuf,
        /// The box account.
        account: StatusAccount,
        /// Group of the login directories, kept as a supplementary group of the unit.
        login_gid: Option<u32>,
    },
}

impl Sandbox {
    /// The sandbox of a box whose launcher is systemd and whose box user is neither root nor
    /// fleetd. `None` for anything else: the daemon never runs the children under its own uid.
    #[must_use]
    pub fn production(
        systemd: bool,
        account: StatusAccount,
        fleetd_uid: u32,
        login_gid: Option<u32>,
        tools: [PathBuf; 2],
    ) -> Option<Self> {
        let [systemd_run, systemctl] = tools;
        (systemd && account.uid != 0 && account.uid != fleetd_uid).then_some(Self::Systemd {
            systemd_run,
            systemctl,
            account,
            login_gid,
        })
    }

    fn guard(&self) -> UnitGuard {
        match self {
            #[cfg(any(test, feature = "testing"))]
            Self::Local => UnitGuard(None),
            Self::Systemd { systemctl, .. } => UnitGuard(Some(systemctl.clone())),
        }
    }
}

/// Stops the transient unit when dropped while armed, so a timeout or a cancelled task leaves no
/// unit running as the box user.
struct UnitGuard(Option<PathBuf>);

impl UnitGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for UnitGuard {
    fn drop(&mut self) {
        if let Some(systemctl) = self.0.take() {
            let _ = std::process::Command::new(systemctl)
                .args(["stop", "--no-block", UNIT])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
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
            #[cfg(any(test, feature = "testing"))]
            Sandbox::Local => Command::new(&self.fleetd),
            Sandbox::Systemd {
                systemd_run,
                account,
                login_gid,
                ..
            } => {
                let mut command = Command::new(systemd_run);
                command
                    .args(unit_args(self, *account, *login_gid, verb == "collect"))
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
    /// [`BackupError::Io`] on any other failure, including [`CHILD_TIMEOUT`]. Each failure logs
    /// its class (`io_kind` or `exit_code`) and never a path.
    pub async fn collect(&self) -> Result<Collected, BackupError> {
        let mut command = self.command("collect");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut guard = self.sandbox.guard();
        let mut child = command.spawn().map_err(|err| {
            tracing::warn!(io_kind = ?err.kind(), "box backup collect child did not start");
            BackupError::Io(err.kind())
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or(BackupError::Io(std::io::ErrorKind::BrokenPipe))?;
        let mut tail = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(drain(stderr)));
        let work = async {
            let mut archive = Vec::new();
            stdout
                .take(MAX_BOX_BACKUP_ARCHIVE_BYTES as u64 + 1)
                .read_to_end(&mut archive)
                .await
                .map_err(|err| {
                    tracing::warn!(io_kind = ?err.kind(), "box backup collect output unreadable");
                    BackupError::Io(err.kind())
                })?;
            if archive.len() > MAX_BOX_BACKUP_ARCHIVE_BYTES {
                let _ = child.kill().await;
                return Err(BackupError::TooLarge);
            }
            let status = child.wait().await.map_err(|err| {
                tracing::warn!(io_kind = ?err.kind(), "box backup collect child not awaited");
                BackupError::Io(err.kind())
            })?;
            guard.disarm();
            let report = finish_drain(tail.take()).await;
            match status.code() {
                Some(0) => {
                    let skipped = report.skipped.unwrap_or(0);
                    if skipped > 0 {
                        tracing::warn!(skipped, "box backup left out unreadable files");
                    }
                    Ok(Collected { archive, skipped })
                }
                Some(EXIT_TOO_LARGE) => Err(BackupError::TooLarge),
                code => {
                    tracing::warn!(
                        exit_code = ?code,
                        io_kind = report.io_kind.as_deref(),
                        r#where = report.place,
                        "box backup collect child failed"
                    );
                    Err(BackupError::Io(std::io::ErrorKind::Other))
                }
            }
        };
        let outcome = tokio::time::timeout(CHILD_TIMEOUT, work).await;
        if let Some(task) = tail {
            task.abort();
        }
        outcome.unwrap_or_else(|_| {
            tracing::warn!(io_kind = ?std::io::ErrorKind::TimedOut, "box backup collect timed out");
            Err(BackupError::Io(std::io::ErrorKind::TimedOut))
        })
    }

    /// Runs the restore child with `archive` on its stdin.
    ///
    /// # Errors
    ///
    /// [`BackupError::TooLarge`] when the child reports it, [`BackupError::Io`] on any other
    /// failure, including [`CHILD_TIMEOUT`]. A failure logs the class of the entry and the numeric
    /// owner and mode of the directory that failed.
    pub async fn restore(&self, archive: Vec<u8>) -> Result<Restored, BackupError> {
        let mut command = self.command("restore");
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut guard = self.sandbox.guard();
        let mut child = command.spawn().map_err(|err| {
            tracing::warn!(io_kind = ?err.kind(), "box backup restore child did not start");
            BackupError::Io(err.kind())
        })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or(BackupError::Io(std::io::ErrorKind::BrokenPipe))?;
        let mut tail = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(drain(stderr)));
        let work = async {
            let feed = async move {
                let _ = stdin.write_all(&archive).await;
                let _ = stdin.shutdown().await;
            };
            let (status, ()) = tokio::join!(child.wait(), feed);
            let status = status.map_err(|err| BackupError::Io(err.kind()))?;
            guard.disarm();
            let report = finish_drain(tail.take()).await;
            match status.code() {
                Some(0) => {
                    if !report.skipped_places.is_empty() {
                        tracing::warn!(
                            skipped = report.skipped_places.len(),
                            "box restore left out entries the home does not let the box user write"
                        );
                    }
                    Ok(Restored {
                        skipped: report.skipped_places,
                    })
                }
                Some(EXIT_TOO_LARGE) => Err(BackupError::TooLarge),
                code => {
                    tracing::warn!(
                        exit_code = ?code,
                        io_kind = report.io_kind.as_deref(),
                        r#where = report.place,
                        step = report.step,
                        dir_uid = report.dir_uid,
                        dir_gid = report.dir_gid,
                        dir_mode = report.dir_mode.map(|mode| format!("{mode:o}")).as_deref(),
                        "box backup restore child failed"
                    );
                    Err(BackupError::Io(std::io::ErrorKind::Other))
                }
            }
        };
        let outcome = tokio::time::timeout(CHILD_TIMEOUT, work).await;
        if let Some(task) = tail {
            task.abort();
        }
        outcome.unwrap_or_else(|_| {
            tracing::warn!(io_kind = ?std::io::ErrorKind::TimedOut, "box backup restore timed out");
            Err(BackupError::Io(std::io::ErrorKind::TimedOut))
        })
    }
}

/// What a child said on stderr: the error class, the place and step that failed, and the count of
/// files left out.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    pub(crate) io_kind: Option<String>,
    pub(crate) skipped: Option<usize>,
    pub(crate) place: Option<&'static str>,
    pub(crate) step: Option<&'static str>,
    pub(crate) dir_uid: Option<u32>,
    pub(crate) dir_gid: Option<u32>,
    pub(crate) dir_mode: Option<u32>,
    pub(crate) skipped_places: Vec<Place>,
}

fn decimal(text: &str) -> Option<u32> {
    (!text.is_empty() && text.len() <= 10 && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

fn octal(text: &str) -> Option<u32> {
    (!text.is_empty() && text.len() <= 4 && text.bytes().all(|byte| matches!(byte, b'0'..=b'7')))
        .then(|| u32::from_str_radix(text, 8).ok())
        .flatten()
}

const PLACES: [&str; 4] = ["logins", "claude_dir", "claude_json", "other"];

const STEPS: [&str; 3] = ["staging", "unpack", "install"];

const REPORT_BYTES: usize = 512;

/// What a successful restore returns.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Restored {
    /// Classes of the entries left out because the box user could not write the home.
    pub skipped: Vec<Place>,
}

/// What a successful collect returns: the archive and the count of unreadable entries left out.
#[derive(Debug)]
pub struct Collected {
    /// The gzip archive the child printed.
    pub archive: Vec<u8>,
    /// Entries left out because the box user could not read them.
    pub skipped: usize,
}

struct Tail {
    bytes: Vec<u8>,
    cut: bool,
}

async fn drain(mut stderr: tokio::process::ChildStderr) -> Tail {
    let mut tail = Tail {
        bytes: Vec::new(),
        cut: false,
    };
    let mut chunk = [0_u8; 256];
    while let Ok(read) = stderr.read(&mut chunk).await {
        let Some(part) = chunk.get(..read).filter(|part| !part.is_empty()) else {
            break;
        };
        tail.bytes.extend_from_slice(part);
        if tail.bytes.len() > REPORT_BYTES {
            let excess = tail.bytes.len() - REPORT_BYTES;
            tail.bytes.drain(..excess);
            tail.cut = true;
        }
    }
    tail
}

async fn finish_drain(task: Option<tokio::task::JoinHandle<Tail>>) -> Report {
    let Some(mut task) = task else {
        return Report::default();
    };
    if let Ok(Ok(tail)) = tokio::time::timeout(Duration::from_secs(2), &mut task).await {
        return parse_report(&tail.bytes, tail.cut);
    }
    task.abort();
    Report::default()
}

pub(crate) fn parse_report(raw: &[u8], cut: bool) -> Report {
    let text = String::from_utf8_lossy(raw);
    let mut lines: Vec<&str> = text.split('\n').collect();
    lines.pop();
    if cut && !lines.is_empty() {
        lines.remove(0);
    }
    let mut report = Report::default();
    for line in lines {
        if let Some(kind) = line.strip_prefix("io_kind=")
            && !kind.is_empty()
            && kind.len() <= 32
            && kind.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            report.io_kind = Some(kind.to_owned());
        } else if let Some(place) = line.strip_prefix("where=")
            && let Some(place) = PLACES.iter().find(|known| **known == place)
        {
            report.place = Some(place);
        } else if let Some(step) = line.strip_prefix("step=")
            && let Some(step) = STEPS.iter().find(|known| **known == step)
        {
            report.step = Some(step);
        } else if let Some(count) = line.strip_prefix("skipped=")
            && let Ok(count) = count.parse()
        {
            report.skipped = Some(count);
        } else if let Some(word) = line.strip_prefix("skipped_place=")
            && let Some(place) = Place::from_word(word)
            && !report.skipped_places.contains(&place)
        {
            report.skipped_places.push(place);
        } else if let Some(text) = line.strip_prefix("dir_uid=") {
            report.dir_uid = decimal(text).or(report.dir_uid);
        } else if let Some(text) = line.strip_prefix("dir_gid=") {
            report.dir_gid = decimal(text).or(report.dir_gid);
        } else if let Some(text) = line.strip_prefix("dir_mode=") {
            report.dir_mode = octal(text).or(report.dir_mode);
        }
    }
    report
}

fn confinement(exec: &Exec) -> Vec<String> {
    let mut args: Vec<String> = [
        "--property=TemporaryFileSystem=/:ro",
        "--property=ProtectProc=invisible",
        "--property=PrivateDevices=yes",
        "--property=SystemCallFilter=~open_by_handle_at name_to_handle_at",
    ]
    .map(str::to_owned)
    .into();
    let mut binds: Vec<String> = READ_ONLY_BINDS.map(str::to_owned).into();
    binds.push(format!("-{}", exec.fleetd.display()));
    binds.push(exec.home.display().to_string());
    args.extend(
        binds
            .into_iter()
            .map(|path| format!("--property=BindReadOnlyPaths={path}")),
    );
    args
}

const READ_ONLY_BINDS: [&str; 5] = ["-/usr", "-/lib", "-/lib64", "-/bin", "-/etc/ld.so.cache"];

fn unit_args(
    exec: &Exec,
    account: StatusAccount,
    login_gid: Option<u32>,
    read_all: bool,
) -> Vec<String> {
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
    if read_all {
        args.push(format!("--property=AmbientCapabilities={READ_CAPABILITY}"));
        args.extend(confinement(exec));
    } else {
        args.push(format!("--property=ReadWritePaths={}", exec.home.display()));
    }
    args.extend([
        "--property=ProtectSystem=strict".to_owned(),
        "--property=PrivateTmp=yes".to_owned(),
        "--property=NoNewPrivileges=yes".to_owned(),
        format!(
            "--property=CapabilityBoundingSet={}",
            if read_all { READ_CAPABILITY } else { "" }
        ),
        "--property=KillMode=control-group".to_owned(),
        format!("--property=RuntimeMaxSec={}", CHILD_TIMEOUT.as_secs() + 10),
        "--".to_owned(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_dropped_armed_guard_stops_the_unit_and_a_disarmed_one_does_not()
    -> Result<(), std::io::Error> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("log");
        let script = dir.path().join("systemctl");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"$@\" >> {}\n", log.display()),
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let mut quiet = UnitGuard(Some(script.clone()));
        quiet.disarm();
        drop(quiet);
        assert!(!log.exists());
        drop(UnitGuard(Some(script)));
        assert_eq!(
            std::fs::read_to_string(&log)?,
            format!("stop --no-block {UNIT}\n")
        );
        Ok(())
    }

    #[test]
    fn a_child_report_yields_only_the_class_and_the_count() {
        let raw = b"/home/box/.claude/secret: denied\nio_kind=PermissionDenied\nio_kind=../x y\nwhere=/home/box/x\nwhere=logins\nstep=/x\nstep=install\nskipped=3\nskipped=x9\nskipped=7";
        assert_eq!(
            parse_report(raw, false),
            Report {
                io_kind: Some("PermissionDenied".to_owned()),
                skipped: Some(3),
                place: Some("logins"),
                step: Some("install"),
                ..Report::default()
            }
        );
    }

    #[test]
    fn a_child_report_yields_the_directory_numbers_and_the_skipped_classes_strictly() {
        let raw = b"dir_uid=+5\ndir_uid=0x10\ndir_uid=2000\ndir_gid=-1\ndir_gid=12345678901\ndir_gid=2001\ndir_mode=9\ndir_mode=77777\ndir_mode=/x\ndir_mode=755\nskipped_place=/home/x\nskipped_place=claude_json\nskipped_place=claude_json\nskipped_place=logins\n";
        let report = parse_report(raw, false);
        assert_eq!(
            (report.dir_uid, report.dir_gid, report.dir_mode),
            (Some(2000), Some(2001), Some(0o755))
        );
        assert_eq!(report.skipped_places, [Place::ClaudeJson, Place::Logins]);
    }

    #[test]
    fn only_the_collect_unit_keeps_the_read_capability() {
        let exec = Exec::new(PathBuf::from("/f"), PathBuf::from("/h"), Sandbox::Local);
        let account = StatusAccount {
            uid: 2000,
            gid: 2000,
        };
        let collect = unit_args(&exec, account, Some(7), true);
        let restore = unit_args(&exec, account, Some(7), false);
        let ambient = format!("--property=AmbientCapabilities={READ_CAPABILITY}");
        let bound = format!("--property=CapabilityBoundingSet={READ_CAPABILITY}");
        assert!(collect.contains(&ambient) && collect.contains(&bound));
        assert!(
            !restore
                .iter()
                .any(|arg| arg.contains("AmbientCapabilities"))
        );
        assert!(restore.contains(&"--property=CapabilityBoundingSet=".to_owned()));
    }

    #[test]
    fn the_daemon_builds_no_sandbox_without_systemd_or_for_root_or_itself() {
        let tools = || [PathBuf::from("/a"), PathBuf::from("/b")];
        let account = |uid| StatusAccount { uid, gid: uid };
        assert!(Sandbox::production(true, account(2000), 990, None, tools()).is_some());
        assert!(Sandbox::production(false, account(2000), 990, None, tools()).is_none());
        assert!(Sandbox::production(true, account(0), 990, None, tools()).is_none());
        assert!(Sandbox::production(true, account(990), 990, None, tools()).is_none());
    }
}
