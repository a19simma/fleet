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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_proto::v1::fleet_box_shell_server::{FleetBoxShell, FleetBoxShellServer};
use fleet_proto::v1::shell_box_frame::Frame as BoxFrame;
use fleet_proto::v1::shell_relay_frame::Frame as RelayFrame;
use fleet_proto::v1::shell_target::Target;
use fleet_proto::v1::{
    ListShellTargetsReply, ListShellTargetsRequest, ShellBoxFrame, ShellBoxHome, ShellClientFrame,
    ShellEndReason, ShellEnded, ShellJobTarget, ShellRelayFrame, ShellServerFrame, ShellStart,
    ShellTarget,
};
use fleetd::shell::{
    BoxSites, JobLiveness, LocalLauncher, ShellLauncher, ShellProcess, ShellService, ShellSite,
    ShellSites, ShellSpec, SystemdShellLauncher,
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

struct Recording {
    inner: LocalLauncher,
    specs: Arc<Mutex<Vec<ShellSpec>>>,
}

impl ShellLauncher for Recording {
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
        uid: 4242,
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
    let pid_file = dir.join("pid");
    let script = format!("echo $$ > {}; exec cat", pid_file.display());
    let specs = Arc::new(Mutex::new(Vec::new()));
    let launcher = Recording {
        inner: LocalLauncher::new("/bin/sh", vec!["-c".to_owned(), script]),
        specs: Arc::clone(&specs),
    };
    let service = ShellService::new(Arc::new(launcher), Arc::new(FixedSites(site())));
    let (relay, relay_rx) = mpsc::channel(8);
    let (out_tx, out) = mpsc::channel(64);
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

struct Flag(Arc<AtomicBool>);

impl JobLiveness for Flag {
    fn is_live(&self, _job_id: &str) -> bool {
        self.0.load(Ordering::SeqCst)
    }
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
    let live = Arc::new(AtomicBool::new(true));
    let pid_file = dir.path().join("pid");
    let script = format!("echo $$ > {}; exec cat", pid_file.display());
    let service = ShellService::new(
        Arc::new(LocalLauncher::new("/bin/sh", vec!["-c".to_owned(), script])),
        Arc::new(FixedSites(site())),
    )
    .with_job_liveness(Arc::new(Flag(Arc::clone(&live))), Duration::from_millis(50));
    let (relay, relay_rx) = mpsc::channel(8);
    let (out_tx, mut out) = mpsc::channel(64);
    let (_stop, stop_rx) = watch::channel(false);
    let session =
        tokio::spawn(async move { service.serve_session(relay_rx, out_tx, stop_rx).await });
    relay.send(Ok(job_start_frame())).await?;
    relay.send(Ok(data(b"hello-shell\n"))).await?;
    read_until(&mut out, "hello-shell").await?;
    let pid = pid_of(&pid_file).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!session.is_finished());
    live.store(false, Ordering::SeqCst);
    let end = next_ended(&mut out).await?;
    assert_eq!(end.reason, i32::from(ShellEndReason::Exited));
    assert_eq!(end.exit_code, None);
    assert!(tokio::time::timeout(WIDE, session).await??);
    assert_gone(pid).await?;
    assert_silent_end(&mut out).await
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
        (resolved.uid, resolved.workdir),
        (1001, PathBuf::from("/home/user"))
    );
    fs::write(&passwd, "user:x:0:0::/root:/bin/sh\n")?;
    assert_eq!(sites.resolve(&home), None);
    fs::write(&passwd, "other:x:1001:1001::/home/other:/bin/sh\n")?;
    assert_eq!(sites.resolve(&home), None);
    for id in [
        "",
        "..",
        "../x",
        ".hidden",
        "a/b",
        "a\0b",
        "a b",
        &"x".repeat(65),
    ] {
        let job = Target::Job(ShellJobTarget {
            job_id: id.to_owned(),
        });
        assert_eq!(sites.resolve(&job), None, "{id:?}");
    }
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
