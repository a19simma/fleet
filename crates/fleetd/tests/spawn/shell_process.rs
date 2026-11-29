//! Box shell service against real PTYs and child processes (ADR-0090, ADR-0096).
//!
//! Sessions run over channels, so no socket is bound. The launcher seam runs `cat` on a local
//! PTY on every host. The ignored test drives the real systemd launcher and needs root, systemd
//! and an account `user`; run it with
//! `cargo nextest run -p fleetd --test shell_process --run-ignored only`. Own test binary
//! because it spawns children.

use std::error::Error;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_proto::v1::fleet_box_shell_server::{FleetBoxShell, FleetBoxShellServer};
use fleet_proto::v1::shell_box_frame::Frame as BoxFrame;
use fleet_proto::v1::shell_relay_frame::Frame as RelayFrame;
use fleet_proto::v1::shell_target::Target;
use fleet_proto::v1::{
    ListShellTargetsReply, ListShellTargetsRequest, ShellBoxFrame, ShellBoxHome, ShellClientFrame,
    ShellEndReason, ShellEnded, ShellJobTarget, ShellLoginToken, ShellRelayFrame, ShellResize,
    ShellServerFrame, ShellStart, ShellTarget,
};
use fleetd::shell::{
    BoxSites, DERIVE_SCRIPT, INSTALL_SCRIPT, JobLiveness, LOGIN_INSTALL_READY, LocalLauncher,
    REMOVE_SCRIPT, ShellEntry, ShellLauncher, ShellLimits, ShellProcess, ShellService, ShellSite,
    ShellSites, ShellSpec, SystemdJobLiveness, SystemdShellLauncher, TOKEN_SCRIPT,
};
use fleetd::token::Token;
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status, Streaming};

type TestResult = Result<(), Box<dyn Error>>;
type Relay = mpsc::Sender<Result<ShellRelayFrame, Status>>;

const WIDE: Duration = Duration::from_secs(30);

struct FixedSites(ShellSite);

impl ShellSites for FixedSites {
    fn resolve(&self, _target: &Target) -> Option<ShellSite> {
        Some(self.0.clone())
    }
}

struct Recording<L> {
    inner: L,
    specs: Arc<Mutex<Vec<ShellSpec>>>,
}

impl<L: ShellLauncher> ShellLauncher for Recording<L> {
    fn launch(&self, spec: &ShellSpec) -> io::Result<ShellProcess> {
        self.specs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(spec.clone());
        self.inner.launch(spec)
    }
}

struct Harness {
    relay: Relay,
    out: mpsc::Receiver<ShellBoxFrame>,
    stop: watch::Sender<bool>,
    session: tokio::task::JoinHandle<bool>,
    pid_file: PathBuf,
    specs: Arc<Mutex<Vec<ShellSpec>>>,
}

fn site() -> ShellSite {
    ShellSite {
        entry: ShellEntry::Login,
        uid: 4242,
        gid: 4343,
        workdir: PathBuf::from("/home/user"),
        slice: None,
    }
}

fn start_frame() -> ShellRelayFrame {
    ShellRelayFrame {
        frame: Some(RelayFrame::Start(ShellStart {
            target: Some(ShellTarget {
                target: Some(Target::BoxHome(ShellBoxHome {})),
            }),
            cols: 100,
            rows: 30,
        })),
    }
}

fn data(bytes: &[u8]) -> ShellRelayFrame {
    ShellRelayFrame {
        frame: Some(RelayFrame::Data(bytes.to_vec())),
    }
}

fn start_session(dir: &Path) -> Harness {
    start_custom(dir, "exec cat", 64, ShellLimits::default())
}

fn start_custom(dir: &Path, tail: &str, out_cap: usize, limits: ShellLimits) -> Harness {
    let pid_file = dir.join("pid");
    let script = format!("echo $$ > {}; {tail}", pid_file.display());
    let specs = Arc::new(Mutex::new(Vec::new()));
    let launcher = Recording {
        inner: LocalLauncher::new("/bin/sh", vec!["-c".to_owned(), script]),
        specs: Arc::clone(&specs),
    };
    let service =
        ShellService::new(Arc::new(launcher), Arc::new(FixedSites(site()))).with_limits(limits);
    let (relay, relay_rx) = mpsc::channel(8);
    let (out_tx, out) = mpsc::channel(out_cap);
    let (stop, stop_rx) = watch::channel(false);
    let session =
        tokio::spawn(async move { service.serve_session(relay_rx, out_tx, stop_rx).await });
    Harness {
        relay,
        out,
        stop,
        session,
        pid_file,
        specs,
    }
}

async fn next_frame(out: &mut mpsc::Receiver<ShellBoxFrame>) -> Result<BoxFrame, Box<dyn Error>> {
    let frame = tokio::time::timeout(WIDE, out.recv())
        .await?
        .ok_or("out closed")?;
    frame.frame.ok_or_else(|| "empty frame".into())
}

async fn next_ended(out: &mut mpsc::Receiver<ShellBoxFrame>) -> Result<ShellEnded, Box<dyn Error>> {
    loop {
        if let BoxFrame::Ended(end) = next_frame(out).await? {
            return Ok(end);
        }
    }
}

async fn assert_silent_end(out: &mut mpsc::Receiver<ShellBoxFrame>) -> TestResult {
    tokio::time::timeout(WIDE, async {
        while let Some(frame) = out.recv().await {
            assert!(
                matches!(frame.frame, Some(BoxFrame::Data(_))),
                "frame after end"
            );
        }
    })
    .await?;
    Ok(())
}

async fn read_until(out: &mut mpsc::Receiver<ShellBoxFrame>, needle: &str) -> TestResult {
    let mut seen = Vec::new();
    loop {
        match next_frame(out).await? {
            BoxFrame::Data(bytes) => {
                seen.extend_from_slice(&bytes);
                if String::from_utf8_lossy(&seen).contains(needle) {
                    return Ok(());
                }
            }
            BoxFrame::Ready(_) => {}
            BoxFrame::Ended(_) => return Err("ended before the echo".into()),
        }
    }
}

