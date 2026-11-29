//! The parent side of the login refresh (ADR-0133).
//!
//! One [`Slot`] per login holds the refresh in flight, the last result and the forced refreshes
//! of the recent past. A refresh runs as a spawned task that the slot owns: a caller that is
//! cancelled drops its own receiver and never the refresh, so a new caller joins the run that is
//! still going and never starts a second one. The task starts `fleetd login-refresh` as the box
//! user, in a hardened transient unit under systemd, and reads one word from it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fleet_core::LoginName;
use tokio::process::Command;
use tokio::sync::watch;

use crate::auth_signal::{LoginRefresh, Refresh, RefreshFuture};
use crate::login::{LoginAccess, collect};
use crate::login_refresh::{CREDENTIALS, Report, STALE_MARGIN, Verdict};
use crate::login_status::StatusAccount;
use crate::systemd::Ctl;

/// Absolute path of the `fleetd` binary the refresh unit runs.
pub const FLEETD_BIN: &str = "/usr/local/bin/fleetd";

/// Prefix of the transient unit name, followed by the login name.
pub const REFRESH_UNIT_PREFIX: &str = "fleet-login-refresh@";

/// Longest a refresh unit may live, the backstop behind the client-side timeout.
pub const REFRESH_UNIT_MAX: Duration = Duration::from_secs(90);

/// Longest the parent waits for one refresh.
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(80);

/// The scratch root of the refresh unit: the unit's own `StateDirectory`, private to the box
/// user and kept across runs.
pub const UNIT_SCRATCH_ROOT: &str = "/var/lib/fleet-login-refresh";

const UNIT_STATE_DIRECTORY: &str = "fleet-login-refresh";

const STOP_TIMEOUT: Duration = Duration::from_secs(10);

const WAIT_GRACE: Duration = Duration::from_secs(5);

const MEMORY_MAX: &str = "512M";

const TASKS_MAX: u32 = 64;

/// The windows of the per-login slot.
#[derive(Debug, Clone, Copy)]
pub struct Windows {
    /// A good result answers a pre-start call for this long, and never past the point where the
    /// access token it reported is within [`STALE_MARGIN`] of its expiry.
    pub(crate) memo: Duration,
    /// A failed result answers any call for this long while the credentials file is unchanged, and
    /// so does a good result whose token is within [`STALE_MARGIN`] of its expiry.
    pub(crate) negative: Duration,
    /// A forced refresh that finished this recently answers a forced call.
    pub(crate) coalesce: Duration,
    /// The period over which successful forced refreshes are counted.
    pub(crate) forced_window: Duration,
    /// Most forced refreshes of one login that ended [`Refresh::Refreshed`] in `forced_window`.
    /// Past it a forced call answers [`Refresh::Transient`] and starts nothing.
    pub(crate) max_forced: usize,
    /// Longest one run may hold the slot before the run is dropped and answered transient.
    pub(crate) deadline: Duration,
}

impl Default for Windows {
    fn default() -> Self {
        Self {
            memo: Duration::from_mins(5),
            negative: Duration::from_mins(1),
            coalesce: Duration::from_secs(30),
            forced_window: Duration::from_mins(10),
            max_forced: 3,
            deadline: REFRESH_TIMEOUT + Duration::from_secs(40),
        }
    }
}

/// How the child runs.
#[derive(Debug, Clone)]
pub enum ChildRunner {
    /// A child of fleetd, for a host without systemd and for tests.
    Local {
        /// The binary that takes `login-refresh`.
        exe: PathBuf,
        /// The `claude` binary.
        claude_bin: PathBuf,
        /// The box-private directory for scratch config directories.
        scratch_root: PathBuf,
    },
    /// A hardened transient systemd unit.
    Systemd(SystemdRefresh),
}

/// The settings of the transient refresh unit.
#[derive(Debug, Clone)]
pub struct SystemdRefresh {
    pub(crate) systemd_run: PathBuf,
    pub(crate) systemctl: PathBuf,
    pub(crate) exe: PathBuf,
    pub(crate) claude_bin: PathBuf,
    pub(crate) account: StatusAccount,
    pub(crate) access: LoginAccess,
}

