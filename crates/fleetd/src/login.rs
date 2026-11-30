//! Claude login status reports (ADR-0087, ADR-0094).
//!
//! For each directory under the logins root whose name passes [`LoginName`], fleetd runs
//! `claude auth status` with `CLAUDE_CONFIG_DIR` set to it and reports the result to
//! `ReportLogin`: `ready` for exit 0, `auth_failed` for exit 1 or an expiry in the past, and
//! `loginExpiresAt` when the status output carries one. Any other outcome (a spawn failure, a
//! timeout, another exit code, a name that is not a plain directory) reports nothing, so a
//! transient error leaves the registered state as it was. fleetd lists directory names and
//! never opens `.credentials.json` or any other file in a login directory. A name whose directory
//! fails [`verify`] is skipped. The child runs with
//! a cleared environment: no Fleet token reaches it.
//!
//! Inferred, not part of the design: `claude auth status` writes files in its config directory
//! (anthropics/claude-code issue 105093) and may run `apiKeyHelper` (issue 97770). fleetd opens
//! no file in the login directory itself, but the `claude` it runs does.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fleet_core::{LoginName, MAX_LOGIN_SYNC_NAMES};
use fleet_proto::v1::fleet_logins_client::FleetLoginsClient;
use fleet_proto::v1::{LoginState, ReportLoginRequest, SyncLoginsRequest};
use rustix::fs::{Mode, OFlags};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::{Interval, MissedTickBehavior};
use tonic::Request;
use tonic::transport::Channel;

use crate::login_status::StatusRunner;
use crate::system::now_ms;
use crate::token::Token;
use crate::transport::endpoint;

/// Environment variable holding the absolute path of the logins root.
pub const LOGINS_DIR_ENV: &str = "FLEETD_LOGINS_DIR";

/// The program and script that start a Claude process with the login's setup token.
///
/// The script reads `$CLAUDE_CONFIG_DIR/oauth-token` when it exists and is readable, exports its
/// content as `CLAUDE_CODE_OAUTH_TOKEN` and `exec`s the arguments after the script. The shell
/// reads the file, so fleetd never opens it and the value reaches no env file and no `spec.json`.
pub(crate) const PICKUP: [&str; 4] = [
    "/bin/sh",
    "-c",
    "[ -r \"$CLAUDE_CONFIG_DIR/oauth-token\" ] && CLAUDE_CODE_OAUTH_TOKEN=$(cat \"$CLAUDE_CONFIG_DIR/oauth-token\") && export CLAUDE_CODE_OAUTH_TOKEN; exec \"$@\"",
    "sh",
];

/// The uid that must own a login directory and the gid it must carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginAccess {
    /// Owner of every login directory, the box user.
    pub uid: u32,
    /// Group of every login directory, `fleet-login`.
    pub gid: u32,
}

/// Which name of [`LoginAccess::resolve`] is unknown or refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AccessError {
    /// The login group is not a gid or a name in the group file.
    Group,
    /// The login user is not in the passwd file, or is uid 0 or fleetd's own uid.
    User,
}

impl LoginAccess {
    /// Resolves `group` against `groups` (`/etc/group` format) and `user` against `passwd`
    /// (`/etc/passwd` format). The user must be neither uid 0 nor `fleetd_uid`: fleetd does not
    /// own a login directory.
    ///
    /// # Errors
    ///
    /// [`AccessError::Group`] or [`AccessError::User`] for the name that does not resolve.
    pub fn resolve(
        group: &str,
        user: &str,
        groups: &str,
        passwd: &[u8],
        fleetd_uid: u32,
    ) -> Result<Self, AccessError> {
        let gid = crate::jobenv::group_id(group, groups).ok_or(AccessError::Group)?;
        let account = crate::shell::passwd_account(passwd, user)
            .filter(|account| account.uid != 0 && account.uid != fleetd_uid)
            .ok_or(AccessError::User)?;
        Ok(Self {
            uid: account.uid,
            gid,
        })
    }
}

/// Time between status sweeps.
pub const LOGIN_REPORT_PERIOD: Duration = Duration::from_mins(30);

/// Time between status sweeps of a login that is not yet reported ready.
pub const LOGIN_WATCH_PERIOD: Duration = Duration::from_secs(10);

/// How long after first seeing a login directory the fast watch keeps checking it.
pub const LOGIN_WATCH_WINDOW: Duration = Duration::from_mins(30);

/// Longest a `claude auth status` run may take.
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(20);

/// Most bytes of status output that are parsed. Longer output is ignored.
pub const STATUS_OUTPUT_CAP: usize = 16 * 1024;

/// Most login directories one sweep checks, counted after non-directories and invalid names are
/// filtered out.
pub const MAX_SWEEP_ENTRIES: usize = 64;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// What a status run says about one login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// The login is signed in.
    Ready {
        /// `loginExpiresAt`, in milliseconds since the epoch, when the output has one.
        expires_at_ms: Option<u64>,
    },
    /// The login needs a new sign-in.
    AuthFailed,
    /// The credentials file cannot be made readable by the job group, so every Job of the login
    /// would end with `Not logged in`.
    Unreadable,
    /// The run says nothing about the login.
    Unknown,
}