async fn pid_of(file: &Path) -> Result<Pid, Box<dyn Error>> {
    tokio::time::timeout(WIDE, async {
        loop {
            if let Some(pid) = fs::read_to_string(file)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
                .and_then(Pid::from_raw)
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(Into::into)
}

async fn assert_gone(pid: Pid) -> TestResult {
    tokio::time::timeout(WIDE, async {
        while test_kill_process(pid) != Err(Errno::SRCH) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}

async fn started(harness: &mut Harness) -> Result<Pid, Box<dyn Error>> {
    assert!(matches!(
        next_frame(&mut harness.out).await?,
        BoxFrame::Ready(_)
    ));
    harness.relay.send(Ok(start_frame())).await?;
    harness.relay.send(Ok(data(b"hello-shell\n"))).await?;
    read_until(&mut harness.out, "hello-shell").await?;
    pid_of(&harness.pid_file).await
}

#[tokio::test]
async fn pty_round_trip_then_close_ends_the_unit() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut harness = start_session(dir.path());
    let pid = started(&mut harness).await?;
    harness
        .relay
        .send(Ok(ShellRelayFrame {
            frame: Some(RelayFrame::Close(ShellEnded::default())),
        }))
        .await?;
    let end = next_ended(&mut harness.out).await?;
    assert_eq!(end.reason, i32::from(ShellEndReason::ClientClosed));
    assert!(tokio::time::timeout(WIDE, harness.session).await??);
    assert_gone(pid).await
}

#[tokio::test]
async fn a_resize_frame_signals_the_shell_with_sigwinch() -> TestResult {
    let dir = tempfile::tempdir()?;
    let tail = "trap 'echo got-winch' WINCH; echo armed; while :; do sleep 0.05; done";
    let mut harness = start_custom(dir.path(), tail, 64, ShellLimits::default());
    assert!(matches!(
        next_frame(&mut harness.out).await?,
        BoxFrame::Ready(_)
    ));
    harness.relay.send(Ok(start_frame())).await?;
    read_until(&mut harness.out, "armed").await?;
    harness
        .relay
        .send(Ok(ShellRelayFrame {
            frame: Some(RelayFrame::Resize(ShellResize {
                cols: 120,
                rows: 40,
            })),
        }))
        .await?;
    read_until(&mut harness.out, "got-winch").await?;
    let pid = pid_of(&harness.pid_file).await?;
    harness.stop.send(true)?;
    assert_gone(pid).await
}

struct LateReader(Mutex<Option<oneshot::Sender<Option<ShellEnded>>>>);

#[tonic::async_trait]
impl FleetBoxShell for LateReader {
    type OpenShellStream = BoxStream<ShellServerFrame>;
    type ServeShellStream = BoxStream<ShellRelayFrame>;

    async fn open_shell(
        &self,
        _request: Request<Streaming<ShellClientFrame>>,
    ) -> Result<Response<Self::OpenShellStream>, Status> {
        Err(Status::unimplemented("not served"))
    }

    async fn list_shell_targets(
        &self,
        _request: Request<ListShellTargetsRequest>,
    ) -> Result<Response<ListShellTargetsReply>, Status> {
        Err(Status::unimplemented("not served"))
    }

    async fn serve_shell(
        &self,
        request: Request<Streaming<ShellBoxFrame>>,
    ) -> Result<Response<Self::ServeShellStream>, Status> {
        let mut inbound = request.into_inner();
        let report = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            let _ = inbound.message().await;
            let _ = tx.send(Ok(start_frame())).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mut seen = None;
            while let Ok(Some(frame)) = inbound.message().await {
                if let Some(BoxFrame::Ended(ended)) = frame.frame {
                    seen = Some(ended);
                    break;
                }
            }
            if let Some(report) = report {
                let _ = report.send(seen);
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

#[tokio::test]
async fn a_shell_that_exits_at_once_still_delivers_its_end_to_a_slow_reader() -> TestResult {
    let (report, reported) = oneshot::channel();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetBoxShellServer::new(LateReader(Mutex::new(Some(
                report,
            )))))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let channel = tonic::transport::Endpoint::from_shared(url)?
        .connect()
        .await?;
    let launcher = LocalLauncher::new("/bin/sh", vec!["-c".to_owned(), "exit 0".to_owned()]);
    let service = ShellService::new(Arc::new(launcher), Arc::new(FixedSites(site())));
    let (stop, stop_rx) = watch::channel(false);
    let offer = tokio::spawn(async move {
        service
            .run(channel, Token::new("shell-test-token"), stop_rx)
            .await;
    });
    let ended = tokio::time::timeout(WIDE, reported)
        .await??
        .ok_or("the box stream closed without an end frame")?;
    assert_eq!(ended.reason, i32::from(ShellEndReason::Exited));
    let _ = stop.send(true);
    tokio::time::timeout(WIDE, offer).await??;
    server.abort();
    Ok(())
}

#[derive(Clone)]
struct Flag {
    live: Arc<AtomicBool>,
    polls: Arc<AtomicUsize>,
}

impl Flag {
    fn new(live: bool) -> Self {
        Self {
            live: Arc::new(AtomicBool::new(live)),
            polls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn polls(&self) -> usize {
        self.polls.load(Ordering::SeqCst)
    }
}

impl JobLiveness for Flag {
    fn is_live(&self, _job_id: &str) -> bool {
        self.polls.fetch_add(1, Ordering::SeqCst);
        self.live.load(Ordering::SeqCst)
    }
}

async fn polls_reach(flag: &Flag, count: usize) -> TestResult {
    tokio::time::timeout(WIDE, async {
        while flag.polls() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

struct Opened {
    relay: Relay,
    out: mpsc::Receiver<ShellBoxFrame>,
    session: tokio::task::JoinHandle<bool>,
    pid_file: PathBuf,
    _stop: watch::Sender<bool>,
}

async fn open_with(
    dir: &Path,
    name: &str,
    flag: &Flag,
    poll: Duration,
    start: ShellRelayFrame,
) -> Result<Opened, Box<dyn Error>> {
    let pid_file = dir.join(name);
    let script = format!("echo $$ > {}; exec cat", pid_file.display());
    let service = ShellService::new(
        Arc::new(LocalLauncher::new("/bin/sh", vec!["-c".to_owned(), script])),
        Arc::new(FixedSites(site())),
    )
    .with_job_liveness(Arc::new(flag.clone()), poll);
    let (relay, relay_rx) = mpsc::channel(8);
    let (out_tx, mut out) = mpsc::channel(64);
    let (stop, stop_rx) = watch::channel(false);
    let session =
        tokio::spawn(async move { service.serve_session(relay_rx, out_tx, stop_rx).await });
    relay.send(Ok(start)).await?;
    relay.send(Ok(data(b"hello-shell\n"))).await?;
    read_until(&mut out, "hello-shell").await?;
    Ok(Opened {
        relay,
        out,
        session,
        pid_file,
        _stop: stop,
    })
}

fn job_start_frame() -> ShellRelayFrame {
    ShellRelayFrame {
        frame: Some(RelayFrame::Start(ShellStart {
            target: Some(ShellTarget {
                target: Some(Target::Job(ShellJobTarget {
                    job_id: "job-1".to_owned(),
                })),
            }),
            cols: 100,
            rows: 30,
        })),
    }
}

#[tokio::test]
async fn a_job_shell_ends_as_exited_when_the_job_ends_and_a_box_shell_does_not() -> TestResult {
    let dir = tempfile::tempdir()?;
    let flag = Flag::new(true);
    let poll = Duration::from_millis(50);
    let mut job = open_with(dir.path(), "job-pid", &flag, poll, job_start_frame()).await?;
    let mut boxed = open_with(dir.path(), "box-pid", &flag, poll, start_frame()).await?;
    let job_pid = pid_of(&job.pid_file).await?;
    polls_reach(&flag, 3).await?;
    assert!(!job.session.is_finished());
    assert!(!boxed.session.is_finished());
    flag.live.store(false, Ordering::SeqCst);
    let end = next_ended(&mut job.out).await?;
    assert_eq!(end.reason, i32::from(ShellEndReason::Exited));
    assert_eq!(end.exit_code, None);
    assert!(tokio::time::timeout(WIDE, job.session).await??);
    assert_gone(job_pid).await?;
    assert_silent_end(&mut job.out).await?;
    assert!(!boxed.session.is_finished());
    boxed
        .relay
        .send(Ok(ShellRelayFrame {
            frame: Some(RelayFrame::Close(ShellEnded::default())),
        }))
        .await?;
    let end = next_ended(&mut boxed.out).await?;
    assert_eq!(end.reason, i32::from(ShellEndReason::ClientClosed));
    Ok(())
}

#[tokio::test]
async fn the_job_watcher_is_aborted_when_the_session_ends() -> TestResult {
    let dir = tempfile::tempdir()?;
    let flag = Flag::new(true);
    let poll = Duration::from_millis(100);
    let mut job = open_with(dir.path(), "job-pid", &flag, poll, job_start_frame()).await?;
    polls_reach(&flag, 1).await?;
    job.relay
        .send(Ok(ShellRelayFrame {
            frame: Some(RelayFrame::Close(ShellEnded::default())),
        }))
        .await?;
    let end = next_ended(&mut job.out).await?;
    assert_eq!(end.reason, i32::from(ShellEndReason::ClientClosed));
    assert!(tokio::time::timeout(WIDE, job.session).await??);
    tokio::time::sleep(poll * 2).await;
    let settled = flag.polls();
    tokio::time::sleep(poll * 15).await;
    assert_eq!(flag.polls(), settled);
    Ok(())
}

#[tokio::test]
async fn the_idle_and_hard_limits_end_a_quiet_session_and_kill_the_unit() -> TestResult {
    let quiet = ShellLimits {
        idle: Duration::from_millis(300),
        hard: WIDE,
    };
    let capped = ShellLimits {
        idle: WIDE,
        hard: Duration::from_millis(300),
    };
    for (limits, reason) in [
        (quiet, ShellEndReason::Idle),
        (capped, ShellEndReason::HardLimit),
    ] {
        let dir = tempfile::tempdir()?;
        let mut harness = start_custom(dir.path(), "exec cat", 64, limits);
        assert!(matches!(
            next_frame(&mut harness.out).await?,
            BoxFrame::Ready(_)
        ));
        harness.relay.send(Ok(start_frame())).await?;
        let pid = pid_of(&harness.pid_file).await?;
        let end = next_ended(&mut harness.out).await?;
        assert_eq!(end.reason, i32::from(reason));
        assert!(tokio::time::timeout(WIDE, harness.session).await??);
        assert_gone(pid).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_never_read_out_channel_does_not_stall_the_hard_limit() -> TestResult {
    let dir = tempfile::tempdir()?;
    let limits = ShellLimits {
        idle: WIDE,
        hard: Duration::from_millis(500),
    };
    let mut harness = start_custom(dir.path(), "exec cat", 1, limits);
    harness.relay.send(Ok(start_frame())).await?;
    harness.relay.send(Ok(data(b"hello-shell\n"))).await?;
    let pid = pid_of(&harness.pid_file).await?;
    assert_gone(pid).await?;
    let end = next_ended(&mut harness.out).await?;
    assert_eq!(end.reason, i32::from(ShellEndReason::HardLimit));
    assert!(tokio::time::timeout(WIDE, harness.session).await??);
    Ok(())
}

#[tokio::test]
async fn an_input_burst_over_the_queue_waits_for_the_shell_instead_of_refusing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut harness = start_custom(dir.path(), "sleep 1; exec cat", 64, ShellLimits::default());
    assert!(matches!(
        next_frame(&mut harness.out).await?,
        BoxFrame::Ready(_)
    ));
    harness.relay.send(Ok(start_frame())).await?;
    let mut line = vec![b'x'; 1000];
    line.push(b'\n');
    let relay = harness.relay.clone();
    let sender = tokio::spawn(async move {
        for _ in 0..20 {
            if relay.send(Ok(data(&line))).await.is_err() {
                return false;
            }
        }
        relay
            .send(Ok(ShellRelayFrame {
                frame: Some(RelayFrame::Close(ShellEnded::default())),
            }))
            .await
            .is_ok()
    });
    let end = tokio::time::timeout(WIDE, next_ended(&mut harness.out)).await??;
    assert_eq!(end.reason, i32::from(ShellEndReason::ClientClosed));
    assert!(tokio::time::timeout(WIDE, sender).await??);
    Ok(())
}

#[tokio::test]
async fn stream_drop_and_owner_shutdown_kill_the_unit_and_nothing_fires_after() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut dropped = start_session(dir.path());
    let pid = started(&mut dropped).await?;
    drop(dropped.relay);
    assert!(tokio::time::timeout(WIDE, dropped.session).await??);
    assert_gone(pid).await?;
    assert_silent_end(&mut dropped.out).await?;

    let dir = tempfile::tempdir()?;
    let mut owned = start_session(dir.path());
    let pid = started(&mut owned).await?;
    owned.stop.send(true)?;
    let end = next_ended(&mut owned.out).await?;
    assert_eq!(end.reason, i32::from(ShellEndReason::BoxGone));
    assert!(tokio::time::timeout(WIDE, owned.session).await??);
    assert_gone(pid).await?;
    assert_silent_end(&mut owned.out).await?;
    Ok(())
}

#[tokio::test]
async fn shell_never_runs_as_root_or_fleetd_and_hostile_targets_are_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut harness = start_session(dir.path());
    started(&mut harness).await?;
    let spec = harness
        .specs
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .first()
        .cloned()
        .ok_or("no launch recorded")?;
    assert_eq!(spec.site.uid, 4242);
    assert_eq!((spec.cols, spec.rows), (100, 30));
    let argv = SystemdShellLauncher::new("/usr/bin/systemd-run", "/usr/bin/systemctl").argv(&spec);
    assert!(argv.contains(&"--uid=4242".to_owned()));
    assert!(argv.contains(&"--gid=4343".to_owned()));
    assert!(argv.contains(&"--property=RuntimeMaxSec=7500".to_owned()));
    assert!(argv.contains(&"--working-directory=/home/user".to_owned()));
    assert!(argv.contains(&format!("--unit={}", spec.unit())));
    assert!(spec.unit().starts_with("fleet-shell@"));
    drop(harness.relay);

    let passwd = dir.path().join("passwd");
    let sites = BoxSites::new(dir.path().join("jobs")).with_passwd(&passwd);
    let home = Target::BoxHome(ShellBoxHome {});
    fs::write(
        &passwd,
        "root:x:0:0::/root:/bin/sh\nuser:x:1001:1001::/home/user:/bin/bash\n",
    )?;
    let resolved = sites.resolve(&home).ok_or("user not resolved")?;
    assert_eq!(
        (resolved.uid, resolved.gid, resolved.workdir),
        (1001, 1001, PathBuf::from("/home/user"))
    );
    fs::write(&passwd, "user:x:0:0::/root:/bin/sh\n")?;
    assert_eq!(sites.resolve(&home), None);
    fs::write(&passwd, "other:x:1001:1001::/home/other:/bin/sh\n")?;
    assert_eq!(sites.resolve(&home), None);
    fs::write(&passwd, "box:x:2000:2000::/home/box:/bin/bash\n")?;
    assert_eq!(sites.resolve(&home), None);
    let renamed = BoxSites::new(dir.path().join("jobs"))
        .with_passwd(&passwd)
        .with_box_user("box");
    let resolved = renamed.resolve(&home).ok_or("box user not resolved")?;
    assert_eq!(
        (resolved.uid, resolved.workdir),
        (2000, PathBuf::from("/home/box"))
    );
    Ok(())
}

const FLEETD_UID: u32 = 986;

fn jobs_fixture(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let jobs = root.join("jobs");
    for dir in ["job1", ".agent/job1", ".cache", ".codex", ".kimi", "4242"] {
        fs::create_dir_all(jobs.join(dir))?;
    }
    fs::set_permissions(jobs.join("job1"), fs::Permissions::from_mode(0o2770))?;
    symlink(jobs.join("job1"), jobs.join("link"))?;
    fs::write(jobs.join("plain"), "x")?;
    Ok(jobs)
}

fn job(id: &str) -> Target {
    Target::Job(ShellJobTarget {
        job_id: id.to_owned(),
    })
}

#[test]
fn a_job_shell_runs_as_the_job_account_and_never_as_the_dir_owner_fleetd_or_root() -> TestResult {
    let dir = tempfile::tempdir()?;
    let jobs = jobs_fixture(dir.path())?;
    let passwd = dir.path().join("passwd");
    let euid = rustix::process::geteuid().as_raw();
    let table = format!(
        "root:x:0:0::/root:/bin/sh\nfleet-job:x:985:987:gecos:/nonexistent:/bin/false\nfleetd:x:{FLEETD_UID}:{FLEETD_UID}::/var/lib/fleetd:/bin/false\nowner:x:{euid}:{euid}::/home/owner:/bin/false\n"
    );
    fs::write(&passwd, &table)?;
    assert_eq!(fs::symlink_metadata(jobs.join("job1"))?.uid(), euid);
    let sites = || {
        BoxSites::new(&jobs)
            .with_passwd(&passwd)
            .with_fleetd_uid(FLEETD_UID)
    };
    let site = sites()
        .with_job_account("fleet-job")
        .resolve(&job("job1"))
        .ok_or("job account not resolved")?;
    assert_eq!(
        (site.uid, site.gid, site.workdir.clone()),
        (985, 987, jobs.join("job1"))
    );
    assert!(site.slice.is_some());
    assert_ne!(site.uid, euid);

    let account = sites().with_job_account("fleet-job");
    let hostile = [
        "",
        ".",
        "..",
        ".agent",
        ".cache",
        ".codex",
        ".kimi",
        "../job1",
        "job1/",
        "a/b",
        "link",
        "plain",
        "missing",
        "job1\0",
        "job 1",
        "job1\n",
        "job\u{2028}1",
        "jöb1",
    ];
    for id in hostile {
        assert_eq!(account.resolve(&job(id)), None, "{id:?}");
    }
    assert_eq!(account.resolve(&job(&"x".repeat(65))), None);

    assert_eq!(sites().resolve(&job("job1")), None, "no job account set");
    for name in ["root", "fleetd", "missing", "fleet-jo", ""] {
        let refused = sites().with_job_account(name);
        assert_eq!(refused.resolve(&job("job1")), None, "{name:?}");
    }
    let default_uid = BoxSites::new(&jobs)
        .with_passwd(&passwd)
        .with_job_account("owner");
    assert_eq!(default_uid.resolve(&job("job1")), None, "fleetd's euid");
    Ok(())
}

#[test]
fn the_passwd_read_takes_bytes_the_first_matching_line_and_a_capped_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let jobs = jobs_fixture(dir.path())?;
    let passwd = dir.path().join("passwd");
    let sites = BoxSites::new(&jobs)
        .with_passwd(&passwd)
        .with_fleetd_uid(FLEETD_UID)
        .with_job_account("fleet-job");
    let uid_of = |sites: &BoxSites| sites.resolve(&job("job1")).map(|site| site.uid);

    let mut bytes = b"junk:\xff\xfe:1:1\n".to_vec();
    bytes.extend_from_slice(b"fleet-job:x:985:987::/h:/bin/false\n");
    fs::write(&passwd, &bytes)?;
    assert_eq!(uid_of(&sites), Some(985), "invalid bytes on another line");

    fs::write(
        &passwd,
        "fleet-job:x:985:987::/h:/bin/false\nfleet-job:x:0:0::/h:/bin/false\n",
    )?;
    assert_eq!(uid_of(&sites), Some(985), "first matching line wins");
    fs::write(
        &passwd,
        "fleet-job:x:0:0::/h:/bin/false\nfleet-job:x:985:987::/h:/bin/false\n",
    )?;
    assert_eq!(
        uid_of(&sites),
        None,
        "a later line never replaces the first"
    );
    fs::write(
        &passwd,
        "fleet-job:x:abc:987::/h:/bin/false\nfleet-job:x:985:987::/h:/bin/false\n",
    )?;
    assert_eq!(
        uid_of(&sites),
        None,
        "a malformed first match does not fall through"
    );

    let mut over = b"fleet-job:x:985:987::/h:/bin/false\n".to_vec();
    over.resize(1024 * 1024 + 1, b'#');
    fs::write(&passwd, &over)?;
    assert_eq!(uid_of(&sites), None, "a file over the cap is refused");
    over.truncate(1024 * 1024);
    fs::write(&passwd, &over)?;
    assert_eq!(uid_of(&sites), Some(985), "a file at the cap is read");
    Ok(())
}

fn write_script(path: &Path, body: &str) -> io::Result<()> {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

const FAKE_SYSTEMCTL: &str = r#"#!/bin/sh
dir=$(dirname "$0")
echo "$*" >> "$dir/calls"
case "$1" in
show)
  f="$dir/state.$2"
  if [ -f "$f" ]; then echo "ActiveState=$(cat "$f")"; else echo "ActiveState=inactive"; fi
  ;;
kill)
  f="$dir/killfail"
  if [ -f "$f" ]; then
    n=$(cat "$f")
    if [ "$n" -gt 0 ]; then
      echo $((n - 1)) > "$f"
      exit 5
    fi
  fi
  ;;
list-units)
  cat "$dir/list"
  ;;
esac
exit 0
"#;

struct FakeCtl {
    dir: PathBuf,
    systemd_run: PathBuf,
    systemctl: PathBuf,
}

impl FakeCtl {
    fn new(dir: &Path) -> Result<Self, Box<dyn Error>> {
        let systemd_run = dir.join("systemd-run");
        let systemctl = dir.join("systemctl");
        write_script(&systemd_run, "#!/bin/sh\nexec cat\n")?;
        write_script(&systemctl, FAKE_SYSTEMCTL)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            systemd_run,
            systemctl,
        })
    }

    fn launcher(&self) -> SystemdShellLauncher {
        SystemdShellLauncher::new(&self.systemd_run, &self.systemctl)
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn count_calls(calls: &[String], prefix: &str, unit: &str) -> usize {
    calls
        .iter()
        .filter(|call| call.starts_with(prefix) && call.ends_with(unit))
        .count()
}

async fn run_and_close(launcher: SystemdShellLauncher) -> Result<ShellSpec, Box<dyn Error>> {
    let specs = Arc::new(Mutex::new(Vec::new()));
    let recording = Recording {
        inner: launcher,
        specs: Arc::clone(&specs),
    };
    let service = ShellService::new(Arc::new(recording), Arc::new(FixedSites(site())));
    let (relay, relay_rx) = mpsc::channel(8);
    let (out_tx, mut out) = mpsc::channel(64);
    let (_stop, stop_rx) = watch::channel(false);
    let session =
        tokio::spawn(async move { service.serve_session(relay_rx, out_tx, stop_rx).await });
    relay.send(Ok(start_frame())).await?;
    relay.send(Ok(data(b"hello-shell\n"))).await?;
    read_until(&mut out, "hello-shell").await?;
    relay
        .send(Ok(ShellRelayFrame {
            frame: Some(RelayFrame::Close(ShellEnded::default())),
        }))
        .await?;
    let end = next_ended(&mut out).await?;
    assert_eq!(end.reason, i32::from(ShellEndReason::ClientClosed));
    assert!(tokio::time::timeout(WIDE, session).await??);
    let spec = specs
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .first()
        .cloned()
        .ok_or("no launch recorded")?;
    Ok(spec)
}

#[tokio::test]
async fn a_unit_stop_retries_until_the_unit_is_loaded_and_gives_up_with_a_bound() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ctl = FakeCtl::new(dir.path())?;
    fs::write(dir.path().join("killfail"), "2")?;
    let spec = run_and_close(ctl.launcher().with_stop_retry(5, Duration::from_millis(20))).await?;
    let unit = spec.unit();
    let calls = ctl.calls();
    assert_eq!(count_calls(&calls, "kill ", &unit), 3, "{calls:?}");
    assert_eq!(count_calls(&calls, "stop ", &unit), 1, "{calls:?}");

    let dir = tempfile::tempdir()?;
    let ctl = FakeCtl::new(dir.path())?;
    fs::write(dir.path().join("killfail"), "1000")?;
    let spec = run_and_close(ctl.launcher().with_stop_retry(3, Duration::from_millis(20))).await?;
    let unit = spec.unit();
    let calls = ctl.calls();
    assert_eq!(count_calls(&calls, "kill ", &unit), 3, "{calls:?}");
    assert_eq!(count_calls(&calls, "stop ", &unit), 0, "{calls:?}");
    Ok(())
}

#[test]
fn startup_sweeps_only_well_formed_stale_shell_units() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ctl = FakeCtl::new(dir.path())?;
    fs::write(
        dir.path().join("list"),
        "fleet-shell@abc123.service loaded active running Fleet shell\n\
         fleet-shell@zz9.service loaded failed failed Fleet shell\n\
         fleet-shell@.service loaded active running x\n\
         fleet-shell@UP.service loaded active running x\n\
         fleet-shell@a-b.service loaded active running x\n\
         fleet-shell@../x.service loaded active running x\n\
         fleet-shell@abc.service.evil loaded active running x\n\
         fleet-agent@abc.service loaded active running x\n",
    )?;
    ctl.launcher().sweep_stale();
    let calls = ctl.calls();
    for unit in ["fleet-shell@abc123.service", "fleet-shell@zz9.service"] {
        assert_eq!(count_calls(&calls, "stop ", unit), 1, "{unit} {calls:?}");
        assert_eq!(count_calls(&calls, "kill ", unit), 1, "{unit} {calls:?}");
    }
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("stop ")).count(),
        2,
        "{calls:?}"
    );
    Ok(())
}

#[test]
fn a_job_never_seen_active_counts_as_live_until_seen_active_once_plus_a_grace() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ctl = FakeCtl::new(dir.path())?;
    let state = |id: &str, value: &str| {
        fs::write(
            dir.path().join(format!("state.fleet-agent@{id}.service")),
            value,
        )
    };
    let live = SystemdJobLiveness::new(&ctl.systemctl);
    assert!(live.is_live("jobone"), "inactive from the start");
    assert!(live.is_live("jobone"), "still inside the grace");
    state("jobone", "active")?;
    assert!(live.is_live("jobone"));
    state("jobone", "inactive")?;
    assert!(!live.is_live("jobone"), "inactive after it was active");

    let expired = SystemdJobLiveness::new(&ctl.systemctl).with_grace(Duration::ZERO);
    assert!(
        !expired.is_live("jobtwo"),
        "never active and the grace is over"
    );
    let missing = SystemdJobLiveness::new(dir.path().join("no-such-systemctl"));
    assert!(missing.is_live("jobone"), "a failed call counts as live");
    Ok(())
}

struct Scripted {
    calls: mpsc::UnboundedSender<()>,
    hold: bool,
}

#[tonic::async_trait]
impl FleetBoxShell for Scripted {
    type OpenShellStream = BoxStream<ShellServerFrame>;
    type ServeShellStream = BoxStream<ShellRelayFrame>;

    async fn open_shell(
        &self,
        _request: Request<Streaming<ShellClientFrame>>,
    ) -> Result<Response<Self::OpenShellStream>, Status> {
        Err(Status::unimplemented("not served"))
    }

    async fn list_shell_targets(
        &self,
        _request: Request<ListShellTargetsRequest>,
    ) -> Result<Response<ListShellTargetsReply>, Status> {
        Err(Status::unimplemented("not served"))
    }

    async fn serve_shell(
        &self,
        request: Request<Streaming<ShellBoxFrame>>,
    ) -> Result<Response<Self::ServeShellStream>, Status> {
        let _ = self.calls.send(());
        let mut inbound = request.into_inner();
        let hold = self.hold;
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            let _ = inbound.message().await;
            let _ = tx.send(Ok(start_frame())).await;
            while let Ok(Some(frame)) = inbound.message().await {
                if matches!(frame.frame, Some(BoxFrame::Ended(_))) {
                    break;
                }
            }
            if hold {
                std::future::pending::<()>().await;
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

async fn serve_scripted(
    hold: bool,
) -> Result<
    (
        tonic::transport::Channel,
        mpsc::UnboundedReceiver<()>,
        tokio::task::JoinHandle<()>,
    ),
    Box<dyn Error>,
> {
    let (calls, seen) = mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(FleetBoxShellServer::new(Scripted { calls, hold }))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await;
    });
    let channel = tonic::transport::Endpoint::from_shared(url)?
        .connect()
        .await?;
    Ok((channel, seen, server))
}

#[tokio::test]
async fn a_pass_that_started_a_shell_reopens_at_once_instead_of_backing_off() -> TestResult {
    let (channel, mut seen, server) = serve_scripted(false).await?;
    let launcher = LocalLauncher::new("/bin/sh", vec!["-c".to_owned(), "exit 0".to_owned()]);
    let service = ShellService::new(Arc::new(launcher), Arc::new(FixedSites(site())))
        .with_reconnect(Duration::from_secs(20), Duration::from_secs(20));
    let (stop, stop_rx) = watch::channel(false);
    let offer = tokio::spawn(async move {
        service
            .run(channel, Token::new("shell-test-token"), stop_rx)
            .await;
    });
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(10), seen.recv())
            .await?
            .ok_or("server closed")?;
    }
    let _ = stop.send(true);
    tokio::time::timeout(WIDE, offer).await??;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn shutdown_skips_the_end_drain() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (channel, mut seen, server) = serve_scripted(true).await?;
    let pid_file = dir.path().join("pid");
    let script = format!("echo $$ > {}; exec cat", pid_file.display());
    let launcher = LocalLauncher::new("/bin/sh", vec!["-c".to_owned(), script]);
    let service = ShellService::new(Arc::new(launcher), Arc::new(FixedSites(site())))
        .with_end_drain(Duration::from_secs(25));
    let (stop, stop_rx) = watch::channel(false);
    let offer = tokio::spawn(async move {
        service
            .run(channel, Token::new("shell-test-token"), stop_rx)
            .await;
    });
    seen.recv().await.ok_or("server closed")?;
    pid_of(&pid_file).await?;
    let _ = stop.send(true);
    tokio::time::timeout(Duration::from_secs(10), offer).await??;
    server.abort();
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs root, systemd and an account named user; run with --run-ignored only"]
async fn real_unit_runs_as_user() -> TestResult {
    let expected = std::process::Command::new("id")
        .args(["-u", "user"])
        .output()?;
    let expected = String::from_utf8(expected.stdout)?.trim().to_owned();
    assert!(!expected.is_empty() && expected != "0");
    let dir = tempfile::tempdir()?;
    let jobs = dir.path().join("jobs");
    let sites = BoxSites::new(jobs);
    let launcher = SystemdShellLauncher::new("/usr/bin/systemd-run", "/usr/bin/systemctl");
    let service = ShellService::new(Arc::new(launcher), Arc::new(sites));
    let (relay, relay_rx) = mpsc::channel(8);
    let (out_tx, mut out) = mpsc::channel(64);
    let (_stop, stop_rx) = watch::channel(false);
    let session =
        tokio::spawn(async move { service.serve_session(relay_rx, out_tx, stop_rx).await });
    assert!(matches!(next_frame(&mut out).await?, BoxFrame::Ready(_)));
    relay.send(Ok(start_frame())).await?;
    relay.send(Ok(data(b"echo uid=$(id -u)=end\n"))).await?;
    read_until(&mut out, &format!("uid={expected}=end")).await?;
    relay.send(Ok(data(b"exit\n"))).await?;
    assert!(tokio::time::timeout(WIDE, session).await??);
    Ok(())
}

const TOKEN_CANARY: &str = "sk-ant-oat01-canary_pty_0123456789";

struct TokenRun {
    after_marker: String,
    ended: ShellEnded,
}

async fn run_token_script(home: &Path, line: &[u8]) -> Result<TokenRun, Box<dyn Error>> {
    let launcher = LocalLauncher::new(
        "/bin/sh",
        vec![
            "-c".to_owned(),
            TOKEN_SCRIPT.to_owned(),
            "sh".to_owned(),
            "work".to_owned(),
        ],
    )
    .with_env("HOME", home.display().to_string())
    .with_env("PATH", "/usr/bin:/bin");
    let service = ShellService::new(Arc::new(launcher), Arc::new(FixedSites(site())));
    let (relay, relay_rx) = mpsc::channel(8);
    let (out_tx, mut out) = mpsc::channel(64);
    let (_stop, stop_rx) = watch::channel(false);
    let session =
        tokio::spawn(async move { service.serve_session(relay_rx, out_tx, stop_rx).await });
    assert!(matches!(next_frame(&mut out).await?, BoxFrame::Ready(_)));
    relay.send(Ok(start_frame())).await?;
    let mut seen = Vec::new();
    let marker = fleet_core::login::LOGIN_TOKEN_READY;
    let at = loop {
        match next_frame(&mut out).await? {
            BoxFrame::Data(bytes) => {
                seen.extend_from_slice(&bytes);
                if let Some(at) = String::from_utf8_lossy(&seen).find(marker) {
                    break at + marker.len();
                }
            }
            BoxFrame::Ready(_) => {}
            BoxFrame::Ended(_) => return Err("ended before the marker".into()),
        }
    };
    let mut after = seen.split_off(at.min(seen.len()));
    relay.send(Ok(data(line))).await?;
    let ended = loop {
        match next_frame(&mut out).await? {
            BoxFrame::Data(bytes) => after.extend_from_slice(&bytes),
            BoxFrame::Ended(end) => break end,
            BoxFrame::Ready(_) => {}
        }
    };
    tokio::time::timeout(WIDE, session).await??;
    Ok(TokenRun {
        after_marker: String::from_utf8_lossy(&after).into_owned(),
        ended,
    })
}

#[tokio::test]
async fn the_token_script_stores_the_line_unechoed_with_group_modes() -> TestResult {
    let home = tempfile::tempdir()?;
    let line = format!("{TOKEN_CANARY}\n");
    let run = run_token_script(home.path(), line.as_bytes()).await?;
    assert!(
        !run.after_marker.contains(TOKEN_CANARY),
        "{:?}",
        run.after_marker
    );
    assert_eq!(run.ended.reason, i32::from(ShellEndReason::Exited));
    let dir = home.path().join(".claude-logins/work");
    let file = dir.join("oauth-token");
    assert_eq!(fs::read_to_string(&file)?.trim_end(), TOKEN_CANARY);
    assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o7777, 0o660);
    assert_eq!(fs::metadata(&dir)?.permissions().mode() & 0o7777, 0o2770);
    Ok(())
}

#[tokio::test]
async fn an_empty_line_stores_nothing() -> TestResult {
    let home = tempfile::tempdir()?;
    run_token_script(home.path(), b"\n").await?;
    assert!(!home.path().join(".claude-logins/work/oauth-token").exists());
    Ok(())
}

fn token_target(login: &str) -> Target {
    Target::LoginToken(ShellLoginToken {
        login: login.to_owned(),
    })
}

#[test]
fn fanout_targets_resolve_for_a_valid_name_and_are_refused_for_any_other() -> TestResult {
    let dir = tempfile::tempdir()?;
    let passwd = dir.path().join("passwd");
    fs::write(&passwd, "user:x:1001:1001:g:/home/user:/bin/bash\n")?;
    let sites = BoxSites::new(dir.path().join("jobs")).with_passwd(&passwd);
    let derive = |login: &str| {
        Target::LoginDerive(fleet_proto::v1::ShellLoginDerive {
            login: login.to_owned(),
        })
    };
    let install = |login: &str| {
        Target::LoginInstall(fleet_proto::v1::ShellLoginInstall {
            login: login.to_owned(),
        })
    };
    let name = fleet_core::login::LoginName::new("work")?;
    assert_eq!(
        sites.resolve(&derive("work")).map(|site| site.entry),
        Some(ShellEntry::DeriveCredential(name.clone()))
    );
    assert_eq!(
        sites.resolve(&install("work")).map(|site| site.entry),
        Some(ShellEntry::InstallCredential(name))
    );
    assert_eq!(sites.resolve(&derive("../x")), None);
    assert_eq!(sites.resolve(&install("a b")), None);
    Ok(())
}

#[test]
fn the_fanout_units_run_their_fixed_script_with_the_name_as_a_separate_argument() -> TestResult {
    let launcher = SystemdShellLauncher::new("/usr/bin/systemd-run", "/usr/bin/systemctl");
    let login = fleet_core::login::LoginName::new("work")?;
    for (entry, script) in [
        (ShellEntry::DeriveCredential(login.clone()), DERIVE_SCRIPT),
        (ShellEntry::InstallCredential(login.clone()), INSTALL_SCRIPT),
        (ShellEntry::RemoveLogin(login), REMOVE_SCRIPT),
    ] {
        let spec = ShellSpec {
            session: "abc123".to_owned(),
            site: ShellSite { entry, ..site() },
            cols: 80,
            rows: 24,
        };
        let argv = launcher.argv(&spec);
        let tail = &argv[argv.len() - 5..];
        assert_eq!(tail, ["/bin/sh", "-c", script, "sh", "work"]);
        assert!(!script.contains('%'));
        assert!(!script.contains("${"));
        assert!(!script.contains("$$"));
    }
    assert!(INSTALL_SCRIPT.contains(LOGIN_INSTALL_READY));
    let cap = fleet_core::DERIVED_CREDENTIAL_MAX;
    assert!(DERIVE_SCRIPT.contains(&format!("-lt {cap}")));
    assert!(INSTALL_SCRIPT.contains(&format!("-lt {cap}")));
    Ok(())
}

const ACCESS_CANARY: &str = "sk-ant-oat01-canary_access_0123456789";
const REFRESH_CANARY: &str = "sk-ant-ort01-canary_refresh_0123456789";
const EXPIRES_MS: u64 = 1_900_000_000_123;

struct FakeBox {
    home: tempfile::TempDir,
    bin: tempfile::TempDir,
}

impl FakeBox {
    fn new(credentials: &str) -> Result<Self, Box<dyn Error>> {
        let home = tempfile::tempdir()?;
        let bin = tempfile::tempdir()?;
        let claude = bin.path().join("claude");
        fs::write(&claude, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))?;
        let dir = home.path().join(".claude-logins/work");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(".credentials.json"), credentials)?;
        Ok(Self { home, bin })
    }

    fn dir(&self) -> PathBuf {
        self.home.path().join(".claude-logins/work")
    }

    fn launcher(&self, script: &str) -> LocalLauncher {
        let path = format!("{}:/usr/bin:/bin:/usr/local/bin", self.bin.path().display());
        LocalLauncher::new(
            "/bin/sh",
            vec![
                "-c".to_owned(),
                script.to_owned(),
                "sh".to_owned(),
                "work".to_owned(),
            ],
        )
        .with_env("HOME", self.home.path().display().to_string())
        .with_env("PATH", path)
    }
}

