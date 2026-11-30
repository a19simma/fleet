//! Where `claude auth status` runs for the login reporter.
//!
//! A box user owns the login directory and writes it, so fleetd never runs the check as itself
//! (ADR-0094). [`StatusRunner::Systemd`] starts it in a transient `fleet-login-status@<name>`
//! unit under the uid of `login_status_user`. [`StatusRunner::Local`] runs it as a child of
//! fleetd, for a host without systemd and for tests.
//!
//! [`StatusRunner::JobCheck`] starts `fleetd login-probe` in a `fleet-login-probe@<name>` unit
//! under the job account with the sandbox of the job unit, so a login that the box user can use
//! and a job cannot is seen (ADR-0135).

use std::path::{Path, PathBuf};
use std::time::Duration;

use fleet_core::LoginName;
use tokio::process::Command;

use crate::login::{AccessError, LoginAccess, collect, local_status};
use crate::systemd::Ctl;

/// Absolute path of `systemd-run`.
pub const SYSTEMD_RUN_BIN: &str = "/usr/bin/systemd-run";

/// Longest a status unit may live, the backstop behind the client-side timeout.
pub const STATUS_UNIT_MAX: Duration = Duration::from_secs(60);

/// Prefix of the transient unit name, followed by the login name.
pub const STATUS_UNIT_PREFIX: &str = "fleet-login-status@";

/// Prefix of the transient job-account probe unit name, followed by the login name.
pub const PROBE_UNIT_PREFIX: &str = "fleet-login-probe@";

/// The account a status unit runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusAccount {
    /// Uid of `login_status_user`.
    pub uid: u32,
    /// Primary gid of `login_status_user`.
    pub gid: u32,
}

impl StatusAccount {
    /// Resolves `user` against `passwd` (`/etc/passwd` format). Uid 0 and `fleetd_uid` are
    /// refused: fleetd does not run the check as itself or as root.
    ///
    /// # Errors
    ///
    /// [`AccessError::User`] when the name is unknown or refused.
    pub fn resolve(user: &str, passwd: &[u8], fleetd_uid: u32) -> Result<Self, AccessError> {
        crate::shell::passwd_account(passwd, user)
            .filter(|account| account.uid != 0 && account.uid != fleetd_uid)
            .map(|account| Self {
                uid: account.uid,
                gid: account.gid,
            })
            .ok_or(AccessError::User)
    }
}

/// How the status check of one login runs.
#[derive(Debug, Clone)]
pub(crate) enum StatusRunner {
    /// A child of fleetd.
    Local {
        /// The `claude` binary.
        claude_bin: PathBuf,
    },
    /// A transient systemd unit.
    Systemd(SystemdStatus),
    /// A transient systemd unit that probes the login as the job account.
    JobCheck(SystemdJobCheck),
    /// A recording stand-in that blocks on one login.
    #[cfg(test)]
    Probe(std::sync::Arc<Probe>),
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) struct Probe {
    pub(crate) ran: std::sync::Mutex<Vec<LoginName>>,
    pub(crate) block: LoginName,
    pub(crate) entered: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
}

impl StatusRunner {
    pub(crate) async fn run(
        &self,
        name: &LoginName,
        config_dir: &Path,
        limit: Duration,
    ) -> Option<(Option<i32>, Vec<u8>)> {
        match self {
            Self::Local { claude_bin } => local_status(claude_bin, config_dir, limit).await,
            Self::Systemd(status) => status.run(name, config_dir, limit).await,
            Self::JobCheck(check) => check.run(name, config_dir, limit).await,
            #[cfg(test)]
            Self::Probe(probe) => {
                probe
                    .ran
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(name.clone());
                if *name == probe.block {
                    probe.entered.notify_one();
                    probe.release.notified().await;
                }
                Some((Some(0), Vec::new()))
            }
        }
    }
}

/// The settings of the transient status unit.
#[derive(Debug, Clone)]
pub(crate) struct SystemdStatus {
    pub(crate) systemd_run: PathBuf,
    pub(crate) systemctl: PathBuf,
    pub(crate) exe: PathBuf,
    pub(crate) claude_bin: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) account: StatusAccount,
    pub(crate) access: LoginAccess,
}

impl SystemdStatus {
    fn unit(name: &LoginName) -> String {
        format!("{STATUS_UNIT_PREFIX}{}.service", name.as_str())
    }