/// Most bytes of the fan-out sidecar that are read.
const FANOUT_EXPIRES_CAP: u64 = 32;

/// Reads the fan-out expiry sidecar of the login directory `dir`, in epoch milliseconds.
///
/// fleetd opens no credential file, only this non-secret sidecar, and never through a symlink.
pub fn fanout_expiry(dir: &Path) -> Option<u64> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
        .open(dir.join(crate::shell::FANOUT_EXPIRES_FILE))
        .ok()?;
    let mut raw = Vec::new();
    file.take(FANOUT_EXPIRES_CAP + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > FANOUT_EXPIRES_CAP {
        return None;
    }
    std::str::from_utf8(&raw).ok()?.trim().parse().ok()
}

/// Lets an installed fan-out expiry replace the status expiry of a ready login. An expiry at or
/// before `now_ms` is `AuthFailed`, as in [`classify`].
pub(crate) fn with_fanout_expiry(checked: Check, sidecar: Option<u64>, now_ms: u64) -> Check {
    match (checked, sidecar) {
        (Check::Ready { .. }, Some(ms)) if ms <= now_ms => Check::AuthFailed,
        (Check::Ready { .. }, Some(ms)) => Check::Ready {
            expires_at_ms: Some(ms),
        },
        (other, _) => other,
    }
}

/// Reads `loginExpiresAt` from the status output.
///
/// Inferred, not part of the design: the value is milliseconds since the epoch, the unit of
/// [`Check::Ready::expires_at_ms`] and of `ReportLoginRequest.expires_at_ms`. No capture of a
/// real `claude auth status` output confirms it.
fn parse_expiry(stdout: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(stdout)
        .ok()?
        .get("loginExpiresAt")?
        .as_u64()
}

/// Turns an exit code and the status output into a [`Check`].
///
/// Exit 0 is `Ready`, unless the output carries an expiry at or before `now_ms`, which is
/// `AuthFailed`. Exit 1 is `AuthFailed`. [`crate::login_refresh::UNREADABLE_EXIT`] and
/// [`crate::login_refresh::MALFORMED_EXIT`] are `Unreadable`. Anything else is `Unknown`.
pub fn classify(code: Option<i32>, stdout: &[u8], now_ms: u64) -> Check {
    match code {
        Some(0) => {
            let expires_at_ms = parse_expiry(stdout);
            if expires_at_ms.is_some_and(|ms| ms <= now_ms) {
                Check::AuthFailed
            } else {
                Check::Ready { expires_at_ms }
            }
        }
        Some(1) => Check::AuthFailed,
        Some(code)
            if code == i32::from(crate::login_refresh::UNREADABLE_EXIT)
                || code == i32::from(crate::login_refresh::MALFORMED_EXIT) =>
        {
            Check::Unreadable
        }
        _ => Check::Unknown,
    }
}

/// Joins the check as the box user with the probe as the job account.
///
/// Only a login the box user finds `Ready` is probed. A probe that finds the job account unable
/// to use it makes the login `Unreadable`, a probe that says nothing makes it `Unknown`, and a
/// ready probe keeps the owner result with its expiry.
pub(crate) const fn combine(owner: Check, job: Check) -> Check {
    match (owner, job) {
        (Check::Ready { .. }, Check::Ready { .. }) => owner,
        (Check::Ready { .. }, Check::Unreadable) => Check::Unreadable,
        (Check::Ready { .. }, _) => Check::Unknown,
        (other, _) => other,
    }
}

struct KillGroup(Option<rustix::process::Pid>);

impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

pub(crate) async fn collect(
    mut command: Command,
    limit: Duration,
) -> Option<(Option<i32>, Vec<u8>)> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command.spawn().ok()?;
    let group = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw);
    let mut stdout = child.stdout.take()?;
    let work = async {
        let mut buf = Vec::new();
        let cap = u64::try_from(STATUS_OUTPUT_CAP).unwrap_or(u64::MAX);
        let _ = (&mut stdout)
            .take(cap.saturating_add(1))
            .read_to_end(&mut buf)
            .await;
        drop(stdout);
        if buf.len() > STATUS_OUTPUT_CAP {
            buf.clear();
        }
        let status = child.wait().await.ok()?;
        Some((status.code(), buf))
    };
    let _kill = KillGroup(group);
    tokio::time::timeout(limit, work).await.ok().flatten()
}

async fn run_status(
    claude_bin: &Path,
    config_dir: &Path,
    limit: Duration,
) -> Option<(Option<i32>, Vec<u8>)> {
    let [shell, flag, script, name] = PICKUP;
    let mut command = Command::new(shell);
    command
        .args([flag, script, name])
        .arg(claude_bin)
        .args(["auth", "status"])
        .env_clear()
        .env("CLAUDE_CONFIG_DIR", config_dir);
    for name in ["PATH", "HOME"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    collect(command, limit).await
}

pub(crate) async fn local_status(
    claude_bin: &Path,
    config_dir: &Path,
    limit: Duration,
) -> Option<(Option<i32>, Vec<u8>)> {
    run_status(claude_bin, config_dir, limit).await
}

/// Runs `claude auth status` for the login directory `name` at `config_dir` through `runner` and
/// classifies the result.
pub(crate) async fn check(runner: &StatusRunner, name: &LoginName, config_dir: &Path) -> Check {
    match runner.run(name, config_dir, STATUS_TIMEOUT).await {
        Some((code, stdout)) => classify(code, &stdout, now_ms()),
        None => Check::Unknown,
    }
}

/// A login directory that passed [`verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedLogin {
    pub(crate) path: PathBuf,
}