fn full_credentials() -> String {
    format!(
        r#"{{"claudeAiOauth":{{"accessToken":"{ACCESS_CANARY}","refreshToken":"{REFRESH_CANARY}","expiresAt":{EXPIRES_MS},"scopes":["user:inference"],"subscriptionType":"max"}}}}"#
    )
}

async fn open_session(
    launcher: LocalLauncher,
) -> Result<
    (
        Relay,
        mpsc::Receiver<ShellBoxFrame>,
        tokio::task::JoinHandle<bool>,
        watch::Sender<bool>,
    ),
    Box<dyn Error>,
> {
    let service = ShellService::new(Arc::new(launcher), Arc::new(FixedSites(site())));
    let (relay, relay_rx) = mpsc::channel(8);
    let (out_tx, mut out) = mpsc::channel(64);
    let (stop, stop_rx) = watch::channel(false);
    let session =
        tokio::spawn(async move { service.serve_session(relay_rx, out_tx, stop_rx).await });
    assert!(matches!(next_frame(&mut out).await?, BoxFrame::Ready(_)));
    relay.send(Ok(start_frame())).await?;
    Ok((relay, out, session, stop))
}

async fn run_derive(fake: &FakeBox) -> Result<(String, ShellEnded), Box<dyn Error>> {
    let (_relay, mut out, session, _stop) = open_session(fake.launcher(DERIVE_SCRIPT)).await?;
    let mut seen = Vec::new();
    let ended = loop {
        match next_frame(&mut out).await? {
            BoxFrame::Data(bytes) => seen.extend_from_slice(&bytes),
            BoxFrame::Ended(end) => break end,
            BoxFrame::Ready(_) => {}
        }
    };
    tokio::time::timeout(WIDE, session).await??;
    Ok((String::from_utf8_lossy(&seen).into_owned(), ended))
}

