//! The Box shell service (ADR-0090, ADR-0096).
//!
//! fleetd opens `ServeShell` outbound, offers one session, and on `Start` runs a PTY shell in a
//! transient unit `fleet-shell@<session>.service` through `systemd-run`. A box target runs as
//! the `user` uid in its home. A Job target runs as the configured job account (ADR-0031), in
//! the Job's slice and workdir; the owner of the Job directory is never used, because fleetd
//! owns that directory. The service owns the unit through a guard: a dropped stream, the
//! idle and hard limits, a close frame and the owner's shutdown all end the session and kill the
//! unit. The service never logs a byte of PTY traffic.
//!
//! A Job-target session also ends when the Job's `fleet-agent@<id>.service` unit is no longer
//! live. The check is the [`JobLiveness`] seam, polled by a watcher task the session aborts on
//! every exit. The session then reports [`ShellEndReason::Exited`] with no exit code.
//!
//! The launcher ([`ShellLauncher`]) and the target lookup ([`ShellSites`]) are seams. The
//! systemd launcher is the box implementation; [`LocalLauncher`] runs a plain program on a PTY
//! for tests and hosts without systemd. [`ShellService::serve_session`] works on channels, so a
//! test drives a session without a socket.
//!
//! Every send of a session races the idle limit, the hard limit, the owner's shutdown and the
//! Job-end watcher, so a peer that stops reading cannot hold a session past its limits.
//!
//! PTY output is read into a buffer of [`SHELL_FRAME_MAX`] bytes, so no read is larger than one
//! frame. An inbound data frame over [`SHELL_FRAME_MAX`] ends the session as refused.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_core::{LoginName, SHELL_FRAME_MAX, SHELL_HARD_LIMIT, SHELL_IDLE_LIMIT};
use fleet_proto::v1::fleet_box_shell_client::FleetBoxShellClient;
use fleet_proto::v1::shell_box_frame::Frame as BoxFrame;
use fleet_proto::v1::shell_relay_frame::Frame as RelayFrame;
use fleet_proto::v1::shell_target::Target;
use fleet_proto::v1::{ShellBoxFrame, ShellBoxReady, ShellEndReason, ShellEnded, ShellRelayFrame};
use rustix::process::{Pid, Signal, geteuid, kill_process};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use tonic::{Request, Status};

use crate::system::{fresh_id, now_ms};
use crate::systemd::{Ctl, is_live, unit_name};
use crate::token::Token;
use crate::workspace::validate_job_id;

/// Account the box target runs as.
pub const BOX_SHELL_USER: &str = "user";

/// Program that runs [`TOKEN_SCRIPT`], [`DERIVE_SCRIPT`], [`INSTALL_SCRIPT`] and
/// [`REMOVE_SCRIPT`].
pub const TOKEN_SHELL: &str = "/bin/sh";

/// Shell program the systemd launcher starts.
pub const DEFAULT_SHELL: &str = "/bin/bash";

/// First reconnect delay after a failed `ServeShell` stream.
pub const RECONNECT_FIRST: Duration = Duration::from_secs(1);

/// How long a finished session waits for the server to close its stream, so the end frame
/// queued last is flushed before the call is dropped. Skipped when the owner is shutting down.
pub const END_DRAIN: Duration = Duration::from_secs(2);

/// How long the daemon waits for the shell service to stop at shutdown. [`END_DRAIN`] stays
/// below it.
pub const SHELL_STOP_GRACE: Duration = Duration::from_secs(3);

const _: () = assert!(END_DRAIN.as_millis() < SHELL_STOP_GRACE.as_millis());

/// Attempts to kill and stop a unit that systemd has not loaded yet.
pub const STOP_ATTEMPTS: u32 = 6;

/// Delay between those attempts.
pub const STOP_RETRY: Duration = Duration::from_secs(1);

/// Longest the service waits for one unit stop before it gives up and logs.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Slack added to the hard limit for the unit's own `RuntimeMaxSec`.
pub const RUNTIME_SLACK: Duration = Duration::from_mins(5);

/// Time a Job that never showed an active unit still counts as live.
pub const NEVER_ACTIVE_GRACE: Duration = Duration::from_secs(60);

/// Longest reconnect delay.
pub const RECONNECT_MAX: Duration = Duration::from_secs(30);

pub(crate) const PASSWD_PATH: &str = "/etc/passwd";
const PASSWD_CAP: u64 = 1024 * 1024;
const MAX_ID_LEN: usize = 64;
const MAX_DIMENSION: u32 = 1000;
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const OUTPUT_QUEUE: usize = 8;
const INPUT_QUEUE: usize = 8;
const FRAME_QUEUE: usize = 8;
const JOB_SLICE: &str = "system-fleet\\x2dagent.slice";
const EXIT_POLLS: u32 = 40;
const EXIT_POLL: Duration = Duration::from_millis(50);
const TERM: &str = "xterm-256color";
/// Delay between liveness checks of a Job-target session.
pub const JOB_POLL: Duration = Duration::from_secs(2);

const SHOW_CAP: usize = 4096;
const LIST_CAP: u64 = 64 * 1024;
const MAX_STALE_UNITS: usize = 256;
const MAX_TRACKED_JOBS: usize = 1024;

/// What a shell runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEntry {
    /// A login shell.
    Login,
    /// The fixed [`TOKEN_SCRIPT`] for this login: it reads one setup token and stores it in the
    /// login directory.
    StoreToken(LoginName),
    /// The fixed [`DERIVE_SCRIPT`] for this login: it prints one access-token-only credential
    /// frame.
    DeriveCredential(LoginName),
    /// The fixed [`INSTALL_SCRIPT`] for this login: it reads one frame and installs it.
    InstallCredential(LoginName),
    /// The fixed [`REMOVE_SCRIPT`] for this login: it deletes the login directory.
    RemoveLogin(LoginName),
}

impl ShellEntry {
    fn script(&self) -> Option<(&'static str, &LoginName)> {
        match self {
            Self::Login => None,
            Self::StoreToken(login) => Some((TOKEN_SCRIPT, login)),
            Self::DeriveCredential(login) => Some((DERIVE_SCRIPT, login)),
            Self::InstallCredential(login) => Some((INSTALL_SCRIPT, login)),
            Self::RemoveLogin(login) => Some((REMOVE_SCRIPT, login)),
        }
    }
}