/// A login directory that is missing or does not carry the owner, group and mode of ADR-0095.
///
/// It holds no name, so no client value reaches an error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoginRefused;

#[cfg(any(target_os = "linux", target_os = "android"))]
const PATH_ONLY: OFlags = OFlags::PATH;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const PATH_ONLY: OFlags = OFlags::RDONLY;

/// Checks that the login directory `name` under `root` is the shared directory of ADR-0095.
///
/// The root is opened as a directory and the name is opened relative to it with `O_PATH`,
/// `O_NOFOLLOW` and `O_DIRECTORY`, which needs only search permission on the root. The result is
/// never the target of a link. `fstat` on that descriptor must show owner `access.uid`, group
/// `access.gid`, group read, write and search, and no bit for others. fleetd changes nothing.
///
/// # Errors
///
/// [`LoginRefused`] when the directory cannot be opened or any check fails.
pub(crate) fn verify(
    root: &Path,
    name: &LoginName,
    access: LoginAccess,
) -> Result<VerifiedLogin, LoginRefused> {
    let flags = PATH_ONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let root_fd = rustix::fs::open(root, flags, Mode::empty()).map_err(|_| LoginRefused)?;
    let dir = rustix::fs::openat(
        &root_fd,
        name.as_str(),
        flags | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|_| LoginRefused)?;
    let stat = rustix::fs::fstat(&dir).map_err(|_| LoginRefused)?;
    let bits = stat.st_mode & 0o777;
    let compliant = stat.st_uid == access.uid
        && stat.st_gid == access.gid
        && bits & 0o070 == 0o070
        && bits.trailing_zeros() >= 3;
    compliant
        .then(|| VerifiedLogin {
            path: root.join(name.as_str()),
        })
        .ok_or(LoginRefused)
}

fn scan_names(root: &Path) -> Option<Vec<LoginName>> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut names: Vec<LoginName> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|n| LoginName::new(n).ok())
        })
        .collect();
    names.sort();
    Some(names)
}

fn login_names(root: &Path) -> Vec<LoginName> {
    let mut names = scan_names(root).unwrap_or_default();
    names.truncate(MAX_SWEEP_ENTRIES);
    names
}

pub(crate) fn directory_names(root: &Path) -> Vec<String> {
    login_names(root)
        .iter()
        .map(|name| name.as_str().to_owned())
        .collect()
}

/// The names to send in a `SyncLogins`: every login directory under `root`, or `None` when the
/// root cannot be read or holds more than [`MAX_LOGIN_SYNC_NAMES`] of them, so a failed or cut
/// listing never removes a login.
fn sync_names(root: &Path) -> Option<Vec<LoginName>> {
    scan_names(root).filter(|names| names.len() <= MAX_LOGIN_SYNC_NAMES)
}

/// Why a reporter could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReporterError {
    /// The server URL is not a valid endpoint.
    InvalidUrl,
    /// The logins root is not an absolute path.
    RelativeRoot,
}

impl fmt::Display for ReporterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidUrl => "FLEET_SERVER_URL is not a valid URL",
            Self::RelativeRoot => "the logins root must be an absolute path",
        })
    }
}

impl std::error::Error for ReporterError {}

/// The logins a Job is running on, shared by the runner and the reporter.
///
/// The runner holds a [`BusyGuard`] for the life of a Login Job. The sweep tests a login just
/// before it verifies and checks it, and drops the result when a guard appeared during the check,
/// so a Job that starts mid-sweep is not checked or reported.
#[derive(Debug, Clone, Default)]
pub struct BusyLogins(Arc<Mutex<BTreeMap<LoginName, usize>>>);

impl BusyLogins {
    /// Marks `name` busy until the guard drops. Guards for one name count.
    #[must_use]
    pub fn hold(&self, name: LoginName) -> BusyGuard {
        *self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(name.clone())
            .or_insert(0) += 1;
        BusyGuard {
            logins: self.clone(),
            name,
        }
    }

    /// Whether a Job holds `name` now.
    #[must_use]
    pub fn is_busy(&self, name: &LoginName) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(name)
    }
}

/// Keeps a login busy. Dropping it releases one hold.
#[derive(Debug)]
pub struct BusyGuard {
    logins: BusyLogins,
    name: LoginName,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        let mut held = self.logins.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = held.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.name);
            }
        }
    }
}

/// Tracks which logins the fast watch still has to check.
#[derive(Debug)]
struct Watch {
    window: Duration,
    seen: BTreeMap<LoginName, (Instant, bool)>,
}

impl Watch {
    fn new(window: Duration) -> Self {
        Self {
            window,
            seen: BTreeMap::new(),
        }
    }