    /// The `systemd-run` argument list for the login `name` whose directory is `config_dir`.
    pub(crate) fn argv(&self, name: &LoginName, config_dir: &Path) -> Vec<String> {
        vec![
            "--wait".to_owned(),
            "--pipe".to_owned(),
            "--quiet".to_owned(),
            "--collect".to_owned(),
            format!("--unit={}", Self::unit(name)),
            format!("--uid={}", self.account.uid),
            format!("--gid={}", self.account.gid),
            format!("--property=SupplementaryGroups={}", self.access.gid),
            "--property=ProtectSystem=strict".to_owned(),
            "--property=ProtectHome=tmpfs".to_owned(),
            format!("--property=BindPaths=-{}", self.root.display()),
            format!("--property=ReadWritePaths=-{}", self.root.display()),
            "--property=NoNewPrivileges=yes".to_owned(),
            "--property=CapabilityBoundingSet=".to_owned(),
            "--property=KillMode=control-group".to_owned(),
            format!("--property=RuntimeMaxSec={}", STATUS_UNIT_MAX.as_secs()),
            format!("--setenv=CLAUDE_CONFIG_DIR={}", config_dir.display()),
            "--".to_owned(),
            self.exe.display().to_string(),
            "login-check".to_owned(),
            format!("--dir={}", config_dir.display()),
            "--".to_owned(),
        ]
        .into_iter()
        .chain(crate::login::PICKUP.map(str::to_owned))
        .chain([
            self.claude_bin.display().to_string(),
            "auth".to_owned(),
            "status".to_owned(),
        ])
        .collect()
    }

    async fn run(
        &self,
        name: &LoginName,
        config_dir: &Path,
        limit: Duration,
    ) -> Option<(Option<i32>, Vec<u8>)> {
        let ctl = Ctl::new(&self.systemctl);
        if !ctl.is_absolute() || !self.systemd_run.is_absolute() || !self.exe.is_absolute() {
            return None;
        }
        let mut command = Command::new(&self.systemd_run);
        command.args(self.argv(name, config_dir)).env_clear();
        let outcome = collect(command, limit).await;
        if outcome.is_none() {
            let unit = Self::unit(name);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = ctl.run(&["kill", "--kill-whom=all", "--signal=SIGKILL", &unit]);
                let _ = ctl.run(&["stop", &unit]);
            })
            .await;
        }
        outcome
    }
}

/// The settings of the transient job-account probe unit.
#[derive(Debug, Clone)]
pub(crate) struct SystemdJobCheck {
    pub(crate) systemd_run: PathBuf,
    pub(crate) systemctl: PathBuf,
    pub(crate) exe: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) account: StatusAccount,
    pub(crate) access: LoginAccess,
}

impl SystemdJobCheck {
    fn unit(name: &LoginName) -> String {
        format!("{PROBE_UNIT_PREFIX}{}.service", name.as_str())
    }

    /// The `systemd-run` argument list for the login `name` whose directory is `config_dir`. The
    /// properties are those of `fleet-agent@.service` that shape what the account can open.
    pub(crate) fn argv(&self, name: &LoginName, config_dir: &Path) -> Vec<String> {
        vec![
            "--wait".to_owned(),
            "--pipe".to_owned(),
            "--quiet".to_owned(),
            "--collect".to_owned(),
            format!("--unit={}", Self::unit(name)),
            format!("--uid={}", self.account.uid),
            format!("--gid={}", self.account.gid),
            format!("--property=SupplementaryGroups={}", self.access.gid),
            "--property=ProtectSystem=strict".to_owned(),
            "--property=ProtectHome=tmpfs".to_owned(),
            format!("--property=BindPaths=-{}", self.root.display()),
            format!("--property=ReadWritePaths=-{}", self.root.display()),
            "--property=NoNewPrivileges=yes".to_owned(),
            "--property=CapabilityBoundingSet=".to_owned(),
            "--property=ProtectProc=invisible".to_owned(),
            "--property=PrivateNetwork=yes".to_owned(),
            "--property=PrivateTmp=yes".to_owned(),
            "--property=RestrictSUIDSGID=yes".to_owned(),
            "--property=LockPersonality=yes".to_owned(),
            "--property=KillMode=control-group".to_owned(),
            "--property=MemoryMax=256M".to_owned(),
            "--property=TasksMax=64".to_owned(),
            format!("--property=RuntimeMaxSec={}", STATUS_UNIT_MAX.as_secs()),
            "--".to_owned(),
            self.exe.display().to_string(),
            "login-probe".to_owned(),
            format!("--dir={}", config_dir.display()),
        ]
    }

