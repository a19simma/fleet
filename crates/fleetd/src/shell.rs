//! The Box shell service (ADR-0090, ADR-0096).
//!
//! fleetd opens `ServeShell` outbound, offers one session, and on `Start` runs a PTY shell in a
//! transient unit `fleet-shell@<session>.service` through `systemd-run`. A box target runs as
//! the `user` uid in its home. A Job target runs as the uid that owns the Job directory, in the
//! Job's slice and workdir. The service owns the unit through a guard: a dropped stream, the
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
//! PTY output is read into a buffer of [`SHELL_FRAME_MAX`] bytes, so no read is larger than one
//! frame. An inbound data frame over [`SHELL_FRAME_MAX`] ends the session as refused.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use fleet_core::{SHELL_FRAME_MAX, SHELL_HARD_LIMIT, SHELL_IDLE_LIMIT};
use fleet_proto::v1::fleet_box_shell_client::FleetBoxShellClient;
use fleet_proto::v1::shell_box_frame::Frame as BoxFrame;
use fleet_proto::v1::shell_relay_frame::Frame as RelayFrame;
use fleet_proto::v1::shell_target::Target;
use fleet_proto::v1::{ShellBoxFrame, ShellBoxReady, ShellEndReason, ShellEnded, ShellRelayFrame};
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

/// Account the box target runs as.
pub const BOX_SHELL_USER: &str = "user";

/// Shell program the systemd launcher starts.
pub const DEFAULT_SHELL: &str = "/bin/bash";

/// First reconnect delay after a failed `ServeShell` stream.
pub const RECONNECT_FIRST: Duration = Duration::from_secs(1);

/// How long a finished session waits for the server to close its stream, so the end frame
/// queued last is flushed before the call is dropped.
const END_DRAIN: Duration = Duration::from_secs(5);

/// Longest reconnect delay.
pub const RECONNECT_MAX: Duration = Duration::from_secs(30);

const PASSWD_PATH: &str = "/etc/passwd";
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

/// Where one shell runs and as whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSite {
    /// The uid the shell runs as. Never 0.
    pub uid: u32,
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
    fn stop(&mut self);
    /// The exit code once the shell has exited, `None` while it runs or after a signal.
    fn exit_code(&mut self) -> Option<i32>;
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

/// The production [`JobLiveness`]: the Job's `fleet-agent@<id>.service` unit through `systemctl`.
///
/// A failed call counts as live, so a `systemctl` fault never kills a session.
#[derive(Debug, Clone)]
pub struct SystemdJobLiveness {
    ctl: Ctl,
}

impl SystemdJobLiveness {
    /// Checks units through the absolute `systemctl` path.
    #[must_use]
    pub fn new(systemctl: impl Into<PathBuf>) -> Self {
        Self {
            ctl: Ctl::new(systemctl),
        }
    }
}

impl JobLiveness for SystemdJobLiveness {
    fn is_live(&self, job_id: &str) -> bool {
        if !self.ctl.is_absolute() {
            return true;
        }
        let unit = unit_name(job_id);
        let output = self
            .ctl
            .command(&["show", &unit, "-p", "ActiveState"])
            .stdout(Stdio::piped())
            .output();
        match output {
            Ok(out) if out.status.success() && out.stdout.len() <= SHOW_CAP => {
                String::from_utf8(out.stdout).map_or(true, |show| is_live(&show))
            }
            _ => true,
        }
    }
}

struct Pty {
    master: OwnedFd,
    slave: File,
}