async fn run_install(fake: &FakeBox, line: &[u8]) -> Result<ShellEnded, Box<dyn Error>> {
    let (relay, mut out, session, _stop) = open_session(fake.launcher(INSTALL_SCRIPT)).await?;
    let mut seen = Vec::new();
    loop {
        match next_frame(&mut out).await? {
            BoxFrame::Data(bytes) => {
                seen.extend_from_slice(&bytes);
                if String::from_utf8_lossy(&seen).contains(LOGIN_INSTALL_READY) {
                    break;
                }
            }
            BoxFrame::Ready(_) => {}
            BoxFrame::Ended(end) => return Ok(end),
        }
    }
    for chunk in line.chunks(1024) {
        relay.send(Ok(data(chunk))).await?;
    }
    let ended = loop {
        match next_frame(&mut out).await? {
            BoxFrame::Ended(end) => break end,
            BoxFrame::Data(_) | BoxFrame::Ready(_) => {}
        }
    };
    tokio::time::timeout(WIDE, session).await??;
    Ok(ended)
}

fn frame_of(shown: &str) -> Result<String, Box<dyn Error>> {
    let line = shown
        .lines()
        .find(|line| line.starts_with('{'))
        .ok_or("no frame printed")?;
    Ok(line.to_owned())
}

fn exited_clean(end: &ShellEnded) -> bool {
    end.reason == i32::from(ShellEndReason::Exited) && end.exit_code == Some(0)
}