/// The line [`INSTALL_SCRIPT`] prints, after it turned echo off, when it waits for one frame.
pub const LOGIN_INSTALL_READY: &str = "FLEET-LOGIN-INSTALL-READY";

/// The script behind [`ShellEntry::DeriveCredential`], run as `sh -c <script> sh <login>`.
///
/// It refuses a symlinked login directory, a directory holding `oauth-token` (a setup-token
/// login) and a missing `.credentials.json`. It runs `claude auth status` with
/// `CLAUDE_CONFIG_DIR` set to the login directory first, so a refresh the CLI performs on a
/// status call lands before the file is read. `jq` copies `accessToken`, `expiresAt`, `scopes`
/// and `subscriptionType` into one compact line, which drops `refreshToken`. The line is held in
/// a shell variable and refused above
/// [`fleet_core::DERIVED_CREDENTIAL_MAX`] bytes. Output post-processing is off, so the frame
/// carries no carriage return. The script holds no `%`, no `${` and no `$$`, which systemd
/// expands in a unit command line. The frame leaves by a here-document, never an argument.
pub const DERIVE_SCRIPT: &str = "umask 077; LC_ALL=C; d=\"$HOME/.claude-logins/$1\"; \
[ ! -L \"$d\" ] && [ -d \"$d\" ] || exit 1; \
[ ! -e \"$d/oauth-token\" ] || exit 1; \
stty -echo -opost || exit 1; \
CLAUDE_CONFIG_DIR=$d claude auth status >/dev/null 2>&1 || exit 1; \
f=\"$d/.credentials.json\"; \
[ -f \"$f\" ] && [ ! -L \"$f\" ] || exit 1; \
o=$(jq -ce '.claudeAiOauth | select(type == \"object\" and (.accessToken | type == \"string\" and length > 0) and (.expiresAt | type == \"number\")) | {claudeAiOauth: {accessToken, expiresAt, scopes, subscriptionType}}' \"$f\") || exit 1; \
[ -n \"$o\" ] && [ \"$(expr \"$o\" : '.*')\" -lt 4096 ] || exit 1; \
cat <<FLEET_FRAME\n$o\nFLEET_FRAME\n";

/// The script behind [`ShellEntry::InstallCredential`], run as `sh -c <script> sh <login>`.
///
/// It refuses a symlinked or missing login directory and a directory holding `oauth-token`, turns
/// echo and line editing off (a canonical terminal line holds at most 4095 bytes), prints [`LOGIN_INSTALL_READY`] and reads one line of at most
/// [`fleet_core::DERIVED_CREDENTIAL_MAX`] bytes. `jq` accepts it only when it has the single key
/// `claudeAiOauth` holding exactly `accessToken`, `expiresAt`, `scopes` and `subscriptionType`,
/// with a non-empty string token and a numeric expiry, so a `refreshToken` is refused. The umask
/// is 007: both files end with mode 0660 in the group of the setgid login directory. The frame is
/// written by a here-document, never an argument, to a fresh `noclobber` temp file that `mv` renames into place,
/// so a link planted in the group-writable directory is replaced and never followed.
/// `.credentials.json` goes first, then the non-secret sidecar `fanout-expires` with the expiry
/// in epoch milliseconds, which is all fleetd reads.
pub const INSTALL_SCRIPT: &str = "umask 007; LC_ALL=C; d=\"$HOME/.claude-logins/$1\"; \
[ ! -L \"$d\" ] && [ -d \"$d\" ] || exit 1; \
[ ! -e \"$d/oauth-token\" ] || exit 1; \
stty -echo -icanon || exit 1; \
echo FLEET-LOGIN-INSTALL-READY; \
IFS= read -r t || exit 1; \
[ -n \"$t\" ] && [ \"$(expr \"$t\" : '.*')\" -lt 4096 ] || exit 1; \
v=$(jq -ce 'select(keys == [\"claudeAiOauth\"]) | select(.claudeAiOauth | type == \"object\" and (keys == [\"accessToken\", \"expiresAt\", \"scopes\", \"subscriptionType\"]) and (.accessToken | type == \"string\" and length > 0) and (.expiresAt | type == \"number\"))' <<FLEET_FRAME\n$t\nFLEET_FRAME\n) || exit 1; \
[ -n \"$v\" ] || exit 1; \
e=$(jq -r '.claudeAiOauth.expiresAt | floor | tostring' <<FLEET_FRAME\n$v\nFLEET_FRAME\n) || exit 1; \
case $e in ''|*[!0-9]*) exit 1;; esac; \
set -C; \
n=\"$d/.credentials.json.new\"; \
rm -f -- \"$n\"; \
cat > \"$n\" <<FLEET_FRAME\n$v\nFLEET_FRAME\n[ -s \"$n\" ] || { rm -f -- \"$n\"; exit 1; }; \
mv -f -- \"$n\" \"$d/.credentials.json\" || { rm -f -- \"$n\"; exit 1; }; \
m=\"$d/.fanout-expires.new\"; \
rm -f -- \"$m\"; \
echo \"$e\" > \"$m\" || exit 1; \
mv -f -- \"$m\" \"$d/fanout-expires\" || { rm -f -- \"$m\"; exit 1; }";

/// The script behind [`ShellEntry::RemoveLogin`], run as `sh -c <script> sh <login>` (ADR-0112).
///
/// It deletes `$HOME/.claude-logins/<login>` with `rm -rf`, which unlinks a symlink inside the
/// directory and never follows it. It refuses an empty name, a name that starts with a dot or
/// holds a slash, a login directory that is itself a symlink, and a directory the box user does
/// not own, the owner rule of the status sweep. A missing directory is success, so a repeat run
/// is harmless. It exits 1 when the directory is still there afterwards. It prints nothing and
/// holds no `%`, no `${` and no `$$`, which systemd expands in a unit command line.
pub const REMOVE_SCRIPT: &str = "LC_ALL=C; case \"$1\" in ''|.*|*/*) exit 1;; esac; \
d=\"$HOME/.claude-logins/$1\"; \
[ ! -L \"$d\" ] || exit 1; \
[ -e \"$d\" ] || exit 0; \
[ -d \"$d\" ] || exit 1; \
[ -n \"$(find \"$d\" -prune -user \"$(id -u)\")\" ] || exit 1; \
rm -rf -- \"$d\"; \
[ ! -e \"$d\" ] && [ ! -L \"$d\" ] || exit 1";