fn child_args(dir: &Path, claude_bin: &Path, scratch_root: &Path, if_stale: bool) -> Vec<String> {
    let mut args = vec![
        "login-refresh".to_owned(),
        "--dir".to_owned(),
        dir.display().to_string(),
        "--claude-bin".to_owned(),
        claude_bin.display().to_string(),
        "--scratch-root".to_owned(),
        scratch_root.display().to_string(),
    ];
    if if_stale {
        args.push("--if-stale".to_owned());
    }
    args
}

struct UnitGuard {
    ctl: Ctl,
    unit: String,
    armed: bool,
}

static PENDING_STOPS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn pending_stops() -> MutexGuard<'static, BTreeSet<String>> {
    PENDING_STOPS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn stop_unit(ctl: &Ctl, unit: &str) {
    run_bounded(ctl, &["kill", "--kill-whom=all", "--signal=SIGKILL", unit]);
    run_bounded(ctl, &["stop", unit]);
}

impl UnitGuard {
    async fn stop(&mut self) {
        let (ctl, unit) = (self.ctl.clone(), self.unit.clone());
        let work = tokio::task::spawn_blocking(move || stop_unit(&ctl, &unit));
        let _ = tokio::time::timeout(STOP_TIMEOUT * 3, work).await;
        self.armed = false;
    }
}

impl Drop for UnitGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (ctl, unit) = (self.ctl.clone(), self.unit.clone());
        pending_stops().insert(unit.clone());
        let started = std::thread::Builder::new()
            .name("login-refresh-stop".to_owned())
            .spawn(move || {
                stop_unit(&ctl, &unit);
                pending_stops().remove(&unit);
            });
        if started.is_err() {
            pending_stops().remove(&self.unit);
        }
    }
}