#[tokio::test]
async fn derive_then_install_moves_an_access_token_only_credential_between_boxes() -> TestResult {
    let login = FakeBox::new(&full_credentials())?;
    let (shown, ended) = run_derive(&login).await?;
    assert!(exited_clean(&ended), "{ended:?}");
    assert_eq!(shown.lines().count(), 1, "{shown:?}");
    let frame = frame_of(&shown)?;
    assert!(!frame.contains(REFRESH_CANARY));
    assert!(!frame.contains("refreshToken"));
    assert!(frame.contains(ACCESS_CANARY));
    assert!(!shown.contains('\r'));
    assert!(frame.len() < fleet_core::DERIVED_CREDENTIAL_MAX);

    let owner = FakeBox::new("{}")?;
    fs::remove_file(owner.dir().join(".credentials.json"))?;
    let ended = run_install(&owner, format!("{frame}\n").as_bytes()).await?;
    assert!(exited_clean(&ended), "{ended:?}");
    let installed = fs::read_to_string(owner.dir().join(".credentials.json"))?;
    let parsed: serde_json::Value = serde_json::from_str(&installed)?;
    let oauth = parsed
        .get("claudeAiOauth")
        .and_then(serde_json::Value::as_object)
        .ok_or("no claudeAiOauth")?;
    let mut keys: Vec<&str> = oauth.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["accessToken", "expiresAt", "scopes", "subscriptionType"]
    );
    assert!(!installed.contains(REFRESH_CANARY));
    assert_eq!(
        fs::metadata(owner.dir().join(".credentials.json"))?
            .permissions()
            .mode()
            & 0o7777,
        0o660
    );
    let sidecar = owner.dir().join(fleetd::shell::FANOUT_EXPIRES_FILE);
    assert_eq!(
        fs::read_to_string(&sidecar)?.trim_end(),
        EXPIRES_MS.to_string()
    );
    assert_eq!(fs::metadata(&sidecar)?.permissions().mode() & 0o7777, 0o660);
    assert_eq!(fleetd::login::fanout_expiry(&owner.dir()), Some(EXPIRES_MS));
    Ok(())
}