/// Name of the sidecar [`INSTALL_SCRIPT`] writes next to `.credentials.json`.
pub const FANOUT_EXPIRES_FILE: &str = "fanout-expires";

/// The script behind [`ShellEntry::StoreToken`], run as `sh -c <script> sh <login>`.
///
/// It runs as the box user with a umask of 007, so the token file ends with mode 0660 and the
/// group of the setgid login directory. The token is read by the `read` builtin, checked against
/// `[A-Za-z0-9_-]`, and written by the `echo` builtin to a fresh `noclobber` file that `mv`
/// renames over `oauth-token`, so a link planted in the group-writable directory is replaced and
/// never followed. It never appears in an argument list or the environment. The script holds no
/// `%` and no `$$`, which systemd expands in a unit command line. Echo is off before the ready
/// marker, so the terminal never repeats the token.
pub const TOKEN_SCRIPT: &str = "umask 007; d=\"$HOME/.claude-logins/$1\"; \
[ ! -L \"$d\" ] || exit 1; \
install -d -m 2770 \"$d\" || exit 1; \
stty -echo || exit 1; \
echo FLEET-LOGIN-TOKEN-READY; \
IFS= read -r t || exit 1; \
case $t in ''|*[!A-Za-z0-9_-]*) exit 1;; esac; \
set -C; \
n=\"$d/.oauth-token.new\"; \
rm -f -- \"$n\"; \
echo \"$t\" > \"$n\" || exit 1; \
mv -f -- \"$n\" \"$d/oauth-token\" || { rm -f -- \"$n\"; exit 1; }";

/// Where one shell runs and as whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSite {
    /// What the shell runs.
    pub entry: ShellEntry,
    /// The uid the shell runs as. Never 0 and never fleetd's.
    pub uid: u32,
    /// The gid the shell runs as.
    pub gid: u32,
    /// The directory the shell starts in.
    pub workdir: PathBuf,
    /// The systemd slice the unit joins, when it has one.
    pub slice: Option<String>,
}

/// One shell the launcher starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSpec {
    /// Unit instance name, `[0-9a-z]` only.
    pub session: String,
    /// Where and as whom.
    pub site: ShellSite,
    /// Initial terminal width.
    pub cols: u16,
    /// Initial terminal height.
    pub rows: u16,
}

impl ShellSpec {
    /// The transient unit name for this session.
    #[must_use]
    pub fn unit(&self) -> String {
        format!("fleet-shell@{}.service", self.session)
    }
}

/// A running shell unit. Dropping it kills the unit.
pub trait ShellUnit: Send {
    /// Kills the unit and everything in it. Safe to call twice.
    ///
    /// May block for [`STOP_ATTEMPTS`] retries; the service calls it on a blocking thread.
    fn stop(&mut self);
    /// The exit code once the shell has exited, `None` while it runs or after a signal.
    fn exit_code(&mut self) -> Option<i32>;
    /// Tells the shell its terminal changed size.
    ///
    /// The PTY slave is not the controlling terminal of the launcher process, so the kernel does
    /// not raise `SIGWINCH` itself and the launcher has to be signalled.
    fn resized(&mut self);
}

/// A started shell: the PTY master and the unit that owns the process.
pub struct ShellProcess {
    /// PTY master. Reads give shell output, writes give shell input.
    pub pty: OwnedFd,
    /// The unit; dropping it kills the shell.
    pub unit: Box<dyn ShellUnit>,
}

impl fmt::Debug for ShellProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellProcess").finish_non_exhaustive()
    }
}

/// Starts shells. The seam between the session loop and systemd.
pub trait ShellLauncher: Send + Sync {
    /// Starts the shell for `spec`.
    ///
    /// # Errors
    ///
    /// Fails when the PTY or the unit cannot be made.
    fn launch(&self, spec: &ShellSpec) -> io::Result<ShellProcess>;

    /// Stops units a previous daemon left running. Called once at startup, on a blocking
    /// thread. The default does nothing.
    fn sweep_stale(&self) {}
}

/// Turns a requested target into a [`ShellSite`], or refuses it with `None`.
pub trait ShellSites: Send + Sync {
    /// The site for `target`, `None` when the target is unknown, unsafe or absent.
    fn resolve(&self, target: &Target) -> Option<ShellSite>;
}

/// Says whether a Job still runs. The seam between a Job-target session and the jobs runtime.
pub trait JobLiveness: Send + Sync {
    /// Whether the Job `job_id` still has a live unit. Blocks for one `systemctl` call.
    fn is_live(&self, job_id: &str) -> bool;
}

/// What the liveness check has seen of one Job.
#[derive(Debug, Clone, Copy)]
struct Seen {
    first: std::time::Instant,
    active: bool,
}

/// The production [`JobLiveness`]: the Job's `fleet-agent@<id>.service` unit through `systemctl`.
///
/// A failed call counts as live, so a `systemctl` fault never kills a session. A Job whose
/// unit was never seen active counts as live until `grace` has passed, so a unit that is not
/// loaded yet does not end the shell. Once the unit was seen active, an inactive or absent
/// unit is dead.
#[derive(Debug, Clone)]
pub struct SystemdJobLiveness {
    ctl: Ctl,
    grace: Duration,
    seen: Arc<Mutex<HashMap<String, Seen>>>,
}