fn run_bounded(ctl: &Ctl, args: &[&str]) {
    let Ok(mut child) = ctl.command(args).spawn() else {
        return;
    };
    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl SystemdRefresh {
    fn unit(name: &LoginName) -> String {
        format!("{REFRESH_UNIT_PREFIX}{}.service", name.as_str())
    }

    /// The `systemd-run` argument list for the login `name` whose directory is `dir`.
    ///
    /// Only that one directory is bound, never the logins root.
    pub fn argv(&self, name: &LoginName, dir: &Path, if_stale: bool) -> Vec<String> {
        let bind = dir.display();
        [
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
            format!("--property=BindPaths=-{bind}"),
            format!("--property=ReadWritePaths=-{bind}"),
            "--property=PrivateTmp=yes".to_owned(),
            "--property=RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX".to_owned(),
            "--property=ProtectKernelTunables=yes".to_owned(),
            "--property=ProtectKernelModules=yes".to_owned(),
            "--property=LockPersonality=yes".to_owned(),
            format!("--property=MemoryMax={MEMORY_MAX}"),
            format!("--property=TasksMax={TASKS_MAX}"),
            "--property=NoNewPrivileges=yes".to_owned(),
            "--property=ProtectProc=invisible".to_owned(),
            "--property=PrivateDevices=yes".to_owned(),
            "--property=RestrictNamespaces=yes".to_owned(),
            "--property=UMask=0077".to_owned(),
            format!("--property=StateDirectory={UNIT_STATE_DIRECTORY}"),
            "--property=StateDirectoryMode=0700".to_owned(),
            "--property=CapabilityBoundingSet=".to_owned(),
            "--property=KillMode=control-group".to_owned(),
            format!("--property=RuntimeMaxSec={}", REFRESH_UNIT_MAX.as_secs()),
            "--".to_owned(),
            self.exe.display().to_string(),
        ]
        .into_iter()
        .chain(child_args(
            dir,
            &self.claude_bin,
            Path::new(UNIT_SCRATCH_ROOT),
            if_stale,
        ))
        .collect()
    }

    async fn run(
        &self,
        name: &LoginName,
        dir: &Path,
        if_stale: bool,
    ) -> Option<(Option<i32>, Vec<u8>)> {
        let ctl = Ctl::new(&self.systemctl);
        if !ctl.is_absolute() || !self.systemd_run.is_absolute() || !self.exe.is_absolute() {
            return None;
        }
        if pending_stops().contains(&Self::unit(name)) {
            return None;
        }
        let mut command = Command::new(&self.systemd_run);
        command.args(self.argv(name, dir, if_stale)).env_clear();
        let mut guard = UnitGuard {
            ctl,
            unit: Self::unit(name),
            armed: true,
        };
        let outcome = collect(command, REFRESH_TIMEOUT).await;
        if outcome.is_some() {
            guard.armed = false;
        } else {
            guard.stop().await;
        }
        outcome
    }
}

impl ChildRunner {
    async fn run(&self, name: &LoginName, dir: &Path, if_stale: bool) -> Reported {
        let outcome = match self {
            Self::Local {
                exe,
                claude_bin,
                scratch_root,
            } => {
                let mut command = Command::new(exe);
                command
                    .args(child_args(dir, claude_bin, scratch_root, if_stale))
                    .env_clear();
                collect(command, REFRESH_TIMEOUT).await
            }
            Self::Systemd(unit) => unit.run(name, dir, if_stale).await,
        };
        interpret(outcome.as_ref())
    }
}

type Reported = (Refresh, Option<u64>);

fn interpret(outcome: Option<&(Option<i32>, Vec<u8>)>) -> Reported {
    let Some((Some(0), stdout)) = outcome else {
        return (Refresh::Transient, None);
    };
    let report = std::str::from_utf8(stdout)
        .ok()
        .map(str::trim)
        .and_then(Report::parse);
    match report {
        Some(Report {
            verdict: Verdict::Refreshed,
            expires_at,
        }) => (Refresh::Refreshed, expires_at),
        Some(Report {
            verdict: Verdict::Dead,
            ..
        }) => (Refresh::Dead, None),
        _ => (Refresh::Transient, None),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(0))
}

#[derive(Debug, Clone)]
struct Done {
    at: Instant,
    result: Refresh,
    forced: bool,
    mtime: Option<SystemTime>,
    expires_at: Option<u64>,
}

impl Done {
    fn token_has_time(&self) -> bool {
        let margin = u64::try_from(STALE_MARGIN.as_millis()).unwrap_or(u64::MAX);
        self.expires_at
            .is_none_or(|expires| expires > now_ms().saturating_add(margin))
    }
}

#[derive(Debug, Clone)]
struct Inflight {
    rx: watch::Receiver<Option<Refresh>>,
    forced: bool,
}

#[derive(Debug, Default)]
struct State {
    inflight: Option<Inflight>,
    done: Option<Done>,
    forced: Vec<Instant>,
}

type Slot = Arc<Mutex<State>>;

fn locked(slot: &Slot) -> MutexGuard<'_, State> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

fn mtime_of(dir: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(dir.join(CREDENTIALS))
        .and_then(|meta| meta.modified())
        .ok()
}

struct Finish {
    slot: Slot,
    tx: watch::Sender<Option<Refresh>>,
    forced: bool,
    dir: PathBuf,
    result: Option<Reported>,
}

impl Drop for Finish {
    fn drop(&mut self) {
        let (result, expires_at) = self.result.unwrap_or((Refresh::Transient, None));
        {
            let mut state = locked(&self.slot);
            state.inflight = None;
            if self.forced && result == Refresh::Refreshed {
                state.forced.push(Instant::now());
            }
            state.done = Some(Done {
                at: Instant::now(),
                result,
                forced: self.forced,
                mtime: mtime_of(&self.dir),
                expires_at,
            });
        }
        let _ = self.tx.send(Some(result));
    }
}

enum Decision {
    Now(Step),
    Start(watch::Receiver<Option<Refresh>>, Finish),
}

enum Step {
    Return(Refresh),
    Wait {
        rx: watch::Receiver<Option<Refresh>>,
        join: bool,
    },
    Run(watch::Receiver<Option<Refresh>>),
}

async fn outcome_of(rx: watch::Receiver<Option<Refresh>>, limit: Duration) -> Refresh {
    tokio::time::timeout(limit, wait_for(rx))
        .await
        .unwrap_or(Refresh::Transient)
}

async fn wait_for(mut rx: watch::Receiver<Option<Refresh>>) -> Refresh {
    loop {
        let current = *rx.borrow_and_update();
        if let Some(result) = current {
            return result;
        }
        if rx.changed().await.is_err() {
            return (*rx.borrow()).unwrap_or(Refresh::Transient);
        }
    }
}

/// Refreshes logins through `fleetd login-refresh`, one run per login at a time.
#[derive(Debug)]
pub struct Refresher {
    runner: Arc<ChildRunner>,
    windows: Windows,
    slots: Mutex<BTreeMap<LoginName, Slot>>,
}

impl Refresher {
    /// A refresher with the default windows.
    pub fn new(runner: ChildRunner) -> Self {
        Self::with_windows(runner, Windows::default())
    }

    /// A refresher with the given windows.
    pub fn with_windows(runner: ChildRunner, windows: Windows) -> Self {
        Self {
            runner: Arc::new(runner),
            windows,
            slots: Mutex::new(BTreeMap::new()),
        }
    }

    fn slot(&self, name: &LoginName) -> Slot {
        Arc::clone(
            self.slots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(name.clone())
                .or_default(),
        )
    }

    fn answered_from_the_past(
        &self,
        state: &State,
        force: bool,
        asked: Instant,
        dir: &Path,
    ) -> Option<Refresh> {
        let done = state.done.as_ref()?;
        let age = done.at.elapsed();
        let same = mtime_of(dir) == done.mtime;
        if force {
            let recent = done.at >= asked || age < self.windows.coalesce;
            return match done.result {
                Refresh::Refreshed if done.forced && recent && same => Some(done.result),
                Refresh::Dead | Refresh::Transient if age < self.windows.negative && same => {
                    Some(done.result)
                }
                _ => None,
            };
        }
        let fresh = match done.result {
            Refresh::Refreshed if done.token_has_time() => age < self.windows.memo,
            Refresh::Refreshed | Refresh::Dead | Refresh::Transient => age < self.windows.negative,
        };
        ((fresh && same) || done.at >= asked).then_some(done.result)
    }

    fn decide(
        &self,
        state: &mut State,
        slot: &Slot,
        dir: &Path,
        force: bool,
        asked: Instant,
    ) -> Decision {
        if let Some(inflight) = &state.inflight {
            return Decision::Now(Step::Wait {
                rx: inflight.rx.clone(),
                join: !force || inflight.forced,
            });
        }
        if let Some(result) = self.answered_from_the_past(state, force, asked, dir) {
            return Decision::Now(Step::Return(result));
        }
        if force {
            let window = self.windows.forced_window;
            state.forced.retain(|at| at.elapsed() < window);
            if state.forced.len() >= self.windows.max_forced {
                return Decision::Now(Step::Return(Refresh::Transient));
            }
        }
        let (tx, rx) = watch::channel(None);
        state.inflight = Some(Inflight {
            rx: rx.clone(),
            forced: force,
        });
        let finish = Finish {
            slot: Arc::clone(slot),
            tx,
            forced: force,
            dir: dir.to_path_buf(),
            result: None,
        };
        Decision::Start(rx, finish)
    }

    fn step(&self, slot: &Slot, name: &LoginName, dir: &Path, force: bool, asked: Instant) -> Step {
        let decision = {
            let mut state = locked(slot);
            self.decide(&mut state, slot, dir, force, asked)
        };
        match decision {
            Decision::Now(step) => step,
            Decision::Start(rx, finish) => {
                let runner = Arc::clone(&self.runner);
                let (name, dir) = (name.clone(), dir.to_path_buf());
                let limit = self.windows.deadline;
                tokio::spawn(async move {
                    let mut finish = finish;
                    finish.result = Some(
                        tokio::time::timeout(limit, runner.run(&name, &dir, !force))
                            .await
                            .unwrap_or((Refresh::Transient, None)),
                    );
                });
                Step::Run(rx)
            }
        }
    }

    async fn call(&self, name: &LoginName, dir: &Path, force: bool) -> Refresh {
        let asked = Instant::now();
        let slot = self.slot(name);
        loop {
            match self.step(&slot, name, dir, force, asked) {
                Step::Return(result) => return result,
                Step::Run(rx) => return outcome_of(rx, self.windows.deadline + WAIT_GRACE).await,
                Step::Wait { rx, join } => {
                    let result = outcome_of(rx, self.windows.deadline + WAIT_GRACE).await;
                    if join {
                        return result;
                    }
                }
            }
        }
    }
}

impl LoginRefresh for Refresher {
    fn refresh<'a>(&'a self, name: &'a LoginName, dir: &'a Path) -> RefreshFuture<'a> {
        Box::pin(self.call(name, dir, true))
    }

    fn ensure<'a>(&'a self, name: &'a LoginName, dir: &'a Path) -> RefreshFuture<'a> {
        Box::pin(self.call(name, dir, false))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::OnceLock;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const EXE: &str = "#!/bin/sh\nPATH=/usr/bin:/bin\nd=\"$3\"\necho \"$*\" >> \"$d/runs\"\n[ -f \"$d/delay\" ] && sleep \"$(cat \"$d/delay\")\"\ncat \"$d/word\"\n";

    fn scripts() -> &'static Path {
        static DIR: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
        let (_, path) = DIR.get_or_init(|| {
            let dir = tempfile::tempdir().expect("scratch dir");
            for (file, body) in [
                ("exe", EXE),
                ("systemd-run", "#!/bin/sh\nexec sleep 30\n"),
                (
                    "systemctl",
                    "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/calls\"\n",
                ),
                ("systemctl-hang", "#!/bin/sh\nexec sleep 30\n"),
                (
                    "systemctl-slow",
                    "#!/bin/sh\nsleep 1\necho \"$@\" >> \"$(dirname \"$0\")/calls-slow\"\n",
                ),
            ] {
                let path = dir.path().join(file);
                std::fs::write(&path, body).expect("write script");
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod script");
            }
            let path = dir.path().to_path_buf();
            (dir, path)
        });
        path
    }

    fn name() -> LoginName {
        LoginName::new("work").expect("valid login name")
    }

    fn local() -> ChildRunner {
        ChildRunner::Local {
            exe: scripts().join("exe"),
            claude_bin: PathBuf::from("/x/claude"),
            scratch_root: PathBuf::from("/x/scratch"),
        }
    }

    fn login(
        word: &str,
        delay: Option<&str>,
    ) -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("word"), word)?;
        if let Some(delay) = delay {
            std::fs::write(dir.path().join("delay"), delay)?;
        }
        Ok(dir)
    }

    fn runs(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("runs")).map_or(0, |text| text.lines().count())
    }

    #[tokio::test]
    async fn concurrent_starts_share_one_child() -> TestResult {
        let dir = login("refreshed", Some("0.3"))?;
        let refresher = Refresher::new(local());
        let (name, path) = (name(), dir.path());
        let results = tokio::join!(
            refresher.ensure(&name, path),
            refresher.ensure(&name, path),
            refresher.ensure(&name, path)
        );
        assert_eq!(
            results,
            (Refresh::Refreshed, Refresh::Refreshed, Refresh::Refreshed)
        );
        assert_eq!(runs(path), 1);
        assert!(std::fs::read_to_string(path.join("runs"))?.contains("--if-stale"));
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_caller_leaves_the_run_going_for_the_next_one() -> TestResult {
        let dir = login("refreshed", Some("0.5"))?;
        let refresher = Refresher::new(local());
        let (name, path) = (name(), dir.path());
        let cancelled =
            tokio::time::timeout(Duration::from_millis(100), refresher.refresh(&name, path)).await;
        assert!(cancelled.is_err());
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Refreshed);
        assert_eq!(runs(path), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_dead_login_is_answered_from_the_cache_for_every_caller() -> TestResult {
        let dir = login("dead", None)?;
        let refresher = Refresher::new(local());
        let (name, path) = (name(), dir.path());
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Dead);
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Dead);
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Dead);
        assert_eq!(runs(path), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_transient_failure_backs_off_pre_start_and_forced_calls_alike() -> TestResult {
        let dir = login("transient", None)?;
        let refresher = Refresher::new(local());
        let (name, path) = (name(), dir.path());
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Transient);
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Transient);
        assert_eq!(runs(path), 1);
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Transient);
        assert_eq!(runs(path), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_forced_refresh_right_after_another_coalesces_with_it() -> TestResult {
        let dir = login("refreshed", None)?;
        let refresher = Refresher::new(local());
        let (name, path) = (name(), dir.path());
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Refreshed);
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Refreshed);
        assert_eq!(runs(path), 1);
        Ok(())
    }

    #[tokio::test]
    async fn only_successful_forced_refreshes_count_and_the_cap_answers_transient() -> TestResult {
        let dir = login("refreshed", None)?;
        let windows = Windows {
            coalesce: Duration::ZERO,
            max_forced: 2,
            ..Windows::default()
        };
        let refresher = Refresher::with_windows(local(), windows);
        let (name, path) = (name(), dir.path());
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Refreshed);
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Refreshed);
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Transient);
        assert_eq!(runs(path), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_forced_transient_is_memoized_by_mtime_and_never_uses_the_cap() -> TestResult {
        let dir = login("transient", None)?;
        let windows = Windows {
            max_forced: 1,
            ..Windows::default()
        };
        let refresher = Refresher::with_windows(local(), windows);
        let (name, path) = (name(), dir.path());
        for _ in 0..3 {
            assert_eq!(refresher.refresh(&name, path).await, Refresh::Transient);
        }
        assert_eq!(runs(path), 1);
        std::fs::write(path.join(CREDENTIALS), "{}")?;
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Transient);
        assert_eq!(runs(path), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_forced_run_asks_for_a_request_and_a_pre_start_run_only_when_stale() -> TestResult {
        let forced = login("refreshed", None)?;
        let refresher = Refresher::new(local());
        assert_eq!(
            refresher.refresh(&name(), forced.path()).await,
            Refresh::Refreshed
        );
        let text = std::fs::read_to_string(forced.path().join("runs"))?;
        assert!(!text.contains("--if-stale"));
        assert!(text.contains("--scratch-root /x/scratch"));
        let pre = login("refreshed", None)?;
        let other = LoginName::new("other")?;
        assert_eq!(
            refresher.ensure(&other, pre.path()).await,
            Refresh::Refreshed
        );
        assert!(std::fs::read_to_string(pre.path().join("runs"))?.contains("--if-stale"));
        Ok(())
    }

    #[tokio::test]
    async fn a_token_near_its_expiry_is_memoized_briefly_and_never_for_the_long_memo() -> TestResult
    {
        let near = login("refreshed 1", None)?;
        let refresher = Refresher::new(local());
        let (name, path) = (name(), near.path());
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Refreshed);
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Refreshed);
        assert_eq!(runs(path), 1);
        let windows = Windows {
            negative: Duration::ZERO,
            ..Windows::default()
        };
        let short = Refresher::with_windows(local(), windows);
        let again = login("refreshed 1", None)?;
        assert_eq!(short.ensure(&name, again.path()).await, Refresh::Refreshed);
        assert_eq!(short.ensure(&name, again.path()).await, Refresh::Refreshed);
        assert_eq!(runs(again.path()), 2);
        let far = login(&format!("refreshed {}", now_ms() + 3_600_000), None)?;
        let other = LoginName::new("other")?;
        assert_eq!(
            refresher.ensure(&other, far.path()).await,
            Refresh::Refreshed
        );
        assert_eq!(
            refresher.ensure(&other, far.path()).await,
            Refresh::Refreshed
        );
        assert_eq!(runs(far.path()), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_run_past_the_deadline_is_dropped_and_frees_the_slot() -> TestResult {
        let dir = login("refreshed", Some("5"))?;
        let windows = Windows {
            deadline: Duration::from_millis(300),
            negative: Duration::ZERO,
            ..Windows::default()
        };
        let refresher = Refresher::with_windows(local(), windows);
        let (name, path) = (name(), dir.path());
        let started = Instant::now();
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Transient);
        assert!(started.elapsed() < Duration::from_secs(3));
        std::fs::remove_file(path.join("delay"))?;
        assert_eq!(refresher.refresh(&name, path).await, Refresh::Refreshed);
        assert_eq!(runs(path), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_credentials_file_voids_the_memo() -> TestResult {
        let dir = login("refreshed", None)?;
        let refresher = Refresher::new(local());
        let (name, path) = (name(), dir.path());
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Refreshed);
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Refreshed);
        assert_eq!(runs(path), 1);
        std::fs::write(path.join(CREDENTIALS), "{}")?;
        assert_eq!(refresher.ensure(&name, path).await, Refresh::Refreshed);
        assert_eq!(runs(path), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_child_that_fails_or_prints_nothing_known_is_transient() -> TestResult {
        let dir = login("surprise", None)?;
        let refresher = Refresher::new(local());
        assert_eq!(
            refresher.refresh(&name(), dir.path()).await,
            Refresh::Transient
        );
        let missing = Refresher::new(ChildRunner::Local {
            exe: PathBuf::from("/nonexistent/fleetd"),
            claude_bin: PathBuf::from("/x/claude"),
            scratch_root: PathBuf::from("/x/scratch"),
        });
        assert_eq!(
            missing.refresh(&name(), dir.path()).await,
            Refresh::Transient
        );
        Ok(())
    }

    fn unit() -> SystemdRefresh {
        SystemdRefresh {
            systemd_run: scripts().join("systemd-run"),
            systemctl: scripts().join("systemctl"),
            exe: PathBuf::from(FLEETD_BIN),
            claude_bin: PathBuf::from("/usr/local/bin/claude-real"),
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

    #[test]
    fn the_unit_binds_one_login_dir_and_carries_the_hardening() {
        let argv = unit().argv(&name(), Path::new("/home/box/.claude-logins/work"), true);
        let expected = [
            "--unit=fleet-login-refresh@work.service",
            "--uid=1001",
            "--property=SupplementaryGroups=2000",
            "--property=BindPaths=-/home/box/.claude-logins/work",
            "--property=ReadWritePaths=-/home/box/.claude-logins/work",
            "--property=PrivateTmp=yes",
            "--property=RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX",
            "--property=ProtectKernelTunables=yes",
            "--property=ProtectKernelModules=yes",
            "--property=LockPersonality=yes",
            "--property=MemoryMax=512M",
            "--property=TasksMax=64",
            "--property=NoNewPrivileges=yes",
            "--property=ProtectProc=invisible",
            "--property=PrivateDevices=yes",
            "--property=RestrictNamespaces=yes",
            "--property=UMask=0077",
            "--property=StateDirectory=fleet-login-refresh",
            "--property=StateDirectoryMode=0700",
        ];
        for item in expected {
            assert!(argv.iter().any(|arg| arg == item), "missing {item}");
        }
        assert!(!argv.iter().any(|arg| arg.ends_with(".claude-logins")));
        assert!(!argv.iter().any(|arg| arg.contains("SystemCallFilter")));
        let at = argv.iter().position(|arg| arg == "--").expect("separator");
        assert_eq!(
            argv[at + 1..],
            [
                "/usr/local/bin/fleetd",
                "login-refresh",
                "--dir",
                "/home/box/.claude-logins/work",
                "--claude-bin",
                "/usr/local/bin/claude-real",
                "--scratch-root",
                "/var/lib/fleet-login-refresh",
                "--if-stale"
            ]
        );
    }

    #[tokio::test]
    async fn a_dropped_run_stops_the_unit_and_kills_the_group() -> TestResult {
        let calls = scripts().join("calls");
        let runner = ChildRunner::Systemd(unit());
        let handle = tokio::spawn(async move {
            runner
                .run(&name(), Path::new("/home/box/.claude-logins/work"), false)
                .await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.abort();
        let _ = handle.await;
        let want = "kill --kill-whom=all --signal=SIGKILL fleet-login-refresh@work.service\nstop fleet-login-refresh@work.service\n";
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(&calls).map_or(true, |text| text != want) {
            assert!(Instant::now() < deadline, "the unit was not stopped");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_call_during_a_pending_stop_never_starts_or_kills_a_unit() -> TestResult {
        let mut slow = unit();
        slow.systemctl = scripts().join("systemctl-slow");
        let runner = ChildRunner::Systemd(slow);
        let dir = Path::new("/home/box/.claude-logins/pending");
        let name = LoginName::new("pending")?;
        let (first, second) = (runner.clone(), runner.clone());
        let task_name = name.clone();
        let handle = tokio::spawn(async move { first.run(&task_name, dir, false).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.abort();
        let _ = handle.await;
        let started = Instant::now();
        let reported = second.run(&name, dir, false).await;
        assert_eq!(reported.0, Refresh::Transient);
        assert!(started.elapsed() < Duration::from_secs(1));
        let log = scripts().join("calls-slow");
        let deadline = Instant::now() + Duration::from_secs(8);
        while std::fs::read_to_string(&log).map_or(0, |text| text.lines().count()) < 2 {
            assert!(Instant::now() < deadline, "the stop did not finish");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(std::fs::read_to_string(&log)?.lines().count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_hanging_systemctl_never_blocks_a_dropped_run() -> TestResult {
        let mut hung = unit();
        hung.systemctl = scripts().join("systemctl-hang");
        let runner = ChildRunner::Systemd(hung);
        let handle = tokio::spawn(async move {
            runner
                .run(&name(), Path::new("/home/box/.claude-logins/hang"), false)
                .await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let started = Instant::now();
        handle.abort();
        let _ = handle.await;
        assert!(started.elapsed() < Duration::from_secs(2));
        Ok(())
    }
}