#[tokio::test]
async fn derive_drops_a_refresh_token_present_in_the_login_file() -> TestResult {
    let login = FakeBox::new(&full_credentials())?;
    let (shown, _) = run_derive(&login).await?;
    assert!(!shown.contains(REFRESH_CANARY), "{shown:?}");
    assert!(!shown.contains("refreshToken"), "{shown:?}");
    Ok(())
}

#[tokio::test]
async fn derive_refuses_a_login_with_a_stored_setup_token() -> TestResult {
    let login = FakeBox::new(&full_credentials())?;
    fs::write(login.dir().join("oauth-token"), "x")?;
    let (shown, ended) = run_derive(&login).await?;
    assert!(!exited_clean(&ended));
    assert!(!shown.contains(ACCESS_CANARY), "{shown:?}");
    Ok(())
}

#[tokio::test]
async fn derive_refuses_a_credential_file_without_an_access_token() -> TestResult {
    let login = FakeBox::new(r#"{"claudeAiOauth":{"refreshToken":"r","expiresAt":1}}"#)?;
    let (shown, ended) = run_derive(&login).await?;
    assert!(!exited_clean(&ended));
    assert!(!shown.contains('{'), "{shown:?}");
    Ok(())
}

#[tokio::test]
async fn install_refuses_a_symlinked_login_directory() -> TestResult {
    let owner = FakeBox::new("{}")?;
    let real = owner.home.path().join("real");
    fs::rename(owner.dir(), &real)?;
    symlink(&real, owner.dir())?;
    let frame = frame_of(&run_derive(&FakeBox::new(&full_credentials())?).await?.0)?;
    let ended = run_install(&owner, format!("{frame}\n").as_bytes()).await?;
    assert!(!exited_clean(&ended));
    assert!(!real.join(fleetd::shell::FANOUT_EXPIRES_FILE).exists());
    assert!(!fs::read_to_string(real.join(".credentials.json"))?.contains(ACCESS_CANARY));
    Ok(())
}

#[tokio::test]
async fn install_refuses_a_login_with_a_stored_setup_token() -> TestResult {
    let owner = FakeBox::new("{}")?;
    fs::write(owner.dir().join("oauth-token"), "x")?;
    let frame = frame_of(&run_derive(&FakeBox::new(&full_credentials())?).await?.0)?;
    let ended = run_install(&owner, format!("{frame}\n").as_bytes()).await?;
    assert!(!exited_clean(&ended));
    assert!(
        !owner
            .dir()
            .join(fleetd::shell::FANOUT_EXPIRES_FILE)
            .exists()
    );
    assert!(!fs::read_to_string(owner.dir().join(".credentials.json"))?.contains(ACCESS_CANARY));
    Ok(())
}

#[tokio::test]
async fn install_refuses_an_oversize_frame() -> TestResult {
    let owner = FakeBox::new("{}")?;
    let pad = "a".repeat(fleet_core::DERIVED_CREDENTIAL_MAX);
    let frame = format!(
        r#"{{"claudeAiOauth":{{"accessToken":"{pad}","expiresAt":{EXPIRES_MS},"scopes":[],"subscriptionType":"max"}}}}"#
    );
    let ended = run_install(&owner, format!("{frame}\n").as_bytes()).await?;
    assert!(!exited_clean(&ended));
    assert!(
        !owner
            .dir()
            .join(fleetd::shell::FANOUT_EXPIRES_FILE)
            .exists()
    );
    assert_eq!(
        fs::read_to_string(owner.dir().join(".credentials.json"))?,
        "{}"
    );
    Ok(())
}

#[tokio::test]
async fn install_refuses_a_frame_that_still_carries_a_refresh_token() -> TestResult {
    let owner = FakeBox::new("{}")?;
    let frame = full_credentials();
    let ended = run_install(&owner, format!("{frame}\n").as_bytes()).await?;
    assert!(!exited_clean(&ended));
    assert!(
        !owner
            .dir()
            .join(fleetd::shell::FANOUT_EXPIRES_FILE)
            .exists()
    );
    assert_eq!(
        fs::read_to_string(owner.dir().join(".credentials.json"))?,
        "{}"
    );
    Ok(())
}

#[test]
fn a_login_token_target_resolves_for_a_valid_name_and_is_refused_for_any_other() -> TestResult {
    let dir = tempfile::tempdir()?;
    let passwd = dir.path().join("passwd");
    fs::write(&passwd, "user:x:1001:1001:g:/home/user:/bin/bash\n")?;
    let sites = BoxSites::new(dir.path().join("jobs")).with_passwd(&passwd);
    let site = sites
        .resolve(&token_target("work"))
        .ok_or("valid name refused")?;
    assert_eq!(
        site.entry,
        ShellEntry::StoreToken(fleet_core::login::LoginName::new("work")?)
    );
    assert_eq!(
        (site.uid, site.workdir),
        (1001, PathBuf::from("/home/user"))
    );
    let long = "a".repeat(33);
    for bad in [
        "",
        "-x",
        "A",
        "a b",
        "a/b",
        "../x",
        "a\nb",
        "x;id",
        long.as_str(),
    ] {
        assert_eq!(sites.resolve(&token_target(bad)), None, "{bad:?}");
    }
    fs::write(&passwd, "user:x:0:0::/root:/bin/sh\n")?;
    assert_eq!(sites.resolve(&token_target("work")), None);
    Ok(())
}

#[test]
fn the_token_unit_runs_the_fixed_script_with_the_name_as_a_separate_argument() -> TestResult {
    let launcher = SystemdShellLauncher::new("/usr/bin/systemd-run", "/usr/bin/systemctl");
    let spec = ShellSpec {
        session: "abc123".to_owned(),
        site: ShellSite {
            entry: ShellEntry::StoreToken(fleet_core::login::LoginName::new("work")?),
            ..site()
        },
        cols: 80,
        rows: 24,
    };
    let argv = launcher.argv(&spec);
    let tail = &argv[argv.len() - 5..];
    assert_eq!(tail, ["/bin/sh", "-c", TOKEN_SCRIPT, "sh", "work"]);
    assert!(TOKEN_SCRIPT.contains(fleet_core::login::LOGIN_TOKEN_READY));
    assert!(!argv.iter().any(|arg| arg.contains(TOKEN_CANARY)));
    Ok(())
}

fn run_remove_script(home: &Path, name: &str) -> io::Result<std::process::ExitStatus> {
    std::process::Command::new("/bin/sh")
        .args(["-c", REMOVE_SCRIPT, "sh", name])
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .status()
}

fn login_dir(home: &Path, name: &str) -> io::Result<PathBuf> {
    let dir = home.join(".claude-logins").join(name);
    fs::create_dir_all(dir.join("sub"))?;
    fs::write(dir.join(".credentials.json"), "{}")?;
    fs::write(dir.join("sub/oauth-token"), "x")?;
    Ok(dir)
}

#[test]
fn the_remove_script_deletes_the_login_directory_and_only_that_one() -> TestResult {
    let home = tempfile::tempdir()?;
    let dir = login_dir(home.path(), "work")?;
    let other = login_dir(home.path(), "other")?;
    assert!(run_remove_script(home.path(), "work")?.success());
    assert!(!dir.exists());
    assert!(other.join(".credentials.json").exists());
    assert!(run_remove_script(home.path(), "work")?.success());
    Ok(())
}

#[test]
fn the_remove_script_refuses_a_name_that_is_not_a_plain_login_name() -> TestResult {
    let home = tempfile::tempdir()?;
    let victim = login_dir(home.path(), "work")?;
    fs::create_dir_all(home.path().join("outside"))?;
    fs::write(home.path().join("outside/keep"), "x")?;
    for name in [
        "",
        "..",
        ".",
        ".hidden",
        "../outside",
        "work/sub",
        "a/../../outside",
    ] {
        assert!(!run_remove_script(home.path(), name)?.success(), "{name:?}");
    }
    assert!(victim.join(".credentials.json").exists());
    assert!(home.path().join("outside/keep").exists());
    Ok(())
}

#[test]
fn the_remove_script_never_follows_a_symlink_out_of_the_login_directory() -> TestResult {
    let home = tempfile::tempdir()?;
    let dir = login_dir(home.path(), "work")?;
    let outside = home.path().join("outside");
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("keep"), "x")?;
    symlink(&outside, dir.join("escape"))?;
    assert!(run_remove_script(home.path(), "work")?.success());
    assert!(!dir.exists());
    assert!(outside.join("keep").exists());

    let linked = home.path().join(".claude-logins/linked");
    symlink(&outside, &linked)?;
    assert!(!run_remove_script(home.path(), "linked")?.success());
    assert!(outside.join("keep").exists());
    assert!(fs::symlink_metadata(&linked)?.file_type().is_symlink());
    Ok(())
}