impl SystemdJobLiveness {
    /// Checks units through the absolute `systemctl` path.
    #[must_use]
    pub fn new(systemctl: impl Into<PathBuf>) -> Self {
        Self {
            ctl: Ctl::new(systemctl),
            grace: NEVER_ACTIVE_GRACE,
            seen: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Replaces the time a never-active Job counts as live, [`NEVER_ACTIVE_GRACE`] by default.
    #[must_use]
    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    fn show_live(&self, job_id: &str) -> Option<bool> {
        if !self.ctl.is_absolute() {
            return None;
        }
        let unit = unit_name(job_id);
        let output = self
            .ctl
            .command(&["show", &unit, "-p", "ActiveState"])
            .stdout(Stdio::piped())
            .output()
            .ok()?;
        if !output.status.success() || output.stdout.len() > SHOW_CAP {
            return None;
        }
        String::from_utf8(output.stdout)
            .ok()
            .map(|show| is_live(&show))
    }
}

impl JobLiveness for SystemdJobLiveness {
    fn is_live(&self, job_id: &str) -> bool {
        let Some(live) = self.show_live(job_id) else {
            return true;
        };
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.len() >= MAX_TRACKED_JOBS {
            seen.clear();
        }
        let entry = seen.entry(job_id.to_owned()).or_insert_with(|| Seen {
            first: std::time::Instant::now(),
            active: false,
        });
        if live {
            entry.active = true;
            return true;
        }
        let dead = entry.active || entry.first.elapsed() >= self.grace;
        if dead {
            seen.remove(job_id);
        }
        !dead
    }
}

struct Pty {
    master: OwnedFd,
    slave: File,
}

fn open_pty(cols: u16, rows: u16) -> io::Result<Pty> {
    #[cfg(target_os = "linux")]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;
    let master = openpt(flags)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let name = ptsname(&master, Vec::new())?;
    let path = PathBuf::from(OsString::from_vec(name.into_bytes()));
    let slave = OpenOptions::new().read(true).write(true).open(path)?;
    set_size(&master, cols, rows)?;
    Ok(Pty { master, slave })
}

fn set_size(master: impl AsFd, cols: u16, rows: u16) -> io::Result<()> {
    tcsetwinsize(
        master,
        Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok(())
}

fn stdio_from(slave: &File) -> io::Result<[Stdio; 3]> {
    Ok([
        Stdio::from(slave.try_clone()?),
        Stdio::from(slave.try_clone()?),
        Stdio::from(slave.try_clone()?),
    ])
}

/// How often and how long `stop` retries a unit that is not loaded yet.
#[derive(Debug, Clone, Copy)]
struct StopRetry {
    attempts: u32,
    delay: Duration,
}

fn stop_systemd_unit(ctl: &Ctl, unit: &str, retry: StopRetry) {
    let mut stopped = false;
    for attempt in 0..retry.attempts {
        if attempt > 0 {
            std::thread::sleep(retry.delay);
        }
        if ctl
            .run(&["kill", "--kill-whom=all", "--signal=SIGKILL", unit])
            .is_ok()
        {
            stopped = ctl.run(&["stop", unit]).is_ok();
            break;
        }
    }
    if !stopped {
        tracing::warn!("shell unit stop failed");
    }
}

struct ChildUnit {
    child: Child,
    unit: Option<(Ctl, String)>,
    retry: StopRetry,
}

impl ShellUnit for ChildUnit {
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some((ctl, unit)) = self.unit.take() {
            stop_systemd_unit(&ctl, &unit, self.retry);
        }
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.child.try_wait().ok().flatten().and_then(|s| s.code())
    }

    fn resized(&mut self) {
        let pid = i32::try_from(self.child.id()).ok().and_then(Pid::from_raw);
        if let Some(pid) = pid {
            let _ = kill_process(pid, Signal::WINCH);
        }
    }
}

impl Drop for ChildUnit {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some((ctl, unit)) = self.unit.take() {
            let retry = self.retry;
            std::thread::spawn(move || stop_systemd_unit(&ctl, &unit, retry));
        }
    }
}

/// Runs a fixed program on a local PTY with no systemd. The site is ignored.
#[derive(Debug, Clone)]
pub struct LocalLauncher {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

impl LocalLauncher {
    /// A launcher that runs `program` with `args`.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            env: Vec::new(),
        }
    }

    /// Sets one environment variable of the program, next to `TERM`.
    #[must_use]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

impl ShellLauncher for LocalLauncher {
    fn launch(&self, spec: &ShellSpec) -> io::Result<ShellProcess> {
        let pty = open_pty(spec.cols, spec.rows)?;
        let [stdin, stdout, stderr] = stdio_from(&pty.slave)?;
        let child = Command::new(&self.program)
            .args(&self.args)
            .env_clear()
            .env("TERM", TERM)
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()?;
        drop(pty.slave);
        Ok(ShellProcess {
            pty: pty.master,
            unit: Box::new(ChildUnit {
                child,
                unit: None,
                retry: StopRetry {
                    attempts: 1,
                    delay: Duration::ZERO,
                },
            }),
        })
    }
}

/// Runs each shell as a transient `fleet-shell@<session>.service` through `systemd-run --pty`.
///
/// The unit sets `User=` and `Group=` from the site, `WorkingDirectory=`,
/// `KillMode=control-group`, a `RuntimeMaxSec=` of the hard limit plus [`RUNTIME_SLACK`] and,
/// for a Job target, the Job slice. `systemd-run` and `systemctl` run with an empty environment
/// and absolute paths.
#[derive(Debug, Clone)]
pub struct SystemdShellLauncher {
    systemd_run: PathBuf,
    systemctl: PathBuf,
    shell: PathBuf,
    runtime_max: Duration,
    retry: StopRetry,
}

impl SystemdShellLauncher {
    /// A launcher using the given absolute `systemd-run` and `systemctl` paths.
    #[must_use]
    pub fn new(systemd_run: impl Into<PathBuf>, systemctl: impl Into<PathBuf>) -> Self {
        Self {
            systemd_run: systemd_run.into(),
            systemctl: systemctl.into(),
            shell: PathBuf::from(DEFAULT_SHELL),
            runtime_max: SHELL_HARD_LIMIT + RUNTIME_SLACK,
            retry: StopRetry {
                attempts: STOP_ATTEMPTS,
                delay: STOP_RETRY,
            },
        }
    }