    async fn run(
        &self,
        name: &LoginName,
        config_dir: &Path,
        limit: Duration,
    ) -> Option<(Option<i32>, Vec<u8>)> {
        let ctl = Ctl::new(&self.systemctl);
        if !ctl.is_absolute() || !self.systemd_run.is_absolute() || !self.exe.is_absolute() {
            return None;
        }
        let mut command = Command::new(&self.systemd_run);
        command.args(self.argv(name, config_dir)).env_clear();
        let outcome = collect(command, limit).await;
        if outcome.is_none() {
            let unit = Self::unit(name);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = ctl.run(&["kill", "--kill-whom=all", "--signal=SIGKILL", &unit]);
                let _ = ctl.run(&["stop", &unit]);
            })
            .await;
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn name() -> LoginName {
        LoginName::new("personal").expect("valid login name")
    }

    fn status(dir: &Path) -> SystemdStatus {
        SystemdStatus {
            systemd_run: dir.join("systemd-run"),
            systemctl: dir.join("systemctl"),
            exe: PathBuf::from("/usr/local/bin/fleetd"),
            claude_bin: PathBuf::from("/usr/local/bin/claude-real"),
            root: PathBuf::from("/home/user/.claude-logins"),
            account: StatusAccount {
                uid: 1001,
                gid: 1001,
            },
            access: LoginAccess {
                uid: 1001,
                gid: 2000,
            },
        }
    }