    fn pending(&mut self, names: &[LoginName], now: Instant) -> Vec<LoginName> {
        self.seen.retain(|name, _| names.contains(name));
        let window = self.window;
        names
            .iter()
            .filter(|name| {
                let (first, ready) = self.seen.entry((*name).clone()).or_insert((now, false));
                !*ready && now.saturating_duration_since(*first) < window
            })
            .cloned()
            .collect()
    }

    fn settle(&mut self, name: &LoginName, ready: bool) {
        if let Some(entry) = self.seen.get_mut(name) {
            entry.1 = ready;
        }
    }
}

/// The full and the fast sweep timers. The full one ticks at once; the fast one first ticks after
/// `watch_period`, so startup runs one sweep and not two.
fn intervals(period: Duration, watch_period: Duration) -> (Interval, Interval) {
    let mut full = tokio::time::interval(period);
    full.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut fast =
        tokio::time::interval_at(tokio::time::Instant::now() + watch_period, watch_period);
    fast.set_missed_tick_behavior(MissedTickBehavior::Delay);
    (full, fast)
}

/// Sweeps the logins root and reports each login to the server.
pub struct LoginReporter {
    channel: Channel,
    token: Token,
    runner: StatusRunner,
    job_runner: Option<StatusRunner>,
    root: PathBuf,
    access: Option<LoginAccess>,
    period: Duration,
    watch_period: Duration,
    watch_window: Duration,
    busy: BusyLogins,
}

impl fmt::Debug for LoginReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginReporter").finish_non_exhaustive()
    }
}

impl LoginReporter {
    /// Builds a reporter for `url` that sends `token` and scans `root`. Call it inside a tokio
    /// runtime.
    ///
    /// # Errors
    ///
    /// Fails when the URL is not an endpoint or `root` is not absolute.
    pub fn new(
        url: &str,
        token: &Token,
        claude_bin: PathBuf,
        root: PathBuf,
    ) -> Result<Self, ReporterError> {
        if !root.is_absolute() {
            return Err(ReporterError::RelativeRoot);
        }
        let endpoint = endpoint(url, None).map_err(|_| ReporterError::InvalidUrl)?;
        Ok(Self {
            channel: endpoint.connect_lazy(),
            token: token.clone(),
            runner: StatusRunner::Local { claude_bin },
            job_runner: None,
            root,
            access: None,
            period: LOGIN_REPORT_PERIOD,
            watch_period: LOGIN_WATCH_PERIOD,
            watch_window: LOGIN_WATCH_WINDOW,
            busy: BusyLogins::default(),
        })
    }

    /// Sets the owner and group a login directory must carry. With `None` the sweep checks no
    /// login, because no directory can pass [`verify`].
    #[must_use]
    pub const fn with_access(mut self, access: Option<LoginAccess>) -> Self {
        self.access = access;
        self
    }

    #[must_use]
    pub(crate) fn with_runner(mut self, runner: StatusRunner) -> Self {
        self.runner = runner;
        self
    }

    /// Adds the probe as the job account that a login must pass after the status check.
    #[must_use]
    pub(crate) fn with_job_runner(mut self, runner: StatusRunner) -> Self {
        self.job_runner = Some(runner);
        self
    }

    /// Skips every login a Job holds in `busy`, so only idle logins are checked.
    #[must_use]
    pub fn with_busy(mut self, busy: BusyLogins) -> Self {
        self.busy = busy;
        self
    }

    /// Replaces the time between sweeps, [`LOGIN_REPORT_PERIOD`] by default.
    #[must_use]
    pub const fn with_period(mut self, period: Duration) -> Self {
        self.period = period;
        self
    }

    /// Replaces the time between fast checks of a login that is not ready,
    /// [`LOGIN_WATCH_PERIOD`] by default, and how long a login stays on that watch,
    /// [`LOGIN_WATCH_WINDOW`] by default.
    #[must_use]
    pub const fn with_watch(mut self, period: Duration, window: Duration) -> Self {
        self.watch_period = period;
        self.watch_window = window;
        self
    }