    /// Replaces how often and how far apart a stop retries a unit that is not loaded yet,
    /// [`STOP_ATTEMPTS`] and [`STOP_RETRY`] by default.
    #[must_use]
    pub const fn with_stop_retry(mut self, attempts: u32, delay: Duration) -> Self {
        self.retry = StopRetry { attempts, delay };
        self
    }

    fn stale_units(ctl: &Ctl) -> Vec<String> {
        let mut command = ctl.command(&[
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            "--no-pager",
            "--type=service",
            "fleet-shell@*.service",
        ]);
        command.stdout(Stdio::piped());
        let Ok(mut child) = command.spawn() else {
            return Vec::new();
        };
        let mut raw = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            let _ = stdout.take(LIST_CAP + 1).read_to_end(&mut raw);
        }
        let _ = child.wait();
        if raw.len() as u64 > LIST_CAP {
            return Vec::new();
        }
        String::from_utf8_lossy(&raw)
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|unit| shell_unit_name(unit))
            .take(MAX_STALE_UNITS)
            .map(str::to_owned)
            .collect()
    }

    /// The `systemd-run` argument list for `spec`.
    #[must_use]
    pub fn argv(&self, spec: &ShellSpec) -> Vec<String> {
        let mut argv = vec![
            "--pty".to_owned(),
            "--quiet".to_owned(),
            "--collect".to_owned(),
            format!("--unit={}", spec.unit()),
            format!("--uid={}", spec.site.uid),
            format!("--gid={}", spec.site.gid),
            format!("--working-directory={}", spec.site.workdir.display()),
            format!("--setenv=TERM={TERM}"),
            "--property=KillMode=control-group".to_owned(),
            format!("--property=RuntimeMaxSec={}", self.runtime_max.as_secs()),
        ];
        if let Some(slice) = &spec.site.slice {
            argv.push(format!("--slice={slice}"));
        }
        argv.push("--".to_owned());
        match &spec.site.entry {
            ShellEntry::Login => {
                argv.push(self.shell.display().to_string());
                argv.push("-l".to_owned());
            }
            entry => {
                if let Some((script, login)) = entry.script() {
                    argv.push(TOKEN_SHELL.to_owned());
                    argv.push("-c".to_owned());
                    argv.push(script.to_owned());
                    argv.push("sh".to_owned());
                    argv.push(login.as_str().to_owned());
                }
            }
        }
        argv
    }
}

impl ShellLauncher for SystemdShellLauncher {
    fn launch(&self, spec: &ShellSpec) -> io::Result<ShellProcess> {
        let ctl = Ctl::new(&self.systemctl);
        if !ctl.is_absolute() || !self.systemd_run.is_absolute() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let pty = open_pty(spec.cols, spec.rows)?;
        let [stdin, stdout, stderr] = stdio_from(&pty.slave)?;
        let child = Command::new(&self.systemd_run)
            .args(self.argv(spec))
            .env_clear()
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()?;
        drop(pty.slave);
        Ok(ShellProcess {
            pty: pty.master,
            unit: Box::new(ChildUnit {
                child,
                unit: Some((ctl, spec.unit())),
                retry: self.retry,
            }),
        })
    }

    fn sweep_stale(&self) {
        let ctl = Ctl::new(&self.systemctl);
        if !ctl.is_absolute() {
            return;
        }
        let units = Self::stale_units(&ctl);
        let retry = StopRetry {
            attempts: 1,
            delay: Duration::ZERO,
        };
        for unit in &units {
            stop_systemd_unit(&ctl, unit, retry);
        }
        if !units.is_empty() {
            tracing::info!(count = units.len(), "stale shell units stopped");
        }
    }
}

fn shell_unit_name(unit: &str) -> bool {
    unit.strip_prefix("fleet-shell@")
        .and_then(|rest| rest.strip_suffix(".service"))
        .is_some_and(|id| {
            !id.is_empty()
                && id.len() <= MAX_ID_LEN
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        })
}

/// One account line of the passwd file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Account {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) home: PathBuf,
}

pub(crate) fn passwd_account(raw: &[u8], name: &str) -> Option<Account> {
    let line = raw.split(|b| *b == b'\n').find(|line| {
        line.split(|b| *b == b':')
            .next()
            .is_some_and(|field| field == name.as_bytes())
    })?;
    let line = std::str::from_utf8(line).ok()?;
    let mut fields = line.split(':');
    let uid = fields.nth(2)?.parse().ok()?;
    let gid = fields.next()?.parse().ok()?;
    let home = fields.nth(1)?;
    Some(Account {
        uid,
        gid,
        home: PathBuf::from(home),
    })
}

fn safe_job_id(id: &str) -> bool {
    validate_job_id(id).is_ok()
}

/// The production [`ShellSites`]: the box home as `user`, a Job directory as the job account.
///
/// A Job target needs a job account ([`BoxSites::with_job_account`]); without one every Job
/// target is refused. The account's uid must be neither 0 nor fleetd's: the Job directory is
/// owned by fleetd (ADR-0031), so its owner never picks the uid.
#[derive(Debug, Clone)]
pub struct BoxSites {
    passwd: PathBuf,
    jobs_dir: PathBuf,
    job_account: Option<String>,
    box_user: String,
    fleetd_uid: u32,
}

impl BoxSites {
    /// Sites under `jobs_dir`, reading the account list at `/etc/passwd`.
    #[must_use]
    pub fn new(jobs_dir: impl Into<PathBuf>) -> Self {
        Self {
            passwd: PathBuf::from(PASSWD_PATH),
            jobs_dir: jobs_dir.into(),
            job_account: None,
            box_user: BOX_SHELL_USER.to_owned(),
            fleetd_uid: geteuid().as_raw(),
        }
    }

    /// Names the account box-home shells run as, [`BOX_SHELL_USER`] by default.
    #[must_use]
    pub fn with_box_user(mut self, account: impl Into<String>) -> Self {
        self.box_user = account.into();
        self
    }

    /// Replaces the account list path.
    #[must_use]
    pub fn with_passwd(mut self, passwd: impl Into<PathBuf>) -> Self {
        self.passwd = passwd.into();
        self
    }