#[test]
fn the_remove_script_refuses_a_directory_the_box_user_does_not_own() -> TestResult {
    let home = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    let id = bin.path().join("id");
    fs::write(&id, "#!/bin/sh\necho 4242424\n")?;
    fs::set_permissions(&id, fs::Permissions::from_mode(0o755))?;
    let dir = login_dir(home.path(), "work")?;
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", REMOVE_SCRIPT, "sh", "work"])
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", path)
        .status()?;
    assert!(!status.success());
    assert!(dir.join(".credentials.json").exists());
    assert!(run_remove_script(home.path(), "work")?.success());
    assert!(!dir.exists());
    Ok(())
}

#[test]
fn the_remove_target_resolves_for_a_valid_name_and_is_refused_for_any_other() -> TestResult {
    let dir = tempfile::tempdir()?;
    let passwd = dir.path().join("passwd");
    fs::write(&passwd, "user:x:1001:1001:g:/home/user:/bin/bash\n")?;
    let sites = BoxSites::new(dir.path().join("jobs")).with_passwd(&passwd);
    let remove = |login: &str| {
        Target::LoginRemove(fleet_proto::v1::ShellLoginRemove {
            login: login.to_owned(),
        })
    };
    let name = fleet_core::login::LoginName::new("work")?;
    assert_eq!(
        sites.resolve(&remove("work")).map(|site| site.entry),
        Some(ShellEntry::RemoveLogin(name))
    );
    assert_eq!(sites.resolve(&remove("../x")), None);
    assert_eq!(sites.resolve(&remove("")), None);
    Ok(())
}