    fn script(dir: &Path, file: &str, body: &str) -> TestResult {
        let path = dir.join(file);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[test]
    fn the_argv_carries_the_status_uid_the_login_group_and_absolute_paths() {
        let status = status(Path::new("/x"));
        let argv = status.argv(&name(), Path::new("/home/user/.claude-logins/personal"));
        assert_eq!(
            argv,
            [
                "--wait",
                "--pipe",
                "--quiet",
                "--collect",
                "--unit=fleet-login-status@personal.service",
                "--uid=1001",
                "--gid=1001",
                "--property=SupplementaryGroups=2000",
                "--property=ProtectSystem=strict",
                "--property=ProtectHome=tmpfs",
                "--property=BindPaths=-/home/user/.claude-logins",
                "--property=ReadWritePaths=-/home/user/.claude-logins",
                "--property=NoNewPrivileges=yes",
                "--property=CapabilityBoundingSet=",
                "--property=KillMode=control-group",
                "--property=RuntimeMaxSec=60",
                "--setenv=CLAUDE_CONFIG_DIR=/home/user/.claude-logins/personal",
                "--",
                "/usr/local/bin/fleetd",
                "login-check",
                "--dir=/home/user/.claude-logins/personal",
                "--",
                "/bin/sh",
                "-c",
                crate::login::PICKUP[2],
                "sh",
                "/usr/local/bin/claude-real",
                "auth",
                "status",
            ]
        );
    }

    fn job_check(dir: &Path) -> SystemdJobCheck {
        SystemdJobCheck {
            systemd_run: dir.join("systemd-run"),
            systemctl: dir.join("systemctl"),
            exe: PathBuf::from("/usr/local/bin/fleetd"),
            root: PathBuf::from("/home/user/.claude-logins"),
            account: StatusAccount {
                uid: 1002,
                gid: 1003,
            },
            access: LoginAccess {
                uid: 1001,
                gid: 2000,
            },
        }
    }

    #[test]
    fn the_probe_argv_carries_the_job_account_the_login_group_and_the_job_sandbox() {
        let argv = job_check(Path::new("/x"))
            .argv(&name(), Path::new("/home/user/.claude-logins/personal"));
        assert_eq!(
            argv,
            [
                "--wait",
                "--pipe",
                "--quiet",
                "--collect",
                "--unit=fleet-login-probe@personal.service",
                "--uid=1002",
                "--gid=1003",
                "--property=SupplementaryGroups=2000",
                "--property=ProtectSystem=strict",
                "--property=ProtectHome=tmpfs",
                "--property=BindPaths=-/home/user/.claude-logins",
                "--property=ReadWritePaths=-/home/user/.claude-logins",
                "--property=NoNewPrivileges=yes",
                "--property=CapabilityBoundingSet=",
                "--property=ProtectProc=invisible",
                "--property=PrivateNetwork=yes",
                "--property=PrivateTmp=yes",
                "--property=RestrictSUIDSGID=yes",
                "--property=LockPersonality=yes",
                "--property=KillMode=control-group",
                "--property=MemoryMax=256M",
                "--property=TasksMax=64",
                "--property=RuntimeMaxSec=60",
                "--",
                "/usr/local/bin/fleetd",
                "login-probe",
                "--dir=/home/user/.claude-logins/personal",
            ]
        );
    }

    #[tokio::test]
    async fn a_timed_out_probe_unit_is_killed_and_stopped_through_systemctl() -> TestResult {
        let dir = tempfile::tempdir()?;
        script(dir.path(), "systemd-run", "exec sleep 30")?;
        script(
            dir.path(),
            "systemctl",
            "echo \"$@\" >> \"$(dirname \"$0\")/calls\"",
        )?;
        let runner = StatusRunner::JobCheck(job_check(dir.path()));
        let outcome = runner
            .run(
                &name(),
                Path::new("/home/user/.claude-logins/personal"),
                Duration::from_secs(1),
            )
            .await;
        assert_eq!(outcome, None);
        let calls = std::fs::read_to_string(dir.path().join("calls"))?;
        assert_eq!(
            calls,
            "kill --kill-whom=all --signal=SIGKILL fleet-login-probe@personal.service\nstop fleet-login-probe@personal.service\n"
        );
        Ok(())
    }

    #[test]
    fn the_status_account_refuses_root_fleetd_and_an_unknown_name() {
        let passwd = b"root:x:0:0::/root:/bin/sh\nfleetd:x:990:990::/:/bin/sh\nuser:x:1001:1001::/home/user:/bin/sh\n";
        assert_eq!(
            StatusAccount::resolve("user", passwd, 990),
            Ok(StatusAccount {
                uid: 1001,
                gid: 1001
            })
        );
        for refused in ["root", "fleetd", "nobody"] {
            assert_eq!(
                StatusAccount::resolve(refused, passwd, 990),
                Err(AccessError::User)
            );
        }
    }

    #[tokio::test]
    async fn the_unit_exit_code_and_output_reach_the_caller() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("code"), "1")?;
        script(
            dir.path(),
            "systemd-run",
            "d=$(dirname \"$0\")\nprintf '%s\\n' \"$@\" > \"$d/argv\"\necho '{\"loginExpiresAt\":5}'\nexit $(cat \"$d/code\")",
        )?;
        script(dir.path(), "systemctl", "exit 0")?;
        let runner = StatusRunner::Systemd(status(dir.path()));
        let outcome = runner
            .run(
                &name(),
                Path::new("/home/user/.claude-logins/personal"),
                Duration::from_secs(20),
            )
            .await;
        assert_eq!(
            outcome,
            Some((Some(1), b"{\"loginExpiresAt\":5}\n".to_vec()))
        );
        let argv = std::fs::read_to_string(dir.path().join("argv"))?;
        assert!(argv.contains("--uid=1001\n"));
        assert!(argv.contains("--unit=fleet-login-status@personal.service\n"));
        Ok(())
    }

    #[tokio::test]
    async fn a_timed_out_unit_is_killed_and_stopped_through_systemctl() -> TestResult {
        let dir = tempfile::tempdir()?;
        script(dir.path(), "systemd-run", "exec sleep 30")?;
        script(
            dir.path(),
            "systemctl",
            "echo \"$@\" >> \"$(dirname \"$0\")/calls\"",
        )?;
        let runner = StatusRunner::Systemd(status(dir.path()));
        let outcome = runner
            .run(
                &name(),
                Path::new("/home/user/.claude-logins/personal"),
                Duration::from_secs(1),
            )
            .await;
        assert_eq!(outcome, None);
        let calls = std::fs::read_to_string(dir.path().join("calls"))?;
        assert_eq!(
            calls,
            "kill --kill-whom=all --signal=SIGKILL fleet-login-status@personal.service\nstop fleet-login-status@personal.service\n"
        );
        Ok(())
    }
}