    /// Names the account Job-target shells run as.
    #[must_use]
    pub fn with_job_account(mut self, account: impl Into<String>) -> Self {
        self.job_account = Some(account.into());
        self
    }

    /// Replaces the uid no shell may run as, fleetd's effective uid by default.
    #[must_use]
    pub const fn with_fleetd_uid(mut self, uid: u32) -> Self {
        self.fleetd_uid = uid;
        self
    }

    fn account(&self, name: &str) -> Option<Account> {
        let mut raw = Vec::new();
        File::open(&self.passwd)
            .ok()?
            .take(PASSWD_CAP + 1)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.len() as u64 > PASSWD_CAP {
            return None;
        }
        passwd_account(&raw, name).filter(|a| a.uid != 0 && a.uid != self.fleetd_uid)
    }

    fn box_site(&self) -> Option<ShellSite> {
        let account = self.account(&self.box_user)?;
        account.home.is_absolute().then_some(ShellSite {
            entry: ShellEntry::Login,
            uid: account.uid,
            gid: account.gid,
            workdir: account.home,
            slice: None,
        })
    }

    fn job_site(&self, job_id: &str) -> Option<ShellSite> {
        if !safe_job_id(job_id) {
            return None;
        }
        let account = self.account(self.job_account.as_deref()?)?;
        let dir = self.jobs_dir.join(job_id);
        fs::symlink_metadata(&dir)
            .ok()?
            .is_dir()
            .then(|| ShellSite {
                entry: ShellEntry::Login,
                uid: account.uid,
                gid: account.gid,
                workdir: dir,
                slice: Some(JOB_SLICE.to_owned()),
            })
    }
}

impl ShellSites for BoxSites {
    fn resolve(&self, target: &Target) -> Option<ShellSite> {
        match target {
            Target::BoxHome(_) => self.box_site(),
            Target::Job(job) => self.job_site(&job.job_id),
            Target::LoginToken(token) => {
                let login = LoginName::new(&token.login).ok()?;
                self.box_site().map(|site| ShellSite {
                    entry: ShellEntry::StoreToken(login),
                    ..site
                })
            }
            Target::LoginDerive(derive) => {
                let login = LoginName::new(&derive.login).ok()?;
                self.box_site().map(|site| ShellSite {
                    entry: ShellEntry::DeriveCredential(login),
                    ..site
                })
            }
            Target::LoginInstall(install) => {
                let login = LoginName::new(&install.login).ok()?;
                self.box_site().map(|site| ShellSite {
                    entry: ShellEntry::InstallCredential(login),
                    ..site
                })
            }
            Target::LoginRemove(remove) => {
                let login = LoginName::new(&remove.login).ok()?;
                self.box_site().map(|site| ShellSite {
                    entry: ShellEntry::RemoveLogin(login),
                    ..site
                })
            }
        }
    }
}

/// Limits of one session. Defaults are the shared constants.
#[derive(Debug, Clone, Copy)]
pub struct ShellLimits {
    /// Longest silence in both directions.
    pub idle: Duration,
    /// Longest session.
    pub hard: Duration,
}

impl Default for ShellLimits {
    fn default() -> Self {
        Self {
            idle: SHELL_IDLE_LIMIT,
            hard: SHELL_HARD_LIMIT,
        }
    }
}

fn ended(reason: ShellEndReason, exit_code: Option<i32>) -> ShellBoxFrame {
    ShellBoxFrame {
        frame: Some(BoxFrame::Ended(ShellEnded {
            reason: reason.into(),
            exit_code,
        })),
    }
}

fn clamp_dimension(value: u32, default: u16) -> u16 {
    if value == 0 {
        default
    } else {
        u16::try_from(value.min(MAX_DIMENSION)).unwrap_or(default)
    }
}

fn session_id() -> String {
    fresh_id(now_ms())
        .to_string()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn spawn_reader(mut file: File, tx: mpsc::Sender<Vec<u8>>) -> JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        let mut buf = vec![0_u8; SHELL_FRAME_MAX];
        loop {
            match file.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    let chunk = buf.get(..n).unwrap_or_default().to_vec();
                    if tx.blocking_send(chunk).is_err() {
                        return;
                    }
                }
            }
        }
    })
}

async fn report_finish(out: &mpsc::Sender<ShellBoxFrame>, finish: Finish, code: Option<i32>) {
    match finish {
        Finish::Report(reason) => {
            let _ = out.send(ended(reason, code)).await;
        }
        Finish::JobEnded => {
            let _ = out.send(ended(ShellEndReason::Exited, None)).await;
        }
        Finish::Lost => {}
    }
}

fn spawn_writer(mut file: File, mut rx: mpsc::Receiver<Vec<u8>>) -> JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        while let Some(chunk) = rx.blocking_recv() {
            if file.write_all(&chunk).is_err() {
                return;
            }
        }
    })
}

fn spawn_job_watch(
    liveness: Arc<dyn JobLiveness>,
    job_id: String,
    poll: Duration,
) -> (JoinHandle<()>, oneshot::Receiver<()>) {
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(poll).await;
            let liveness = Arc::clone(&liveness);
            let id = job_id.clone();
            let live = tokio::task::spawn_blocking(move || liveness.is_live(&id))
                .await
                .unwrap_or(true);
            if !live {
                let _ = tx.send(());
                return;
            }
        }
    });
    (task, rx)
}

async fn job_ended(rx: &mut Option<oneshot::Receiver<()>>) {
    if let Some(rx) = rx
        && rx.await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// How a session ends from the service's side.
enum Finish {
    Report(ShellEndReason),
    JobEnded,
    Lost,
}

/// Everything that ends a session on its own: the owner's shutdown, the Job-end watcher, the
/// hard limit and the idle limit.
struct Gate<'a> {
    shutdown: &'a mut watch::Receiver<bool>,
    job_end: Option<oneshot::Receiver<()>>,
    hard: Instant,
    idle: Duration,
    idle_at: Instant,
}