fn open_pty(cols: u16, rows: u16) -> io::Result<Pty> {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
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

struct ChildUnit {
    child: Child,
    unit: Option<(Ctl, String)>,
}

impl ShellUnit for ChildUnit {
    fn stop(&mut self) {
        if let Some((ctl, unit)) = self.unit.take() {
            std::thread::spawn(move || {
                let _ = ctl.run(&["kill", "--kill-whom=all", "--signal=SIGKILL", &unit]);
                let _ = ctl.run(&["stop", &unit]);
            });
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.child.try_wait().ok().flatten().and_then(|s| s.code())
    }
}

impl Drop for ChildUnit {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Runs a fixed program on a local PTY with no systemd. The site is ignored.
#[derive(Debug, Clone)]
pub struct LocalLauncher {
    program: PathBuf,
    args: Vec<String>,
}

impl LocalLauncher {
    /// A launcher that runs `program` with `args`.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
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
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()?;
        drop(pty.slave);
        Ok(ShellProcess {
            pty: pty.master,
            unit: Box::new(ChildUnit { child, unit: None }),
        })
    }
}

/// Runs each shell as a transient `fleet-shell@<session>.service` through `systemd-run --pty`.
///
/// The unit sets `User=` from the site uid, `WorkingDirectory=`, `KillMode=control-group` and,
/// for a Job target, the Job slice. `systemd-run` and `systemctl` run with an empty environment
/// and absolute paths.
#[derive(Debug, Clone)]
pub struct SystemdShellLauncher {
    systemd_run: PathBuf,
    systemctl: PathBuf,
    shell: PathBuf,
}

impl SystemdShellLauncher {
    /// A launcher using the given absolute `systemd-run` and `systemctl` paths.
    #[must_use]
    pub fn new(systemd_run: impl Into<PathBuf>, systemctl: impl Into<PathBuf>) -> Self {
        Self {
            systemd_run: systemd_run.into(),
            systemctl: systemctl.into(),
            shell: PathBuf::from(DEFAULT_SHELL),
        }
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
            format!("--working-directory={}", spec.site.workdir.display()),
            format!("--setenv=TERM={TERM}"),
            "--property=KillMode=control-group".to_owned(),
        ];
        if let Some(slice) = &spec.site.slice {
            argv.push(format!("--slice={slice}"));
        }
        argv.push("--".to_owned());
        argv.push(self.shell.display().to_string());
        argv.push("-l".to_owned());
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
            }),
        })
    }
}

fn passwd_uid_home(text: &str, name: &str) -> Option<(u32, PathBuf)> {
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next()? != name {
            return None;
        }
        let uid = fields.nth(1)?.parse().ok()?;
        let home = fields.nth(2)?;
        Some((uid, PathBuf::from(home)))
    })
}

fn safe_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// The production [`ShellSites`]: the box home as `user`, a Job directory as its owner.
#[derive(Debug, Clone)]
pub struct BoxSites {
    passwd: PathBuf,
    jobs_dir: PathBuf,
}

impl BoxSites {
    /// Sites under `jobs_dir`, reading the account list at `/etc/passwd`.
    #[must_use]
    pub fn new(jobs_dir: impl Into<PathBuf>) -> Self {
        Self {
            passwd: PathBuf::from(PASSWD_PATH),
            jobs_dir: jobs_dir.into(),
        }
    }

    /// Replaces the account list path.
    #[must_use]
    pub fn with_passwd(mut self, passwd: impl Into<PathBuf>) -> Self {
        self.passwd = passwd.into();
        self
    }

    fn box_site(&self) -> Option<ShellSite> {
        let mut text = String::new();
        File::open(&self.passwd)
            .ok()?
            .take(PASSWD_CAP)
            .read_to_string(&mut text)
            .ok()?;
        let (uid, home) = passwd_uid_home(&text, BOX_SHELL_USER)?;
        (uid != 0 && home.is_absolute()).then_some(ShellSite {
            uid,
            workdir: home,
            slice: None,
        })
    }