    /// Sweeps once now and then once per period until `shutdown` resolves. Between full
    /// sweeps, a login that is not yet ready is checked every watch period for the watch
    /// window after it first appears, so a sign-in just finished is reported in seconds.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let (mut full, mut fast) = intervals(self.period, self.watch_period);
        let mut watch = Watch::new(self.watch_window);
        tokio::pin!(shutdown);
        loop {
            let step = async {
                tokio::select! {
                    _ = full.tick() => self.sweep_watched(&mut watch, true).await,
                    _ = fast.tick() => self.sweep_watched(&mut watch, false).await,
                }
            };
            tokio::select! {
                () = &mut shutdown => return,
                () = step => {}
            }
        }
    }

    /// Checks and reports every login directory once.
    pub async fn sweep(&self) {
        self.sweep_watched(&mut Watch::new(self.watch_window), true)
            .await;
    }

    async fn sweep_watched(&self, watch: &mut Watch, everything: bool) {
        let mut client = FleetLoginsClient::new(self.channel.clone());
        let all = login_names(&self.root);
        if everything {
            self.sync(&mut client).await;
        }
        let pending = watch.pending(&all, Instant::now());
        let names = if everything { all } else { pending };
        if names.is_empty() {
            return;
        }
        tracing::info!(
            full = everything,
            logins = names.len(),
            period_s = self.period.as_secs(),
            watch_period_s = self.watch_period.as_secs(),
            "login sweep started"
        );
        for name in names {
            if self.busy.is_busy(&name) {
                continue;
            }
            let verified = self
                .access
                .ok_or(LoginRefused)
                .and_then(|access| verify(&self.root, &name, access));
            let Ok(dir) = verified else {
                tracing::warn!("login directory skipped: it is not available");
                continue;
            };
            tracing::info!(login = name.as_str(), "login status check started");
            let check_started = Instant::now();
            let owner = check(&self.runner, &name, &dir.path).await;
            let probed = match (&self.job_runner, owner) {
                (Some(runner), Check::Ready { .. }) => {
                    combine(owner, check(runner, &name, &dir.path).await)
                }
                _ => owner,
            };
            let checked = with_fanout_expiry(probed, fanout_expiry(&dir.path), now_ms());
            tracing::info!(
                login = name.as_str(),
                result = match checked {
                    Check::Ready { .. } => "ready",
                    Check::AuthFailed => "auth_failed",
                    Check::Unreadable => "unreadable",
                    Check::Unknown => "unknown",
                },
                duration_ms =
                    u64::try_from(check_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "login status check finished"
            );
            if self.busy.is_busy(&name) {
                continue;
            }
            let (state, expires_at_ms) = match checked {
                Check::Ready { expires_at_ms } => (LoginState::Ready, expires_at_ms),
                Check::AuthFailed => (LoginState::AuthFailed, None),
                Check::Unreadable => (LoginState::Unreadable, None),
                Check::Unknown => continue,
            };
            watch.settle(&name, state == LoginState::Ready);
            self.send(&mut client, &name, state, expires_at_ms).await;
        }
    }

    async fn sync(&self, client: &mut FleetLoginsClient<Channel>) {
        let Some(names) = sync_names(&self.root) else {
            tracing::warn!("login sync skipped: the logins root is not listable or too large");
            return;
        };
        let Ok(authorization) = self.token.header() else {
            tracing::warn!("login sync failed: token is not usable");
            return;
        };
        let mut request = Request::new(SyncLoginsRequest {
            names: names.iter().map(|name| name.as_str().to_owned()).collect(),
        });
        request
            .metadata_mut()
            .insert("authorization", authorization);
        match tokio::time::timeout(REQUEST_TIMEOUT, client.sync_logins(request)).await {
            Ok(Ok(_)) => {}
            Ok(Err(status)) => tracing::warn!(code = ?status.code(), "login sync failed"),
            Err(_) => tracing::warn!("login sync failed: timed out"),
        }
    }

    async fn send(
        &self,
        client: &mut FleetLoginsClient<Channel>,
        name: &LoginName,
        state: LoginState,
        expires_at_ms: Option<u64>,
    ) {
        let Ok(authorization) = self.token.header() else {
            tracing::warn!("login report failed: token is not usable");
            return;
        };
        let mut request = Request::new(ReportLoginRequest {
            name: name.as_str().to_owned(),
            state: state.into(),
            expires_at_ms,
            login_auth: fleet_proto::v1::LoginAuth::Unspecified.into(),
            fanout_mode: fleet_proto::v1::FanoutMode::Unspecified.into(),
        });
        request
            .metadata_mut()
            .insert("authorization", authorization);
        match tokio::time::timeout(REQUEST_TIMEOUT, client.report_login(request)).await {
            Ok(Ok(_)) => tracing::info!(login = name.as_str(), "login report sent"),
            Ok(Err(status)) => tracing::warn!(code = ?status.code(), "login report failed"),
            Err(_) => tracing::warn!("login report failed: timed out"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(raw: &str) -> LoginName {
        LoginName::new(raw).expect("valid login name")
    }

    #[test]
    fn the_sidecar_expiry_replaces_the_status_expiry_and_an_expired_one_fails_the_login() {
        let ready = Check::Ready {
            expires_at_ms: Some(5),
        };
        assert_eq!(
            with_fanout_expiry(ready, Some(2_000), 1_000),
            Check::Ready {
                expires_at_ms: Some(2_000)
            }
        );
        assert_eq!(
            with_fanout_expiry(ready, Some(1_000), 1_000),
            Check::AuthFailed
        );
        assert_eq!(with_fanout_expiry(ready, None, 1_000), ready);
        assert_eq!(
            with_fanout_expiry(Check::Unknown, Some(2_000), 1_000),
            Check::Unknown
        );
    }

    #[test]
    fn the_sidecar_is_read_bounded_and_never_through_a_symlink() -> Result<(), std::io::Error> {
        let dir = tempfile::tempdir()?;
        let side = dir.path().join(crate::shell::FANOUT_EXPIRES_FILE);
        assert_eq!(fanout_expiry(dir.path()), None);
        std::fs::write(&side, "1700000000000\n")?;
        assert_eq!(fanout_expiry(dir.path()), Some(1_700_000_000_000));
        std::fs::write(&side, "9".repeat(64))?;
        assert_eq!(fanout_expiry(dir.path()), None);
        std::fs::remove_file(&side)?;
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "1700000000000\n")?;
        std::os::unix::fs::symlink(&target, &side)?;
        assert_eq!(fanout_expiry(dir.path()), None);
        Ok(())
    }

    #[test]
    fn a_new_login_is_watched_until_ready_or_the_window_ends() {
        let mut watch = Watch::new(Duration::from_secs(100));
        let start = Instant::now();
        let names = [name("personal"), name("work")];
        assert_eq!(watch.pending(&names, start), names.to_vec());

        watch.settle(&name("personal"), true);
        watch.settle(&name("work"), false);
        let soon = start + Duration::from_secs(50);
        assert_eq!(watch.pending(&names, soon), vec![name("work")]);

        let late = start + Duration::from_secs(101);
        assert_eq!(watch.pending(&names, late), Vec::<LoginName>::new());

        let fresh = [name("later")];
        assert_eq!(watch.pending(&fresh, late), fresh.to_vec());
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_login_with_a_running_job_is_left_out_of_the_sweep() {
        let busy = BusyLogins::default();
        let first = busy.hold(name("work"));
        let second = busy.hold(name("work"));
        assert!(busy.is_busy(&name("work")));
        assert!(!busy.is_busy(&name("home")));
        drop(first);
        assert!(busy.is_busy(&name("work")));
        drop(second);
        assert!(!busy.is_busy(&name("work")));
    }

    fn fake_claude() -> &'static Path {
        use std::os::unix::fs::PermissionsExt;
        static DIR: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
        let (_, path) = DIR.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap_or_else(|_| std::process::abort());
            let path = dir.path().join("claude");
            let body = "#!/bin/sh\nmode=$(cat \"$CLAUDE_CONFIG_DIR/mode\")\ncase \"$mode\" in\nflood) head -c 1048576 /dev/zero; exit 0;;\norphan) sleep 300 >/dev/null 2>&1 &\necho $! > \"$CLAUDE_CONFIG_DIR/pid\"; sleep 300;;\nesac\n";
            std::fs::write(&path, body).unwrap_or_else(|_| std::process::abort());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .unwrap_or_else(|_| std::process::abort());
            (dir, path)
        });
        path
    }

    fn alive(pid: u32) -> bool {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok();
        stat.map_or_else(
            || {
                i32::try_from(pid)
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)
                    .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
            },
            |stat| {
                stat.rsplit(')')
                    .next()
                    .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
            },
        )
    }

    #[test]
    fn the_sweep_cap_counts_login_directories_only() -> TestResult {
        let root = tempfile::tempdir()?;
        for n in 0..2000 {
            std::fs::write(root.path().join(format!("file{n}")), b"")?;
        }
        std::fs::create_dir(root.path().join("work"))?;
        assert_eq!(login_names(root.path()), vec![name("work")]);
        let many = tempfile::tempdir()?;
        for n in 0..(MAX_SWEEP_ENTRIES + 10) {
            std::fs::create_dir(many.path().join(format!("login{n}")))?;
        }
        assert_eq!(login_names(many.path()).len(), MAX_SWEEP_ENTRIES);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn startup_runs_one_sweep_not_two() {
        let (mut full, mut fast) = intervals(Duration::from_mins(30), Duration::from_secs(10));
        full.tick().await;
        let early = tokio::time::timeout(Duration::from_secs(1), fast.tick()).await;
        assert!(early.is_err());
        fast.tick().await;
    }

    #[test]
    fn the_expiry_is_read_as_milliseconds_unchanged() {
        let ms = 1_900_000_000_000_u64;
        let out = format!("{{\"loginExpiresAt\": {ms}}}");
        assert_eq!(parse_expiry(out.as_bytes()), Some(ms));
        assert_eq!(
            classify(Some(0), out.as_bytes(), ms - 1),
            Check::Ready {
                expires_at_ms: Some(ms)
            }
        );
        assert_eq!(classify(Some(0), out.as_bytes(), ms), Check::AuthFailed);
        assert_eq!(parse_expiry(b"{\"loginExpiresAt\": \"soon\"}"), None);
    }

    #[test]
    fn the_unreadable_exit_is_its_own_check_and_a_foreign_exit_is_unknown() {
        assert_eq!(classify(Some(78), b"", 0), Check::Unreadable);
        assert_eq!(classify(Some(77), b"", 0), Check::Unknown);
        assert_eq!(classify(Some(79), b"", 0), Check::Unreadable);
    }

    #[test]
    fn the_job_probe_only_narrows_a_ready_login() {
        let ready = Check::Ready {
            expires_at_ms: Some(5),
        };
        let probed = Check::Ready {
            expires_at_ms: None,
        };
        let all = [ready, Check::AuthFailed, Check::Unreadable, Check::Unknown];
        for owner in all {
            for job in all {
                let want = match (owner, job) {
                    (Check::Ready { .. }, Check::Ready { .. }) => ready,
                    (Check::Ready { .. }, Check::Unreadable) => Check::Unreadable,
                    (Check::Ready { .. }, _) => Check::Unknown,
                    (other, _) => other,
                };
                assert_eq!(combine(owner, job), want, "{owner:?} {job:?}");
            }
        }
        assert_eq!(combine(ready, probed), ready);
    }

    #[tokio::test]
    async fn a_status_run_that_floods_stdout_ends_without_waiting_for_the_timeout() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("mode"), "flood")?;
        let outcome = run_status(fake_claude(), dir.path(), Duration::from_secs(8)).await;
        assert!(outcome.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_timed_out_status_run_kills_its_whole_process_group() -> TestResult {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("mode"), "orphan")?;
        let outcome = run_status(fake_claude(), dir.path(), Duration::from_secs(3)).await;
        assert!(outcome.is_none());
        let pid: u32 = std::fs::read_to_string(dir.path().join("pid"))?
            .trim()
            .parse()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while alive(pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let still = alive(pid);
        if still
            && let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
        assert!(!still);
        Ok(())
    }

    const GROUPS: &str = "root:x:0:\nfleet-login:x:995:fleetd\n";
    const PASSWD: &[u8] = b"root:x:0:0:root:/root:/bin/sh\nuser:x:1000:1000:g:/home/user:/bin/sh\nfleetd:x:986:986::/var/lib/fleetd:/bin/false\n";

    #[test]
    fn access_resolves_the_group_and_user_ids() {
        let access = LoginAccess::resolve("fleet-login", "user", GROUPS, PASSWD, 986);
        assert_eq!(
            access,
            Ok(LoginAccess {
                uid: 1000,
                gid: 995
            })
        );
    }

    #[test]
    fn access_refuses_an_unknown_name_and_a_user_that_is_root_or_fleetd() {
        assert_eq!(
            LoginAccess::resolve("absent", "user", GROUPS, PASSWD, 986),
            Err(AccessError::Group)
        );
        for user in ["absent", "root", "fleetd"] {
            assert_eq!(
                LoginAccess::resolve("fleet-login", user, GROUPS, PASSWD, 986),
                Err(AccessError::User),
                "{user}"
            );
        }
    }

    fn login_dir(root: &Path, name: &str, mode: u32) -> std::io::Result<LoginAccess> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = root.join(name);
        std::fs::create_dir(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode))?;
        let meta = std::fs::metadata(&dir)?;
        Ok(LoginAccess {
            uid: meta.uid(),
            gid: meta.gid(),
        })
    }

    fn pickup_output(config_dir: &Path) -> std::io::Result<String> {
        let [shell, flag, script, name] = PICKUP;
        let out = std::process::Command::new(shell)
            .args([flag, script, name, "/bin/sh", "-c"])
            .arg("printf %s \"${CLAUDE_CODE_OAUTH_TOKEN-unset}\"")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDE_CONFIG_DIR", config_dir)
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[test]
    fn the_pickup_exports_the_token_only_when_the_file_exists() -> TestResult {
        let dir = tempfile::tempdir()?;
        assert_eq!(pickup_output(dir.path())?, "unset");
        std::fs::write(dir.path().join("oauth-token"), "canary_pickup-0123")?;
        assert_eq!(pickup_output(dir.path())?, "canary_pickup-0123");
        Ok(())
    }

    #[test]
    fn a_compliant_login_directory_verifies() -> TestResult {
        let root = tempfile::tempdir()?;
        let access = login_dir(root.path(), "work", 0o2770)?;
        let verified = verify(root.path(), &name("work"), access);
        assert_eq!(verified.map(|v| v.path), Ok(root.path().join("work")));
        Ok(())
    }

    #[test]
    fn a_symlink_a_missing_name_and_a_file_are_refused() -> TestResult {
        let root = tempfile::tempdir()?;
        let target = tempfile::tempdir()?;
        let access = login_dir(root.path(), "real", 0o2770)?;
        std::os::unix::fs::symlink(root.path().join("real"), root.path().join("link"))?;
        std::os::unix::fs::symlink(target.path(), root.path().join("far"))?;
        std::fs::write(root.path().join("file"), b"")?;
        for refused in ["link", "far", "absent", "file"] {
            assert_eq!(
                verify(root.path(), &name(refused), access).map(|v| v.path),
                Err(LoginRefused),
                "{refused}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_wrong_owner_or_group_is_refused() -> TestResult {
        let root = tempfile::tempdir()?;
        let access = login_dir(root.path(), "work", 0o2770)?;
        let other_owner = LoginAccess {
            uid: access.uid.wrapping_add(1),
            ..access
        };
        let other_group = LoginAccess {
            gid: access.gid.wrapping_add(1),
            ..access
        };
        assert_eq!(
            verify(root.path(), &name("work"), other_owner).map(|v| v.path),
            Err(LoginRefused)
        );
        assert_eq!(
            verify(root.path(), &name("work"), other_group).map(|v| v.path),
            Err(LoginRefused)
        );
        Ok(())
    }

    #[test]
    fn any_other_bit_or_a_missing_group_bit_is_refused() -> TestResult {
        let root = tempfile::tempdir()?;
        for (label, mode) in [
            ("o1", 0o2771),
            ("o2", 0o2772),
            ("o4", 0o2774),
            ("nog", 0o2700),
            ("gr", 0o2750),
            ("gw", 0o2720),
        ] {
            let access = login_dir(root.path(), label, mode)?;
            assert_eq!(
                verify(root.path(), &name(label), access).map(|v| v.path),
                Err(LoginRefused),
                "{label}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_login_taken_by_a_job_mid_sweep_is_not_checked() -> TestResult {
        let root = tempfile::tempdir()?;
        let access = login_dir(root.path(), "a", 0o2770)?;
        login_dir(root.path(), "b", 0o2770)?;
        let probe = Arc::new(crate::login_status::Probe {
            ran: Mutex::new(Vec::new()),
            block: name("a"),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let busy = BusyLogins::default();
        let reporter = LoginReporter::new(
            "http://127.0.0.1:1",
            &Token::new("t"),
            PathBuf::from("claude"),
            root.path().to_path_buf(),
        )?
        .with_access(Some(access))
        .with_runner(StatusRunner::Probe(Arc::clone(&probe)))
        .with_busy(busy.clone());
        let sweep = tokio::spawn(async move { reporter.sweep().await });
        probe.entered.notified().await;
        let guard = busy.hold(name("b"));
        probe.release.notify_one();
        sweep.await?;
        drop(guard);
        let ran = probe.ran.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(*ran, vec![name("a")]);
        Ok(())
    }

    #[test]
    fn the_sync_lists_every_login_directory_and_never_a_cut_or_failed_listing() -> TestResult {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("file"), b"")?;
        std::fs::create_dir(root.path().join("work"))?;
        std::fs::create_dir(root.path().join("Bad Name"))?;
        assert_eq!(sync_names(root.path()), Some(vec![name("work")]));
        assert_eq!(sync_names(&root.path().join("missing")), None);
        for n in 0..=MAX_LOGIN_SYNC_NAMES {
            std::fs::create_dir(root.path().join(format!("login{n}")))?;
        }
        assert_eq!(sync_names(root.path()), None);
        Ok(())
    }

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<Vec<String>>>>);

    #[tonic::async_trait]
    impl fleet_proto::v1::fleet_logins_server::FleetLogins for Recorder {
        async fn report_login(
            &self,
            _: Request<ReportLoginRequest>,
        ) -> Result<tonic::Response<fleet_proto::v1::ClaudeLoginInfo>, tonic::Status> {
            Err(tonic::Status::unimplemented("test"))
        }
        async fn list_logins(
            &self,
            _: Request<fleet_proto::v1::ListLoginsRequest>,
        ) -> Result<tonic::Response<fleet_proto::v1::ListLoginsReply>, tonic::Status> {
            Err(tonic::Status::unimplemented("test"))
        }
        async fn sync_logins(
            &self,
            request: Request<SyncLoginsRequest>,
        ) -> Result<tonic::Response<fleet_proto::v1::SyncLoginsReply>, tonic::Status> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request.into_inner().names);
            Ok(tonic::Response::new(
                fleet_proto::v1::SyncLoginsReply::default(),
            ))
        }
        async fn remove_login(
            &self,
            _: Request<fleet_proto::v1::RemoveLoginRequest>,
        ) -> Result<tonic::Response<fleet_proto::v1::RemoveLoginReply>, tonic::Status> {
            Err(tonic::Status::unimplemented("test"))
        }
        async fn plan_login_removal(
            &self,
            _: Request<fleet_proto::v1::PlanLoginRemovalRequest>,
        ) -> Result<tonic::Response<fleet_proto::v1::PlanLoginRemovalReply>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("test"))
        }
        async fn set_login_cap(
            &self,
            _: Request<fleet_proto::v1::SetLoginCapRequest>,
        ) -> Result<tonic::Response<fleet_proto::v1::ClaudeLoginInfo>, tonic::Status> {
            Err(tonic::Status::unimplemented("test"))
        }
        async fn set_login_mode(
            &self,
            _: Request<fleet_proto::v1::SetLoginModeRequest>,
        ) -> Result<tonic::Response<fleet_proto::v1::ClaudeLoginInfo>, tonic::Status> {
            Err(tonic::Status::unimplemented("test"))
        }
        async fn list_login_fanout(
            &self,
            _: Request<fleet_proto::v1::ListLoginFanoutRequest>,
        ) -> Result<tonic::Response<fleet_proto::v1::ListLoginFanoutReply>, tonic::Status> {
            Err(tonic::Status::unimplemented("test"))
        }
    }

    #[tokio::test]
    async fn a_full_sweep_sends_the_login_names_found_on_disk_and_a_fast_one_does_not() -> TestResult
    {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("work"))?;
        std::fs::create_dir(root.path().join("home"))?;
        let recorder = Recorder::default();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(
                    fleet_proto::v1::fleet_logins_server::FleetLoginsServer::new(recorder.clone()),
                )
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let reporter = LoginReporter::new(
            &url,
            &Token::new("t"),
            PathBuf::from("claude"),
            root.path().to_path_buf(),
        )?;
        reporter
            .sweep_watched(&mut Watch::new(Duration::from_mins(30)), false)
            .await;
        assert_eq!(
            recorder
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            0
        );
        reporter.sweep().await;
        let sent = recorder
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(sent, vec![vec!["home".to_owned(), "work".to_owned()]]);
        Ok(())
    }
}