impl Gate<'_> {
    fn touch(&mut self) {
        self.idle_at = Instant::now() + self.idle;
    }

    async fn tripped(&mut self) -> Finish {
        tokio::select! {
            () = stop_signal(self.shutdown) => Finish::Report(ShellEndReason::BoxGone),
            () = job_ended(&mut self.job_end) => Finish::JobEnded,
            () = tokio::time::sleep_until(self.hard) => Finish::Report(ShellEndReason::HardLimit),
            () = tokio::time::sleep_until(self.idle_at) => Finish::Report(ShellEndReason::Idle),
        }
    }

    async fn race<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Finish> {
        tokio::select! {
            finish = self.tripped() => Err(finish),
            value = work => Ok(value),
        }
    }
}

async fn stop_bounded(mut unit: Box<dyn ShellUnit>) {
    let stopping = tokio::task::spawn_blocking(move || unit.stop());
    if tokio::time::timeout(STOP_TIMEOUT, stopping).await.is_err() {
        tracing::warn!("shell unit stop timed out");
    }
}

/// The session loop and its seams.
pub struct ShellService {
    launcher: Arc<dyn ShellLauncher>,
    sites: Arc<dyn ShellSites>,
    limits: ShellLimits,
    liveness: Option<Arc<dyn JobLiveness>>,
    job_poll: Duration,
    reconnect_first: Duration,
    reconnect_max: Duration,
    end_drain: Duration,
}

impl fmt::Debug for ShellService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellService").finish_non_exhaustive()
    }
}

impl ShellService {
    /// A service over `launcher` and `sites` with the default limits.
    #[must_use]
    pub fn new(launcher: Arc<dyn ShellLauncher>, sites: Arc<dyn ShellSites>) -> Self {
        Self {
            launcher,
            sites,
            limits: ShellLimits::default(),
            liveness: None,
            job_poll: JOB_POLL,
            reconnect_first: RECONNECT_FIRST,
            reconnect_max: RECONNECT_MAX,
            end_drain: END_DRAIN,
        }
    }

    /// Replaces the first and the longest reconnect delay, [`RECONNECT_FIRST`] and
    /// [`RECONNECT_MAX`] by default.
    #[must_use]
    pub const fn with_reconnect(mut self, first: Duration, max: Duration) -> Self {
        self.reconnect_first = first;
        self.reconnect_max = max;
        self
    }

    /// Replaces how long a finished session waits for the server to close its stream,
    /// [`END_DRAIN`] by default.
    #[must_use]
    pub const fn with_end_drain(mut self, drain: Duration) -> Self {
        self.end_drain = drain;
        self
    }

    /// Whether a Job-target session checks that its Job still runs.
    #[must_use]
    pub fn has_job_liveness(&self) -> bool {
        self.liveness.is_some()
    }

    /// Ends a Job-target session when `liveness` reports the Job gone, checked every `poll`.
    #[must_use]
    pub fn with_job_liveness(mut self, liveness: Arc<dyn JobLiveness>, poll: Duration) -> Self {
        self.liveness = Some(liveness);
        self.job_poll = poll;
        self
    }