    fn job_site(&self, job_id: &str) -> Option<ShellSite> {
        if !safe_job_id(job_id) {
            return None;
        }
        let dir = self.jobs_dir.join(job_id);
        let meta = fs::symlink_metadata(&dir).ok()?;
        (meta.is_dir() && meta.uid() != 0).then(|| ShellSite {
            uid: meta.uid(),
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

/// The session loop and its seams.
pub struct ShellService {
    launcher: Arc<dyn ShellLauncher>,
    sites: Arc<dyn ShellSites>,
    limits: ShellLimits,
    liveness: Option<Arc<dyn JobLiveness>>,
    job_poll: Duration,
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
        }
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
            Target::BoxHome(_) => None,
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
        let blocking = Arc::clone(&self.launcher);
        let launched = tokio::task::spawn_blocking(move || blocking.launch(&spec)).await;
        let Ok(Ok(process)) = launched else {
            tracing::warn!("shell launch failed");
            let _ = out.send(ended(ShellEndReason::Refused, None)).await;
            return false;
        };
        self.pump(process, job_id, relay, out, shutdown).await;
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
            unit.stop();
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
        let (watcher, mut job_end) = match watch {
            Some((task, rx)) => (Some(task), Some(rx)),
            None => (None, None),
        };
        let hard = Instant::now() + self.limits.hard;
        let mut idle_at = Instant::now() + self.limits.idle;
        let finish = loop {
            tokio::select! {
                () = stop_signal(&mut shutdown) => break Finish::Report(ShellEndReason::BoxGone),
                () = job_ended(&mut job_end) => break Finish::JobEnded,
                () = tokio::time::sleep_until(hard) => {
                    break Finish::Report(ShellEndReason::HardLimit);
                }
                () = tokio::time::sleep_until(idle_at) => break Finish::Report(ShellEndReason::Idle),
                chunk = output_rx.recv() => {
                    let Some(data) = chunk else { break Finish::Report(ShellEndReason::Exited) };
                    idle_at = Instant::now() + self.limits.idle;
                    let frame = ShellBoxFrame { frame: Some(BoxFrame::Data(data)) };
                    if out.send(frame).await.is_err() {
                        break Finish::Lost;
                    }
                }
                frame = relay.recv() => {
                    let Some(Ok(frame)) = frame else { break Finish::Lost };
                    match frame.frame {
                        Some(RelayFrame::Data(data)) => {
                            idle_at = Instant::now() + self.limits.idle;
                            if data.len() > SHELL_FRAME_MAX || input_tx.try_send(data).is_err() {
                                break Finish::Report(ShellEndReason::Refused);
                            }
                        }
                        Some(RelayFrame::Resize(size)) => {
                            idle_at = Instant::now() + self.limits.idle;
                            if size.cols > 0 && size.rows > 0 {
                                let cols = clamp_dimension(size.cols, DEFAULT_COLS);
                                let rows = clamp_dimension(size.rows, DEFAULT_ROWS);
                                let _ = set_size(&master, cols, rows);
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
        unit.stop();
        if let Some(task) = watcher {
            task.abort();
        }
        drop(input_tx);
        reader.abort();
        writer.abort();
        drop(master);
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

    /// Offers sessions to the server until `shutdown` resolves.
    ///
    /// Each pass opens `ServeShell`, serves at most one session and opens again. A failed or
    /// short-lived stream waits an exponentially longer delay, up to [`RECONNECT_MAX`]. The delay
    /// resets only after a stream that stayed up that long.
    pub async fn run(self, channel: Channel, token: Token, mut shutdown: watch::Receiver<bool>) {
        let mut delay = RECONNECT_FIRST;
        while !*shutdown.borrow() {
            let opened = Instant::now();
            self.offer(&channel, &token, &shutdown).await;
            if opened.elapsed() >= RECONNECT_MAX {
                delay = RECONNECT_FIRST;
            } else {
                tokio::select! {
                    () = stop_signal(&mut shutdown) => return,
                    () = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(RECONNECT_MAX);
            }
        }
    }

    async fn offer(&self, channel: &Channel, token: &Token, shutdown: &watch::Receiver<bool>) {
        let Ok(authorization) = token.header() else {
            tracing::warn!("shell stream failed: token is not usable");
            return;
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
            _ = &mut session => {
                let _ = tokio::time::timeout(END_DRAIN, &mut bridge).await;
            }
            () = &mut bridge => {
                session.await;
            }
        }
    }
}

async fn stop_signal(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}