    /// Replaces the session limits.
    #[must_use]
    pub const fn with_limits(mut self, limits: ShellLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Runs one session over channels.
    ///
    /// Sends `Ready`, waits for `Start`, runs the shell and pumps frames until the shell exits,
    /// the relay closes or errors, a limit passes or `shutdown` resolves. Every exit drops the
    /// unit guard, which kills the shell. Returns whether a shell was started.
    pub async fn serve_session(
        &self,
        mut relay: mpsc::Receiver<Result<ShellRelayFrame, Status>>,
        out: mpsc::Sender<ShellBoxFrame>,
        mut shutdown: watch::Receiver<bool>,
    ) -> bool {
        let ready = ShellBoxFrame {
            frame: Some(BoxFrame::Ready(ShellBoxReady {})),
        };
        if out.send(ready).await.is_err() {
            return false;
        }
        let start = tokio::select! {
            () = stop_signal(&mut shutdown) => return false,
            frame = relay.recv() => match frame {
                Some(Ok(ShellRelayFrame { frame: Some(RelayFrame::Start(start)) })) => start,
                _ => return false,
            },
        };
        let Some(target) = start.target.and_then(|t| t.target) else {
            let _ = out.send(ended(ShellEndReason::Refused, None)).await;
            return false;
        };
        let job_id = match &target {
            Target::Job(job) => Some(job.job_id.clone()),
            Target::BoxHome(_)
            | Target::LoginToken(_)
            | Target::LoginDerive(_)
            | Target::LoginInstall(_)
            | Target::LoginRemove(_) => None,
        };
        let token_login = match &target {
            Target::LoginToken(token) => LoginName::new(&token.login).ok(),
            Target::BoxHome(_)
            | Target::Job(_)
            | Target::LoginDerive(_)
            | Target::LoginInstall(_)
            | Target::LoginRemove(_) => None,
        };
        let Some(site) = self.sites.resolve(&target) else {
            let _ = out.send(ended(ShellEndReason::Refused, None)).await;
            return false;
        };
        let spec = ShellSpec {
            session: session_id(),
            site,
            cols: clamp_dimension(start.cols, DEFAULT_COLS),
            rows: clamp_dimension(start.rows, DEFAULT_ROWS),
        };
        let started = Instant::now();
        if let Some(login) = &token_login {
            tracing::info!(login = login.as_str(), "login token store started");
        }
        let blocking = Arc::clone(&self.launcher);
        let launched = tokio::task::spawn_blocking(move || blocking.launch(&spec)).await;
        let Ok(Ok(process)) = launched else {
            tracing::warn!("shell launch failed");
            let _ = out.send(ended(ShellEndReason::Refused, None)).await;
            return false;
        };
        self.pump(process, job_id, relay, out, shutdown).await;
        if let Some(login) = &token_login {
            tracing::info!(
                login = login.as_str(),
                duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "login token store finished"
            );
        }
        true
    }

    async fn pump(
        &self,
        process: ShellProcess,
        job_id: Option<String>,
        mut relay: mpsc::Receiver<Result<ShellRelayFrame, Status>>,
        out: mpsc::Sender<ShellBoxFrame>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let ShellProcess { pty, mut unit } = process;
        let master = File::from(pty);
        let (Ok(read_file), Ok(write_file)) = (master.try_clone(), master.try_clone()) else {
            stop_bounded(unit).await;
            let _ = out.send(ended(ShellEndReason::Refused, None)).await;
            return;
        };
        let (output_tx, mut output_rx) = mpsc::channel(OUTPUT_QUEUE);
        let (input_tx, input_rx) = mpsc::channel(INPUT_QUEUE);
        let reader = spawn_reader(read_file, output_tx);
        let writer = spawn_writer(write_file, input_rx);
        let watch = job_id
            .zip(self.liveness.clone())
            .map(|(id, liveness)| spawn_job_watch(liveness, id, self.job_poll));
        let (watcher, job_end) = match watch {
            Some((task, rx)) => (Some(task), Some(rx)),
            None => (None, None),
        };
        let mut gate = Gate {
            shutdown: &mut shutdown,
            job_end,
            hard: Instant::now() + self.limits.hard,
            idle: self.limits.idle,
            idle_at: Instant::now() + self.limits.idle,
        };
        let mut pending: Option<Vec<u8>> = None;
        let finish = loop {
            tokio::select! {
                finish = gate.tripped() => break finish,
                permit = input_tx.reserve(), if pending.is_some() => {
                    if let (Ok(permit), Some(data)) = (permit, pending.take()) {
                        permit.send(data);
                    } else {
                        pending = None;
                    }
                }
                chunk = output_rx.recv() => {
                    let Some(data) = chunk else { break Finish::Report(ShellEndReason::Exited) };
                    gate.touch();
                    let frame = ShellBoxFrame { frame: Some(BoxFrame::Data(data)) };
                    match gate.race(out.send(frame)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => break Finish::Lost,
                        Err(finish) => break finish,
                    }
                }
                frame = relay.recv(), if pending.is_none() => {
                    let Some(Ok(frame)) = frame else { break Finish::Lost };
                    match frame.frame {
                        Some(RelayFrame::Data(data)) => {
                            gate.touch();
                            if data.len() > SHELL_FRAME_MAX {
                                break Finish::Report(ShellEndReason::Refused);
                            }
                            pending = Some(data);
                        }
                        Some(RelayFrame::Resize(size)) => {
                            gate.touch();
                            if size.cols > 0 && size.rows > 0 {
                                let cols = clamp_dimension(size.cols, DEFAULT_COLS);
                                let rows = clamp_dimension(size.rows, DEFAULT_ROWS);
                                if set_size(&master, cols, rows).is_ok() {
                                    unit.resized();
                                }
                            }
                        }
                        Some(RelayFrame::Close(_)) => {
                            break Finish::Report(ShellEndReason::ClientClosed);
                        }
                        Some(RelayFrame::Start(_)) | None => {}
                    }
                }
            }
        };
        let mut code = None;
        if matches!(finish, Finish::Report(ShellEndReason::Exited)) {
            for _ in 0..EXIT_POLLS {
                code = unit.exit_code();
                if code.is_some() {
                    break;
                }
                tokio::time::sleep(EXIT_POLL).await;
            }
        }
        stop_bounded(unit).await;
        if let Some(task) = watcher {
            task.abort();
        }
        drop(input_tx);
        reader.abort();
        writer.abort();
        drop(master);
        report_finish(&out, finish, code).await;
    }

    /// Offers sessions to the server until `shutdown` resolves.
    ///
    /// Each pass opens `ServeShell`, serves at most one session and opens again. A pass that
    /// started no shell waits an exponentially longer delay, up to [`RECONNECT_MAX`]. A pass
    /// that started a shell resets the delay and opens the next stream at once. Before the
    /// first pass, units a previous daemon left behind are stopped.
    pub async fn run(self, channel: Channel, token: Token, mut shutdown: watch::Receiver<bool>) {
        let launcher = Arc::clone(&self.launcher);
        let sweep = tokio::task::spawn_blocking(move || launcher.sweep_stale());
        let _ = tokio::time::timeout(STOP_TIMEOUT, sweep).await;
        let mut delay = self.reconnect_first;
        while !*shutdown.borrow() {
            if self.offer(&channel, &token, &shutdown).await {
                delay = self.reconnect_first;
                continue;
            }
            tokio::select! {
                () = stop_signal(&mut shutdown) => return,
                () = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(self.reconnect_max);
        }
    }

    async fn offer(
        &self,
        channel: &Channel,
        token: &Token,
        shutdown: &watch::Receiver<bool>,
    ) -> bool {
        let Ok(authorization) = token.header() else {
            tracing::warn!("shell stream failed: token is not usable");
            return false;
        };
        let (out_tx, out_rx) = mpsc::channel(FRAME_QUEUE);
        let mut request = Request::new(ReceiverStream::new(out_rx));
        request
            .metadata_mut()
            .insert("authorization", authorization);
        let (relay_tx, relay_rx) = mpsc::channel(FRAME_QUEUE);
        let mut client = FleetBoxShellClient::new(channel.clone());
        let bridge = async {
            match client.serve_shell(request).await {
                Ok(response) => {
                    let mut stream = response.into_inner();
                    loop {
                        match stream.message().await {
                            Ok(Some(frame)) => {
                                if relay_tx.send(Ok(frame)).await.is_err() {
                                    return;
                                }
                            }
                            Ok(None) => return,
                            Err(status) => {
                                let _ = relay_tx.send(Err(status)).await;
                                return;
                            }
                        }
                    }
                }
                Err(status) => {
                    tracing::warn!(code = ?status.code(), "shell stream failed");
                    let _ = relay_tx.send(Err(status)).await;
                }
            }
        };
        let session = self.serve_session(relay_rx, out_tx, shutdown.clone());
        tokio::pin!(bridge);
        tokio::pin!(session);
        tokio::select! {
            started = &mut session => {
                if !*shutdown.borrow() {
                    let _ = tokio::time::timeout(self.end_drain, &mut bridge).await;
                }
                started
            }
            () = &mut bridge => session.await,
        }
    }
}

async fn stop_signal(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}
