//! The job spec handoff between the launcher and `fleetd agent-exec`.
//!
//! The launcher writes `spec.json` into the job's run directory. The unit runs
//! `fleetd agent-exec <id>` as the job uid, which reads that file, changes into the working
//! directory and runs the agent as a child, next to the egress [`Forwarder`] that carries the
//! agent's proxy traffic to the Job socket. The environment comes from the unit's
//! `EnvironmentFile`, so the spec file never holds it.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use fleet_core::tools::ToolName;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{Instant, sleep_until, timeout};

use crate::jobsock::{ServiceName, connect, socket_path};
use crate::runner::AgentSpec;
use crate::tools::{MisePins, verify_mise, verify_mise_unpinned};
use crate::workspace::validate_job_id;

/// File name of the spec inside a job's run directory.
pub const SPEC_FILE: &str = "spec.json";

const PROXY_URL_ENV: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"];
const PROXY_CLEARED_ENV: [&str; 4] = ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"];
const NODE_PROXY_ENV: &str = "NODE_USE_ENV_PROXY";
const MAX_SPEC_BYTES: u64 = 1024 * 1024;
const SPEC_MODE: u32 = 0o600;
const SPEC_SHARED_MODE: u32 = 0o640;

#[derive(Debug, Serialize, Deserialize)]
struct SpecFile {
    id: String,
    argv: Vec<String>,
    cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    telemetry_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_netns: Option<(u64, u64)>,
}

/// Why `agent-exec` could not start the agent. No variant carries an argument or an
/// environment value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentExecError {
    /// The job id is not `[A-Za-z0-9_]{1,64}`.
    InvalidId,
    /// The spec file is missing or unreadable.
    MissingSpec,
    /// The spec file is too large or is not a valid spec.
    MalformedSpec,
    /// The spec names a different job than the argument.
    IdMismatch,
    /// The spec holds no program.
    EmptyArgv,
    /// The program could not be executed in the working directory.
    Exec(io::ErrorKind),
    /// The egress forwarder could not listen on the loopback.
    Listen(io::ErrorKind),
}

impl fmt::Display for AgentExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId => f.write_str("job id is not valid"),
            Self::MissingSpec => f.write_str("job spec is missing or unreadable"),
            Self::MalformedSpec => f.write_str("job spec is malformed or too large"),
            Self::IdMismatch => f.write_str("job spec belongs to a different job"),
            Self::EmptyArgv => f.write_str("job spec has an empty command line"),
            Self::Exec(kind) => write!(f, "agent could not be executed: {kind}"),
            Self::Listen(kind) => write!(f, "egress forwarder could not listen: {kind}"),
        }
    }
}

impl std::error::Error for AgentExecError {}

/// Writes the spec for job `id` to `path` with mode 0600, or 0640 and group `gid` when it is
/// set. Never writes the environment.
///
/// # Errors
///
/// Fails when `path` exists, an argument is not UTF-8, or the file cannot be written. A
/// partial file is removed.
pub fn write_spec(path: &Path, id: &str, spec: &AgentSpec, gid: Option<u32>) -> io::Result<()> {
    write_spec_telemetry(path, id, spec, gid, None)
}

/// Like [`write_spec`], with an optional telemetry port.
///
/// With `telemetry_port` set, `agent-exec` listens on `127.0.0.1:<port>` in the unit's
/// namespace and relays to the receiver socket in the job directory. fleetd chooses the port
/// and puts the same one in the agent's OTLP endpoint. The spec also carries the network
/// namespace identity of fleetd, which `agent-exec` takes as the host one: the unit hides
/// `/proc/1` from the job uid, so it cannot read the init namespace itself. See [`host_netns`].
///
/// # Errors
///
/// Fails as [`write_spec`] does.
pub fn write_spec_telemetry(
    path: &Path,
    id: &str,
    spec: &AgentSpec,
    gid: Option<u32>,
    telemetry_port: Option<NonZeroU16>,
) -> io::Result<()> {
    let argv = spec
        .argv
        .iter()
        .map(|arg| arg.to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let body = serde_json::to_vec(&SpecFile {
        id: id.to_owned(),
        argv,
        cwd: spec.cwd.clone(),
        telemetry_port: telemetry_port.map(NonZeroU16::get),
        host_netns: telemetry_port
            .and_then(|_| host_netns(netns_identity(NET_NS_SELF), netns_identity(NET_NS_INIT))),
    })
    .map_err(io::Error::other)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(SPEC_MODE)
        .open(path)?;
    let written = file.write_all(&body).and_then(|()| {
        gid.map_or(Ok(()), |gid| {
            std::os::unix::fs::chown(path, None, Some(gid))?;
            fs::set_permissions(path, fs::Permissions::from_mode(SPEC_SHARED_MODE))
        })
    });
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

fn read_spec(path: &Path) -> Result<SpecFile, AgentExecError> {
    let mut body = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_SPEC_BYTES + 1).read_to_end(&mut body))
        .map_err(|_| AgentExecError::MissingSpec)?;
    if u64::try_from(body.len()).map_or(true, |len| len > MAX_SPEC_BYTES) {
        return Err(AgentExecError::MalformedSpec);
    }
    let spec: SpecFile =
        serde_json::from_slice(&body).map_err(|_| AgentExecError::MalformedSpec)?;
    if spec.telemetry_port == Some(0) {
        return Err(AgentExecError::MalformedSpec);
    }
    Ok(spec)
}

/// Most connections the agent forwarder serves at once. It equals the tunnel cap the proxy
/// held before the install needed more.
pub const MAX_FORWARDED: usize = 4;

/// Most connections the install forwarder serves at once.
///
/// A tool install opens a download per toolchain component and keeps pooled connections open, so
/// a cap of four closed the fifth connection unread. It equals the proxy tunnel cap.
pub const MAX_INSTALL_FORWARDED: usize = 16;

/// Most bytes a reporting forwarder buffers while it waits for the end of the `CONNECT` line.
const MAX_HEAD_BYTES: usize = 8 * 1024;

/// Fewest reply bytes that decide whether the proxy said `200`: the length of `HTTP/1.1 200`.
const REPLY_PREFIX_BYTES: usize = 12;

/// Most distinct (kind, host) pairs one reporting forwarder remembers. Later pairs are neither
/// stored nor reported, after one [`EgressEvent::Suppressed`].
const MAX_REPORTED_HOSTS: usize = 64;

/// What a reporting [`Forwarder`] saw of a connection the proxy did not carry.
///
/// The host is a lowercase DNS name taken from the `CONNECT` line, with no port, path or
/// credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressEvent<'a> {
    /// The proxy answered the `CONNECT` for this host with something other than `200`.
    Refused(&'a str),
    /// The connection closed before the proxy answered the `CONNECT` for this host.
    Dropped(&'a str),
    /// The forwarder held its connection cap and closed a connection unread.
    AtCap,
    /// The host budget is spent, so further hosts go unreported.
    Suppressed,
}

/// Receives an [`EgressEvent`] once per host and forwarder.
pub type EgressReport = Arc<dyn Fn(EgressEvent<'_>) + Send + Sync>;

struct Reporter {
    seen: Mutex<HashSet<(bool, String)>>,
    at_cap: AtomicBool,
    suppressed: AtomicBool,
    sink: EgressReport,
}

impl Reporter {
    fn note(&self, event: EgressEvent<'_>) {
        let (refused, host) = match event {
            EgressEvent::Refused(host) => (true, host),
            EgressEvent::Dropped(host) => (false, host),
            EgressEvent::AtCap => {
                if !self.at_cap.swap(true, Ordering::Relaxed) {
                    (self.sink)(event);
                }
                return;
            }
            EgressEvent::Suppressed => return,
        };
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.len() >= MAX_REPORTED_HOSTS {
            drop(seen);
            if !self.suppressed.swap(true, Ordering::Relaxed) {
                (self.sink)(EgressEvent::Suppressed);
            }
            return;
        }
        if !seen.insert((refused, host.to_owned())) {
            return;
        }
        drop(seen);
        (self.sink)(event);
    }
}

struct Watch<'a> {
    reporter: &'a Reporter,
    host: String,
    reply: Vec<u8>,
    armed: bool,
}

impl<'a> Watch<'a> {
    const fn new(reporter: &'a Reporter, host: String) -> Self {
        Self {
            reporter,
            host,
            reply: Vec::new(),
            armed: true,
        }
    }

    fn first_reply(&mut self, bytes: &[u8]) {
        if !self.armed {
            return;
        }
        let room = REPLY_PREFIX_BYTES.saturating_sub(self.reply.len());
        self.reply
            .extend_from_slice(bytes.get(..room.min(bytes.len())).unwrap_or_default());
        if self.reply.len() < REPLY_PREFIX_BYTES {
            return;
        }
        self.armed = false;
        if !(self.reply.starts_with(b"HTTP/1.1 200") || self.reply.starts_with(b"HTTP/1.0 200")) {
            self.reporter.note(EgressEvent::Refused(&self.host));
        }
    }
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.reporter.note(EgressEvent::Dropped(&self.host));
        }
    }
}

fn connect_host(head: &[u8]) -> Option<String> {
    let line = head.split(|byte| matches!(byte, b'\r' | b'\n')).next()?;
    let mut words = std::str::from_utf8(line).ok()?.split(' ');
    if words.next()? != "CONNECT" {
        return None;
    }
    let authority = words.next()?;
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
        .to_ascii_lowercase();
    let plain = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    plain.then_some(host)
}

/// Idle time after which the forwarder closes a connection.
pub const FORWARD_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Bounds of the in-namespace forwarder.
#[derive(Debug, Clone, Copy)]
pub struct ForwardLimits {
    /// Most concurrent connections. Further ones are closed unread.
    pub max_connections: usize,
    /// Longest time without a byte in either direction.
    pub idle_timeout: Duration,
    /// Most bytes one connection may carry, both directions together. `None` is unbounded.
    pub max_bytes: Option<u64>,
}

impl Default for ForwardLimits {
    fn default() -> Self {
        Self {
            max_connections: MAX_FORWARDED,
            idle_timeout: FORWARD_IDLE_TIMEOUT,
            max_bytes: None,
        }
    }
}

/// Most connections the telemetry forwarder serves at once.
pub const MAX_TELEMETRY_CONNECTIONS: usize = 4;

/// Idle time after which the telemetry forwarder closes a connection.
pub const TELEMETRY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Most bytes one telemetry connection carries, both directions together.
pub const MAX_TELEMETRY_CONNECTION_BYTES: u64 = 16 * 1024 * 1024;

impl ForwardLimits {
    /// The bounds of the install forwarder: [`MAX_INSTALL_FORWARDED`] connections.
    #[must_use]
    pub const fn install() -> Self {
        Self {
            max_connections: MAX_INSTALL_FORWARDED,
            idle_timeout: FORWARD_IDLE_TIMEOUT,
            max_bytes: None,
        }
    }

    /// The bounds of the telemetry forwarder.
    #[must_use]
    pub const fn telemetry() -> Self {
        Self {
            max_connections: MAX_TELEMETRY_CONNECTIONS,
            idle_timeout: TELEMETRY_IDLE_TIMEOUT,
            max_bytes: Some(MAX_TELEMETRY_CONNECTION_BYTES),
        }
    }
}

/// The address the telemetry forwarder binds: IPv4 loopback only, on `port`.
#[must_use]
pub const fn telemetry_addr(port: u16) -> SocketAddr {
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port)
}

const COPY_CHUNK: usize = 16 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(10);

/// The loopback listener that relays to the Job socket.
///
/// It dials only the socket path it was given at start, never one read from the environment,
/// and selects only [`ServiceName::EgressProxy`]. It runs on its own thread, so it dies with
/// the process. Dropping it stops the accept loop and closes every open connection. The proxy
/// URL it serves is plain `http` with no authentication, as designed: the unit's network
/// namespace is the boundary.
#[derive(Debug)]
pub struct Forwarder {
    port: u16,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

enum Target {
    Handshake { uid: u32 },
    Raw,
}

struct Dial {
    socket: PathBuf,
    target: Target,
    idle: Duration,
    max_bytes: Option<u64>,
    report: Option<Reporter>,
}

impl Forwarder {
    /// Binds an ephemeral port on 127.0.0.1.
    ///
    /// # Errors
    ///
    /// Fails when the bind fails.
    pub fn start(socket: PathBuf, uid: u32, limits: ForwardLimits) -> io::Result<Self> {
        Self::start_on(SocketAddr::from(([127, 0, 0, 1], 0)), socket, uid, limits)
    }

    /// Binds `addr` and relays raw bytes to the plain unix socket at `socket`, with no Job
    /// socket handshake. The telemetry receiver speaks HTTP on that socket itself. `addr` must
    /// be a loopback address. The socket path is dialled afresh for every connection, so the
    /// directory holding it must not be writable by the agent: a peer that can swap the socket
    /// redirects later connections.
    ///
    /// # Errors
    ///
    /// Fails when `addr` is not a loopback address or the bind fails.
    pub fn start_raw(addr: SocketAddr, socket: PathBuf, limits: ForwardLimits) -> io::Result<Self> {
        if !addr.ip().is_loopback() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Self::spawn(addr, socket, Target::Raw, limits, None)
    }

    /// Binds `addr`.
    ///
    /// # Errors
    ///
    /// Fails when the bind fails.
    pub fn start_on(
        addr: SocketAddr,
        socket: PathBuf,
        uid: u32,
        limits: ForwardLimits,
    ) -> io::Result<Self> {
        Self::spawn(addr, socket, Target::Handshake { uid }, limits, None)
    }

    /// Binds `addr` like [`Forwarder::start_on`] and reads the `CONNECT` line of each connection
    /// to name the host in `report`: once per host when the proxy refuses it or the connection
    /// closes before the proxy answers, and once when the connection cap closes one unread.
    ///
    /// # Errors
    ///
    /// Fails when the bind fails.
    pub fn start_on_reporting(
        addr: SocketAddr,
        socket: PathBuf,
        uid: u32,
        limits: ForwardLimits,
        report: EgressReport,
    ) -> io::Result<Self> {
        Self::spawn(
            addr,
            socket,
            Target::Handshake { uid },
            limits,
            Some(report),
        )
    }

    fn spawn(
        addr: SocketAddr,
        socket: PathBuf,
        target: Target,
        limits: ForwardLimits,
        report: Option<EgressReport>,
    ) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (stop, stopped) = oneshot::channel();
        let dial = Arc::new(Dial {
            socket,
            target,
            idle: limits.idle_timeout,
            max_bytes: limits.max_bytes,
            report: report.map(|sink| Reporter {
                seen: Mutex::default(),
                at_cap: AtomicBool::new(false),
                suppressed: AtomicBool::new(false),
                sink,
            }),
        });
        let permits = Arc::new(Semaphore::new(limits.max_connections));
        let thread = std::thread::Builder::new()
            .name("egress-forwarder".to_owned())
            .spawn(move || {
                runtime.block_on(async move {
                    if let Ok(listener) = TcpListener::from_std(listener) {
                        accept_loop(listener, dial, permits, stopped).await;
                    }
                });
            })?;
        Ok(Self {
            port,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// The bound port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn accept_loop(
    listener: TcpListener,
    dial: Arc<Dial>,
    permits: Arc<Semaphore>,
    mut stopped: oneshot::Receiver<()>,
) {
    loop {
        tokio::select! {
            _ = &mut stopped => return,
            accepted = listener.accept() => match accepted {
                Ok((client, _)) => {
                    if let Ok(permit) = Arc::clone(&permits).try_acquire_owned() {
                        let dial = Arc::clone(&dial);
                        tokio::spawn(async move {
                            relay(client, &dial).await;
                            drop(permit);
                        });
                    } else {
                        if let Some(reporter) = &dial.report {
                            reporter.note(EgressEvent::AtCap);
                        }
                        drop(client);
                    }
                }
                Err(_) => tokio::time::sleep(ACCEPT_RETRY).await,
            },
        }
    }
}

async fn read_head(
    client: &mut TcpStream,
    head: &mut Vec<u8>,
    idle: Duration,
) -> Option<Option<String>> {
    let mut chunk = [0_u8; 1024];
    loop {
        let Ok(Ok(n @ 1..)) = timeout(idle, client.read(&mut chunk)).await else {
            return None;
        };
        head.extend_from_slice(chunk.get(..n)?);
        if head.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
            return Some(connect_host(head));
        }
        if head.len() >= MAX_HEAD_BYTES {
            return Some(None);
        }
    }
}

async fn relay(mut client: TcpStream, dial: &Dial) {
    let mut head = Vec::new();
    let watch = match &dial.report {
        Some(reporter) => {
            let Some(host) = read_head(&mut client, &mut head, dial.idle).await else {
                return;
            };
            host.map(|host| Watch::new(reporter, host))
        }
        None => None,
    };
    let upstream = match dial.target {
        Target::Handshake { uid } => connect(&dial.socket, ServiceName::EgressProxy, uid).await,
        Target::Raw => UnixStream::connect(&dial.socket).await,
    };
    let Ok(mut upstream) = upstream else {
        return;
    };
    if !head.is_empty() && upstream.write_all(&head).await.is_err() {
        return;
    }
    let carried = u64::try_from(head.len()).unwrap_or(u64::MAX);
    pump(
        client,
        upstream,
        dial.idle,
        (dial.max_bytes, carried),
        watch,
    )
    .await;
}

async fn pump(
    client: TcpStream,
    upstream: UnixStream,
    idle: Duration,
    (max_bytes, mut carried): (Option<u64>, u64),
    mut watch: Option<Watch<'_>>,
) {
    let (mut client_rd, mut client_wr) = client.into_split();
    let (mut up_rd, mut up_wr) = upstream.into_split();
    let mut from_client = vec![0_u8; COPY_CHUNK];
    let mut from_upstream = vec![0_u8; COPY_CHUNK];
    let mut deadline = Instant::now() + idle;
    loop {
        tokio::select! {
            () = sleep_until(deadline) => return,
            read = client_rd.read(&mut from_client) => {
                let Ok(n @ 1..) = read else { return };
                if over_cap(&mut carried, n, max_bytes) {
                    return;
                }
                let chunk = from_client.get(..n).unwrap_or_default();
                if !matches!(timeout(idle, up_wr.write_all(chunk)).await, Ok(Ok(()))) {
                    return;
                }
                deadline = Instant::now() + idle;
            }
            read = up_rd.read(&mut from_upstream) => {
                let n = read.unwrap_or(0);
                if let Some(watch) = &mut watch {
                    watch.first_reply(from_upstream.get(..n).unwrap_or_default());
                }
                if n == 0 {
                    return;
                }
                if over_cap(&mut carried, n, max_bytes) {
                    return;
                }
                let chunk = from_upstream.get(..n).unwrap_or_default();
                if !matches!(timeout(idle, client_wr.write_all(chunk)).await, Ok(Ok(()))) {
                    return;
                }
                deadline = Instant::now() + idle;
            }
        }
    }
}

fn over_cap(carried: &mut u64, n: usize, max_bytes: Option<u64>) -> bool {
    *carried = carried.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
    max_bytes.is_some_and(|cap| *carried > cap)
}

/// Points the four proxy URL variables of `command` at `proxy` and removes `NO_PROXY` and
/// `ALL_PROXY` in both cases, so no inherited value bypasses the forwarder.
pub fn apply_proxy_env(command: &mut Command, proxy: &str) {
    for name in PROXY_URL_ENV {
        command.env(name, proxy);
    }
    for name in PROXY_CLEARED_ENV {
        command.env_remove(name);
    }
}

pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

/// Runs the agent for job `id` described by `run_dir/<id>/spec.json`, run in the spec's working
/// directory, and exits this process with the agent's exit code.
///
/// Before it starts the agent it binds a [`Forwarder`] on an ephemeral 127.0.0.1 port in the
/// unit's network namespace, aimed at `run_dir/<id>/job.sock`. The agent inherits the
/// environment of the unit, except that `HTTPS_PROXY`, `HTTP_PROXY` and their lowercase forms
/// name the forwarder, `NODE_USE_ENV_PROXY` is `1`, and `NO_PROXY` and `ALL_PROXY` are removed.
/// The forwarder thread lives as long as this process, which waits for the agent, so no
/// forwarder outlives it. The unit's cgroup kill ends both when systemd stops the unit.
///
/// When the spec names a `telemetry_port` it also binds a second [`Forwarder`] on
/// `127.0.0.1:<port>` that relays raw bytes to `run_dir/<id>/otel.sock`, bounded by
/// [`ForwardLimits::telemetry`]. It binds only in a private network namespace: see
/// [`namespace_is_private`]. A refused or failed bind is logged and the job runs without it:
/// timing capture never fails a job.
///
/// Only returns on failure, with the reason.
pub fn exec_job(run_dir: &Path, id: &str) -> AgentExecError {
    if validate_job_id(id).is_err() {
        return AgentExecError::InvalidId;
    }
    let spec = match read_spec(&run_dir.join(id).join(SPEC_FILE)) {
        Ok(spec) => spec,
        Err(err) => return err,
    };
    if spec.id != id {
        return AgentExecError::IdMismatch;
    }
    let Some((program, args)) = spec.argv.split_first() else {
        return AgentExecError::EmptyArgv;
    };
    let Some(socket) = socket_path(run_dir, id) else {
        return AgentExecError::InvalidId;
    };
    let uid = fs::metadata(run_dir.join(id)).map_or(u32::MAX, |meta| meta.uid());
    let telemetry = start_telemetry(
        spec.telemetry_port,
        &run_dir.join(id).join(crate::otel::SOCKET_NAME),
        namespace_is_private(
            netns_identity(NET_NS_SELF),
            host_identity(spec.host_netns, || netns_identity(NET_NS_INIT)),
        ),
    );
    let forwarder = match Forwarder::start(socket, uid, ForwardLimits::default()) {
        Ok(forwarder) => forwarder,
        Err(err) => return AgentExecError::Listen(err.kind()),
    };
    let proxy = format!("http://127.0.0.1:{}", forwarder.port());
    let mut command = Command::new(program);
    command.args(args).current_dir(&spec.cwd);
    apply_proxy_env(&mut command, &proxy);
    command.env(NODE_PROXY_ENV, "1");
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return AgentExecError::Exec(err.kind()),
    };
    let code = child.wait().map_or(1, exit_code);
    drop(forwarder);
    drop(telemetry);
    std::process::exit(code)
}

/// Network namespace link of this process.
const NET_NS_SELF: &str = "/proc/self/ns/net";

/// Network namespace link of the init process.
const NET_NS_INIT: &str = "/proc/1/ns/net";

/// Device and inode of the namespace behind `link`, or the read error.
///
/// Off Linux there is no `/proc`, so the answer is always an error.
#[cfg(target_os = "linux")]
fn netns_identity(link: &str) -> io::Result<(u64, u64)> {
    fs::metadata(link).map(|meta| (meta.dev(), meta.ino()))
}

/// Device and inode of the namespace behind `link`, or the read error.
///
/// Off Linux there is no `/proc`, so the answer is always an error.
#[cfg(not(target_os = "linux"))]
fn netns_identity(_link: &str) -> io::Result<(u64, u64)> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The host namespace identity `agent-exec` compares against.
///
/// A value from the spec, which only fleetd can write, wins. Without one `read` runs, and its
/// error stays an error, so [`namespace_is_private`] fails closed.
fn host_identity(
    spec: Option<(u64, u64)>,
    read: impl FnOnce() -> io::Result<(u64, u64)>,
) -> io::Result<(u64, u64)> {
    spec.map_or_else(read, Ok)
}

/// The namespace identity fleetd writes into the spec as the host one.
///
/// Takes the `(dev, ino)` of fleetd and of the init process. Returns fleetd's own identity
/// when the init one is equal or unreadable, and `None` when fleetd cannot read its own or
/// the init one differs, because then fleetd is not in the host namespace and a loopback bind
/// on its behalf would land elsewhere. An unreadable init identity is the case under the
/// `fleetd` uid, which cannot read `/proc/1/ns/net`: it relies on the fleetd unit not setting
/// `PrivateNetwork`, which a test pins.
pub fn host_netns(own: io::Result<(u64, u64)>, init: io::Result<(u64, u64)>) -> Option<(u64, u64)> {
    match (own, init) {
        (Ok(own), Ok(init)) if own == init => Some(own),
        (Ok(own), Err(_)) => Some(own),
        _ => None,
    }
}

/// Whether this process runs in a network namespace other than the init one.
///
/// Takes the `(dev, ino)` of this process and of the init process. A read error on either
/// side, or equal ids, means not private: a loopback bind would land on the host, where any
/// local user could reach it as fleetd.
pub fn namespace_is_private(own: io::Result<(u64, u64)>, init: io::Result<(u64, u64)>) -> bool {
    matches!((own, init), (Ok(own), Ok(init)) if own != init)
}

/// Binds the telemetry [`Forwarder`] for `port` when `private` and a port is given.
///
/// Returns `None` and logs one fixed line when the namespace is not private. A failed bind is
/// logged by kind only. Neither fails the job.
pub fn start_telemetry(port: Option<u16>, receiver: &Path, private: bool) -> Option<Forwarder> {
    let port = port?;
    if !private {
        eprintln!("fleetd agent-exec: telemetry forwarder skipped, network namespace is shared");
        return None;
    }
    Forwarder::start_raw(
        telemetry_addr(port),
        receiver.to_path_buf(),
        ForwardLimits::telemetry(),
    )
    .inspect_err(|err| eprintln!("fleetd agent-exec: telemetry forwarder: {}", err.kind()))
    .ok()
}

/// Port of the install forwarder inside the install unit's private network namespace.
///
/// The namespace is empty, so the port cannot clash. [`crate::tools::write_tool_env`] callers
/// write the same port into `tool-env`, and the wrapper sets the same URL on the child.
pub const TOOL_PROXY_PORT: u16 = 3128;

/// Path of the bundled mise binary the install unit runs, owned by root.
pub const MISE_BINARY: &str = "/usr/local/libexec/fleet/mise";

/// Uid that must own [`MISE_BINARY`] and its directory.
pub const MISE_OWNER_UID: u32 = 0;

/// Arguments the wrapper passes to the bundled mise when the job directory holds a lockfile.
pub const TOOL_INSTALL_ARGS: [&str; 2] = ["install", "--locked"];

/// Arguments the wrapper passes when there is no lockfile. `--locked` without one fails for an
/// aqua tool such as `cargo-nextest`, and fleetd writes no lockfile.
pub const TOOL_INSTALL_ARGS_UNLOCKED: [&str; 1] = ["install"];

/// File name of the lockfile `--locked` reads, beside the per-job `mise.toml`.
pub const MISE_LOCK_FILE: &str = "mise.lock";

/// Why `tool-install-exec` did not run the install. Display text is fixed and holds no path,
/// pin or environment value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ToolInstallError {
    /// The job id is not `[A-Za-z0-9_]{1,64}`.
    InvalidId,
    /// The bundled mise failed its pin, owner, mode or signature checks.
    Unverified,
    /// The egress forwarder could not listen on the loopback.
    Listen(io::ErrorKind),
    /// The install program could not be executed.
    Exec(io::ErrorKind),
}

impl fmt::Display for ToolInstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId => f.write_str("job id is not valid"),
            Self::Unverified => f.write_str("bundled mise failed verification"),
            Self::Listen(kind) => write!(f, "egress forwarder could not listen: {kind}"),
            Self::Exec(kind) => write!(f, "tool install could not be executed: {kind}"),
        }
    }
}

impl std::error::Error for ToolInstallError {}

/// Verifies the bundled `mise`, then runs `mise install` for job `id` and exits with its code.
///
/// The binary is checked against `pins`, or by owner and mode alone when `pins` is `None` (a box
/// with no `[mise]` section). `--locked` is passed only when the job directory holds a
/// `mise.lock`. The install runs next to an egress [`Forwarder`].
///
/// The forwarder binds `127.0.0.1` on [`TOOL_PROXY_PORT`] in the unit's network namespace and
/// dials only `run_dir/<id>/job.sock`, as `agent-exec` does. When the binary does not verify,
/// nothing is started and the error comes back.
///
/// Only returns on failure, with the reason.
pub fn exec_tool_install(
    run_dir: &Path,
    id: &str,
    mise: &Path,
    pins: Option<&MisePins>,
    expected_owner: u32,
) -> ToolInstallError {
    if validate_job_id(id).is_err() {
        return ToolInstallError::InvalidId;
    }
    let verified = pins.map_or_else(
        || verify_mise_unpinned(mise, expected_owner),
        |pins| {
            verify_mise(mise, pins, expected_owner).map(|verified| verified.path().to_path_buf())
        },
    );
    let Ok(program) = verified else {
        return ToolInstallError::Unverified;
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], TOOL_PROXY_PORT));
    match run_tool_install(run_dir, id, &program, addr) {
        Ok(code) => std::process::exit(code),
        Err(err) => err,
    }
}

/// Variables the install child keeps from the unit environment, because mise needs them to run.
const INSTALL_KEEP_ENV: [&str; 8] = [
    "MISE_SAFE",
    "HOME",
    "MISE_DATA_DIR",
    "MISE_CACHE_DIR",
    "MISE_STATE_DIR",
    "MISE_RUSTUP_HOME",
    "MISE_CARGO_HOME",
    "MISE_CONFIG_FILE",
];

/// The whole environment of the install child, built from the unit environment `vars`.
///
/// Only [`INSTALL_KEEP_ENV`] survives. `PATH` is [`SYSTEM_PATH_TAIL`]. mise stops searching at
/// `job_dir` and only `job_dir/mise.toml` is trusted, so a global or system config is never
/// trusted. `MISE_GLOBAL_CONFIG_FILE` and `MISE_SYSTEM_CONFIG_FILE` stay unset: mise 2026.11.14
/// exits 1 on `/dev/null` there, and with any other path it ignores `MISE_CONFIG_FILE`.
/// Proxy variables are added later by [`apply_proxy_env`].
#[doc(hidden)]
pub fn install_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    job_dir: &Path,
) -> std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> {
    let mut env: std::collections::BTreeMap<_, _> = vars
        .into_iter()
        .filter(|(name, _)| INSTALL_KEEP_ENV.iter().any(|keep| name == keep))
        .collect();
    let mut set = |name: &str, value: &std::ffi::OsStr| {
        env.insert(name.into(), value.to_owned());
    };
    set("PATH", SYSTEM_PATH_TAIL.as_ref());
    set("MISE_CEILING_PATHS", job_dir.as_os_str());
    set(
        "MISE_TRUSTED_CONFIG_PATHS",
        job_dir.join(crate::tools::MISE_TOML_FILE).as_os_str(),
    );
    env
}

fn report_egress(event: EgressEvent<'_>) {
    match event {
        EgressEvent::Refused(host) => {
            eprintln!("fleetd tool-install-exec: egress proxy refused host {host}");
        }
        EgressEvent::Dropped(host) => {
            eprintln!(
                "fleetd tool-install-exec: egress connection closed before the proxy replied for host {host}"
            );
        }
        EgressEvent::AtCap => {
            eprintln!("fleetd tool-install-exec: egress forwarder at its connection cap");
        }
        EgressEvent::Suppressed => {
            eprintln!("fleetd tool-install-exec: egress further hosts suppressed");
        }
    }
}

/// Runs `program install` in the environment of [`install_env`] and returns the exit code.
///
/// After any exit the cache under `MISE_DATA_DIR` is sealed ([`crate::tools::seal_cache`]), so a
/// umask or a toolchain installer that leaves group write on a directory cannot fail the cache checks.
///
/// `--locked` is passed only when `run_dir/<id>/mise.lock` is a regular file. The proxy variables
/// name an egress [`Forwarder`] bound on `addr`. The forwarder is dropped before this returns.
///
/// # Errors
///
/// Returns [`ToolInstallError`] when the id is invalid, the forwarder cannot listen or the
/// program cannot be executed.
#[doc(hidden)]
pub fn run_tool_install(
    run_dir: &Path,
    id: &str,
    program: &Path,
    addr: SocketAddr,
) -> Result<i32, ToolInstallError> {
    if validate_job_id(id).is_err() {
        return Err(ToolInstallError::InvalidId);
    }
    let socket = socket_path(run_dir, id).ok_or(ToolInstallError::InvalidId)?;
    let uid = fs::metadata(run_dir.join(id)).map_or(u32::MAX, |meta| meta.uid());
    let forwarder = Forwarder::start_on_reporting(
        addr,
        socket,
        uid,
        ForwardLimits::install(),
        Arc::new(report_egress),
    )
    .map_err(|err| ToolInstallError::Listen(err.kind()))?;
    let proxy = format!("http://127.0.0.1:{}", forwarder.port());
    let job_dir = run_dir.join(id);
    let mut command = Command::new(program);
    command.env_clear();
    command.envs(install_env(std::env::vars_os(), &job_dir));
    let locked = fs::symlink_metadata(job_dir.join(MISE_LOCK_FILE))
        .is_ok_and(|meta| meta.file_type().is_file());
    if locked {
        command.args(TOOL_INSTALL_ARGS);
    } else {
        command.args(TOOL_INSTALL_ARGS_UNLOCKED);
    }
    apply_proxy_env(&mut command, &proxy);
    let outcome = command
        .spawn()
        .map_err(|err| ToolInstallError::Exec(err.kind()))
        .map(|mut child| child.wait().map_or(1, exit_code));
    drop(forwarder);
    if let Some(root) = std::env::var_os("MISE_DATA_DIR") {
        let counts = crate::tools::seal_cache(Path::new(&root));
        eprintln!(
            "fleetd tool-install-exec: cache sealed, {} changed, {} failed",
            counts.changed, counts.failed
        );
    }
    outcome
}

/// Fixed system directories that follow the cache bin dirs on the agent `PATH`.
pub const SYSTEM_PATH_TAIL: &str = "/usr/local/bin:/usr/bin:/bin";

/// Most tools one agent `PATH` may name. It equals the cache entry cap.
pub const MAX_PATH_TOOLS: usize = crate::tools::MAX_CACHE_ENTRIES;

/// Why the agent `PATH` could not be built or an environment was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentPathError {
    /// A name is outside the registry or a version is not an exact pin.
    InvalidTool,
    /// The list names one tool twice.
    DuplicateTool,
    /// The list is longer than [`MAX_PATH_TOOLS`].
    TooMany,
    /// A tool's cache entry is missing or failed the cache check. Carries the registry name and
    /// the fixed directory shape that was checked.
    NotCached {
        /// The registry name of the tool.
        tool: &'static str,
        /// The fixed shape of the entry directory, relative to the cache root.
        shape: &'static str,
    },
    /// A tool's entry exists but its executable directory is missing, a symlink, writable by
    /// group or other, or resolves outside the cache. Carries the same two fields.
    BinDir {
        /// The registry name of the tool.
        tool: &'static str,
        /// The fixed shape of the executable directory, relative to the cache root.
        shape: &'static str,
    },
    /// The cache could not be read.
    Cache,
    /// The environment sets `PATH`.
    PathOverride,
}

impl fmt::Display for AgentPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotCached { tool, shape } => {
                return write!(f, "tool {tool} is not in the cache, checked {shape}");
            }
            Self::BinDir { tool, shape } => {
                return write!(f, "tool {tool} bin directory refused, checked {shape}");
            }
            _ => {}
        }
        f.write_str(match self {
            Self::InvalidTool => "tool name or version is not valid",
            Self::DuplicateTool => "tool list names a tool twice",
            Self::TooMany => "tool list is too long",
            Self::Cache => "tool cache could not be read",
            Self::PathOverride => "environment sets PATH",
            Self::NotCached { .. } | Self::BinDir { .. } => "",
        })
    }
}

impl std::error::Error for AgentPathError {}

/// Builds the agent `PATH` from the job's resolved `(name, version)` list.
///
/// The result is the `bin` directory of each cache entry in list order, then
/// [`SYSTEM_PATH_TAIL`]. Every entry must pass [`ToolCache::lookup`] and its `bin` must be a real
/// directory (never a symlink) without group or other write bits; a miss or a failed check is
/// an error, never skipped. A repeated name is refused so list order alone decides precedence.
/// Nothing comes from the parent environment or the profile.
///
/// Layout (mise 2026.11.14, `MISE_DATA_DIR` is the cache root): `rust` is the rustup toolchain
/// directory `rustup/toolchains/<version>-<triple>` with `bin` holding `cargo` and `rustc`. Every
/// other tool is `installs/<install dir>/<version>`, where the install dir is probed from
/// [`install_dirs`](crate::tools::install_dirs). The directory put on the `PATH` is the first of
/// `bin`, the entry root and (for `uv`) a `uv-*` wrapper directory that holds the tool's binary
/// ([`ToolCache::bin_dir`](crate::tools::ToolCache)), canonicalized and confined to the cache.
/// Single-binary aqua installs (`cargo-nextest`, `jq`, `just`) sit at the entry root. Per mise
/// source, `node`, `python`, `go` and `java` flatten their archive into `bin`. Unverified: every
/// layout here is read from mise and aqua-registry source; no live run has confirmed any but the
/// `cargo-nextest` install directory name.
///
/// # Errors
///
/// Returns the [`AgentPathError`] for the first failing entry.
pub fn build_agent_path(
    cache: &crate::tools::ToolCache,
    tools: &[(String, String)],
) -> Result<String, AgentPathError> {
    if tools.len() > MAX_PATH_TOOLS {
        return Err(AgentPathError::TooMany);
    }
    let mut seen: Vec<ToolName> = Vec::with_capacity(tools.len());
    let mut path = String::new();
    for (name, version) in tools {
        let tool = ToolName::new(name).map_err(|_| AgentPathError::InvalidTool)?;
        let hit = cache
            .lookup(name, version)
            .map_err(|err| match err {
                crate::tools::ToolsError::InvalidTool => AgentPathError::InvalidTool,
                _ => AgentPathError::Cache,
            })?
            .ok_or_else(|| AgentPathError::NotCached {
                tool: tool.as_str(),
                shape: crate::tools::entry_shape(tool),
            })?;
        if seen.contains(&tool) {
            return Err(AgentPathError::DuplicateTool);
        }
        seen.push(tool);
        let bin = cache
            .bin_dir(tool, hit.path())
            .ok_or_else(|| AgentPathError::BinDir {
                tool: tool.as_str(),
                shape: crate::tools::bin_shape(tool),
            })?;
        path.push_str(bin.to_str().ok_or(AgentPathError::Cache)?);
        path.push(':');
    }
    path.push_str(SYSTEM_PATH_TAIL);
    Ok(path)
}

/// Refuses an environment that sets `PATH` in any letter case. A profile or job env never
/// sets it, so a key that matches is an error rather than a value to ignore.
///
/// # Errors
///
/// Returns [`AgentPathError::PathOverride`] for the first matching key.
pub fn refuse_path_override<'a>(
    keys: impl IntoIterator<Item = &'a str>,
) -> Result<(), AgentPathError> {
    if keys.into_iter().any(|key| key.eq_ignore_ascii_case("PATH")) {
        Err(AgentPathError::PathOverride)
    } else {
        Ok(())
    }
}

/// Sets `PATH` on `command` to `path`, replacing any inherited value. Call it after the
/// environment is applied so nothing the parent holds survives.
pub fn apply_agent_path(command: &mut Command, path: &str) {
    command.env_remove("PATH");
    command.env("PATH", path);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UnixStream};
    use tokio::time::timeout;

    use std::net::SocketAddr;

    use super::{EgressEvent, ForwardLimits, Forwarder, read_spec, telemetry_addr};
    use crate::jobsock::{
        AGENT_SLICE, JobContext, JobSocket, Limits, Peer, PeerId, ServeFuture, Service,
        ServiceName, Services,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const OUTER: Duration = Duration::from_secs(10);
    const REFUSAL: &[u8] = b"HTTP/1.1 403 Forbidden\r\n\r\n";

    struct AgentPeer;

    impl Peer for AgentPeer {
        fn identity(&self, _: &UnixStream) -> std::io::Result<PeerId> {
            Ok(PeerId {
                pid: 1,
                cgroup: format!("0::/{AGENT_SLICE}/fleet-agent@job1.service\n"),
            })
        }
    }

    struct Echo(Arc<AtomicUsize>);

    impl Service for Echo {
        fn serve(&self, _: JobContext, mut stream: UnixStream) -> ServeFuture<'_> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0_u8; 256];
                while let Ok(n @ 1..) = stream.read(&mut buf).await {
                    if stream
                        .write_all(buf.get(..n).unwrap_or_default())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            })
        }
    }

    struct Refuse;

    impl Service for Refuse {
        fn serve(&self, _: JobContext, mut stream: UnixStream) -> ServeFuture<'_> {
            Box::pin(async move {
                let mut buf = [0_u8; 256];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(REFUSAL).await;
            })
        }
    }

    struct Open;

    impl Service for Open {
        fn serve(&self, _: JobContext, mut stream: UnixStream) -> ServeFuture<'_> {
            Box::pin(async move {
                let mut buf = [0_u8; 256];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
            })
        }
    }

    struct Hold;

    impl Service for Hold {
        fn serve(&self, _: JobContext, stream: UnixStream) -> ServeFuture<'_> {
            Box::pin(async move {
                let _held = stream;
                std::future::pending::<()>().await;
            })
        }
    }

    struct Rig {
        _dir: TempDir,
        _socket: JobSocket,
        forwarder: Forwarder,
    }

    impl Rig {
        fn start(service: impl Service + 'static, limits: ForwardLimits) -> TestResult2<Self> {
            let dir = TempDir::new()?;
            let mut services = Services::new();
            services.insert(ServiceName::EgressProxy, Arc::new(service));
            let socket = JobSocket::bind(
                &dir.path().join("job.sock"),
                "job1",
                services,
                Arc::new(AgentPeer),
                Limits::default(),
            )?;
            let uid = rustix::process::geteuid().as_raw();
            let forwarder = Forwarder::start(socket.path().to_path_buf(), uid, limits)?;
            Ok(Self {
                _dir: dir,
                _socket: socket,
                forwarder,
            })
        }

        async fn client(&self) -> std::io::Result<TcpStream> {
            TcpStream::connect(("127.0.0.1", self.forwarder.port())).await
        }
    }

    type TestResult2<T> = Result<T, Box<dyn std::error::Error>>;

    fn limits(max_connections: usize, idle_ms: u64) -> ForwardLimits {
        ForwardLimits {
            max_connections,
            idle_timeout: Duration::from_millis(idle_ms),
            max_bytes: None,
        }
    }

    async fn reads_eof(stream: &mut TcpStream) -> TestResult2<Vec<u8>> {
        let mut got = Vec::new();
        timeout(OUTER, async {
            let mut buf = [0_u8; 256];
            while let Ok(n @ 1..) = stream.read(&mut buf).await {
                got.extend_from_slice(buf.get(..n).unwrap_or_default());
            }
        })
        .await
        .map_err(|_| "connection was not closed in time")?;
        Ok(got)
    }

    async fn stays_open(stream: &mut TcpStream) -> bool {
        let mut buf = [0_u8; 1];
        timeout(Duration::from_millis(300), stream.read(&mut buf))
            .await
            .is_err()
    }

    #[tokio::test]
    async fn bytes_flow_both_ways_through_the_job_socket() -> TestResult {
        let seen = Arc::new(AtomicUsize::new(0));
        let rig = Rig::start(Echo(Arc::clone(&seen)), ForwardLimits::default())?;
        let mut client = rig.client().await?;
        client.write_all(b"hello tunnel").await?;
        let mut back = [0_u8; 12];
        timeout(OUTER, client.read_exact(&mut back)).await??;
        assert_eq!(&back, b"hello tunnel");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        Ok(())
    }

    fn reported_rig(
        service: impl Service + 'static,
    ) -> TestResult2<(Rig, Arc<std::sync::Mutex<Vec<String>>>)> {
        let dir = TempDir::new()?;
        let mut services = Services::new();
        services.insert(ServiceName::EgressProxy, Arc::new(service));
        let socket = JobSocket::bind(
            &dir.path().join("job.sock"),
            "job1",
            services,
            Arc::new(AgentPeer),
            Limits::default(),
        )?;
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let forwarder = Forwarder::start_on_reporting(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            socket.path().to_path_buf(),
            rustix::process::geteuid().as_raw(),
            ForwardLimits::default(),
            Arc::new(move |event: EgressEvent<'_>| {
                sink.lock().unwrap().push(format!("{event:?}"));
            }),
        )?;
        let rig = Rig {
            _dir: dir,
            _socket: socket,
            forwarder,
        };
        Ok((rig, events))
    }

    #[tokio::test]
    async fn a_refused_host_is_reported_once_with_the_host_only() -> TestResult {
        let (rig, events) = reported_rig(Refuse)?;
        for _ in 0..2 {
            let mut client = rig.client().await?;
            client
                .write_all(
                    b"CONNECT Blocked.Example:443 HTTP/1.1\r\nProxy-Authorization: secret\r\n\r\n",
                )
                .await?;
            assert_eq!(reads_eof(&mut client).await?, REFUSAL);
        }
        assert_eq!(*events.lock().unwrap(), ["Refused(\"blocked.example\")"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_connect_written_in_two_parts_names_the_whole_host() -> TestResult {
        let (rig, events) = reported_rig(Refuse)?;
        let mut client = rig.client().await?;
        client.write_all(b"CONNECT static.rust-lang.o").await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        client.write_all(b"rg:443 HTTP/1.1\r\n\r\n").await?;
        reads_eof(&mut client).await?;
        assert_eq!(
            *events.lock().unwrap(),
            ["Refused(\"static.rust-lang.org\")"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_client_that_closes_before_the_reply_is_reported_dropped() -> TestResult {
        let (rig, events) = reported_rig(Hold)?;
        let mut client = rig.client().await?;
        client
            .write_all(b"CONNECT api.github.com:443 HTTP/1.1\r\n\r\n")
            .await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(client);
        timeout(OUTER, async {
            while events.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(*events.lock().unwrap(), ["Dropped(\"api.github.com\")"]);
        Ok(())
    }

    #[tokio::test]
    async fn an_established_tunnel_is_not_reported() -> TestResult {
        let (rig, events) = reported_rig(Open)?;
        let mut client = rig.client().await?;
        client
            .write_all(b"CONNECT api.github.com:443 HTTP/1.1\r\n\r\n")
            .await?;
        assert!(reads_eof(&mut client).await?.starts_with(b"HTTP/1.1 200"));
        assert_eq!(events.lock().unwrap().len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn garbage_gets_the_upstream_refusal_and_a_close() -> TestResult {
        let rig = Rig::start(Refuse, ForwardLimits::default())?;
        let mut client = rig.client().await?;
        client.write_all(&[0xff, 0x00, 0xfe, b'\r', b'\n']).await?;
        assert_eq!(reads_eof(&mut client).await?, REFUSAL);
        Ok(())
    }

    #[tokio::test]
    async fn a_client_that_never_sends_is_closed_at_the_idle_timeout() -> TestResult {
        let rig = Rig::start(Echo(Arc::default()), limits(4, 300))?;
        let mut client = rig.client().await?;
        assert_eq!(reads_eof(&mut client).await?, Vec::<u8>::new());
        Ok(())
    }

    #[tokio::test]
    async fn connections_over_the_cap_are_closed_unread_and_a_slot_frees_on_close() -> TestResult {
        let rig = Rig::start(Hold, limits(2, 60_000))?;
        let first = rig.client().await?;
        let mut second = rig.client().await?;
        let mut third = rig.client().await?;
        assert_eq!(reads_eof(&mut third).await?, Vec::<u8>::new());
        assert!(stays_open(&mut second).await);
        drop(first);
        let end = tokio::time::Instant::now() + OUTER;
        loop {
            let mut again = rig.client().await?;
            if stays_open(&mut again).await {
                break;
            }
            assert!(tokio::time::Instant::now() < end, "slot never freed");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_job_socket_closes_the_client() -> TestResult {
        let dir = TempDir::new()?;
        let forwarder = Forwarder::start(dir.path().join("job.sock"), 0, limits(4, 60_000))?;
        let mut client = TcpStream::connect(("127.0.0.1", forwarder.port())).await?;
        client.write_all(b"x").await?;
        assert_eq!(reads_eof(&mut client).await?, Vec::<u8>::new());
        Ok(())
    }

    struct RawRig {
        dir: TempDir,
        forwarder: Forwarder,
    }

    fn raw_limits(max_connections: usize, idle_ms: u64, max_bytes: u64) -> ForwardLimits {
        ForwardLimits {
            max_connections,
            idle_timeout: Duration::from_millis(idle_ms),
            max_bytes: Some(max_bytes),
        }
    }

    fn raw_rig(limits: ForwardLimits, echo: bool) -> TestResult2<RawRig> {
        let dir = TempDir::new()?;
        let path = dir.path().join("otel.sock");
        let listener = tokio::net::UnixListener::bind(&path)?;
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0_u8; 256];
                    while let Ok(n @ 1..) = stream.read(&mut buf).await {
                        if echo
                            && stream
                                .write_all(buf.get(..n).unwrap_or_default())
                                .await
                                .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let forwarder = Forwarder::start_raw(telemetry_addr(0), path, limits)?;
        Ok(RawRig { dir, forwarder })
    }

    #[tokio::test]
    async fn the_telemetry_forwarder_relays_to_a_plain_unix_socket_without_a_handshake()
    -> TestResult {
        let rig = raw_rig(raw_limits(4, 60_000, 1024), true)?;
        let mut client = TcpStream::connect(("127.0.0.1", rig.forwarder.port())).await?;
        client.write_all(b"POST /v1/logs").await?;
        let mut back = [0_u8; 13];
        timeout(OUTER, client.read_exact(&mut back)).await??;
        assert_eq!(&back, b"POST /v1/logs");
        Ok(())
    }

    #[tokio::test]
    async fn the_telemetry_forwarder_closes_a_connection_past_its_byte_cap() -> TestResult {
        let rig = raw_rig(raw_limits(4, 60_000, 16), true)?;
        let mut client = TcpStream::connect(("127.0.0.1", rig.forwarder.port())).await?;
        client.write_all(b"12345678").await?;
        let mut back = [0_u8; 8];
        timeout(OUTER, client.read_exact(&mut back)).await??;
        assert_eq!(&back, b"12345678");
        client.write_all(b"x").await?;
        assert_eq!(reads_eof(&mut client).await?, Vec::<u8>::new());
        Ok(())
    }

    #[tokio::test]
    async fn the_telemetry_forwarder_keeps_a_connection_at_exactly_its_byte_cap() -> TestResult {
        let rig = raw_rig(raw_limits(4, 60_000, 16), true)?;
        let mut client = TcpStream::connect(("127.0.0.1", rig.forwarder.port())).await?;
        client.write_all(b"12345678").await?;
        let mut back = [0_u8; 8];
        timeout(OUTER, client.read_exact(&mut back)).await??;
        assert!(stays_open(&mut client).await);
        Ok(())
    }

    #[tokio::test]
    async fn the_telemetry_forwarder_closes_an_idle_connection() -> TestResult {
        let rig = raw_rig(raw_limits(4, 300, 1024), true)?;
        let mut client = TcpStream::connect(("127.0.0.1", rig.forwarder.port())).await?;
        assert_eq!(reads_eof(&mut client).await?, Vec::<u8>::new());
        Ok(())
    }

    #[tokio::test]
    async fn the_telemetry_forwarder_refuses_connections_over_its_cap() -> TestResult {
        let rig = raw_rig(raw_limits(1, 60_000, 1024), false)?;
        let mut first = TcpStream::connect(("127.0.0.1", rig.forwarder.port())).await?;
        first.write_all(b"a").await?;
        assert!(stays_open(&mut first).await);
        let mut second = TcpStream::connect(("127.0.0.1", rig.forwarder.port())).await?;
        assert_eq!(reads_eof(&mut second).await?, Vec::<u8>::new());
        Ok(())
    }

    #[tokio::test]
    async fn the_telemetry_forwarder_closes_the_client_when_the_socket_is_gone() -> TestResult {
        let rig = raw_rig(raw_limits(4, 60_000, 1024), true)?;
        std::fs::remove_file(rig.dir.path().join("otel.sock"))?;
        let mut client = TcpStream::connect(("127.0.0.1", rig.forwarder.port())).await?;
        client.write_all(b"x").await?;
        assert_eq!(reads_eof(&mut client).await?, Vec::<u8>::new());
        Ok(())
    }

    #[tokio::test]
    async fn the_raw_forwarder_refuses_a_non_loopback_address() {
        let err = Forwarder::start_raw(
            SocketAddr::from(([0, 0, 0, 0], 0)),
            "/nonexistent/otel.sock".into(),
            ForwardLimits::telemetry(),
        )
        .err()
        .map(|err| err.kind());
        assert_eq!(err, Some(std::io::ErrorKind::InvalidInput));
    }

    #[test]
    fn the_telemetry_limits_bound_connections_idle_time_and_bytes() {
        let limits = ForwardLimits::telemetry();
        assert_eq!(limits.max_connections, super::MAX_TELEMETRY_CONNECTIONS);
        assert_eq!(limits.idle_timeout, super::TELEMETRY_IDLE_TIMEOUT);
        assert_eq!(
            limits.max_bytes,
            Some(super::MAX_TELEMETRY_CONNECTION_BYTES)
        );
    }

    fn denied() -> std::io::Result<(u64, u64)> {
        Err(std::io::ErrorKind::PermissionDenied.into())
    }

    #[test]
    fn a_namespace_that_differs_from_init_is_private() {
        assert!(super::namespace_is_private(Ok((1, 10)), Ok((1, 11))));
        assert!(super::namespace_is_private(Ok((2, 10)), Ok((1, 10))));
    }

    #[test]
    fn the_init_namespace_is_not_private() {
        assert!(!super::namespace_is_private(Ok((1, 10)), Ok((1, 10))));
    }

    #[test]
    fn a_metadata_error_on_either_side_is_not_private() {
        assert!(!super::namespace_is_private(denied(), Ok((1, 10))));
        assert!(!super::namespace_is_private(Ok((1, 10)), denied()));
        assert!(!super::namespace_is_private(denied(), denied()));
    }

    #[test]
    fn the_spec_identity_beats_the_unreadable_init_link() {
        let read = || Err(std::io::ErrorKind::PermissionDenied.into());
        assert_eq!(super::host_identity(Some((3, 7)), read).ok(), Some((3, 7)));
        assert!(super::host_identity(None, read).is_err());
        assert!(!super::namespace_is_private(
            Ok((3, 7)),
            super::host_identity(Some((3, 7)), read)
        ));
        assert!(super::namespace_is_private(
            Ok((3, 8)),
            super::host_identity(Some((3, 7)), read)
        ));
        assert!(!super::namespace_is_private(
            Ok((3, 8)),
            super::host_identity(None, read)
        ));
    }

    #[test]
    fn fleetd_writes_its_own_identity_only_when_it_is_in_the_host_namespace() {
        assert_eq!(super::host_netns(Ok((1, 10)), Ok((1, 10))), Some((1, 10)));
        assert_eq!(super::host_netns(Ok((1, 10)), denied()), Some((1, 10)));
        assert_eq!(super::host_netns(Ok((1, 10)), Ok((1, 11))), None);
        assert_eq!(super::host_netns(denied(), Ok((1, 10))), None);
        assert_eq!(super::host_netns(denied(), denied()), None);
    }

    #[tokio::test]
    async fn a_shared_namespace_binds_nothing_and_a_private_one_binds() -> TestResult {
        let dir = TempDir::new()?;
        let receiver = dir.path().join("otel.sock");
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port();
        let skipped = super::start_telemetry(Some(port), &receiver, false);
        assert!(skipped.is_none());
        assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_ok());
        assert!(super::start_telemetry(None, &receiver, true).is_none());
        let bound = super::start_telemetry(Some(port), &receiver, true);
        assert!(bound.is_some());
        assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_err());
        Ok(())
    }

    #[test]
    fn a_zero_telemetry_port_in_a_spec_is_refused() -> TestResult {
        let dir = TempDir::new()?;
        let path = dir.path().join("spec.json");
        std::fs::write(
            &path,
            br#"{"id":"job1","argv":["x"],"cwd":"/","telemetry_port":0}"#,
        )?;
        assert_eq!(
            read_spec(&path).err(),
            Some(super::AgentExecError::MalformedSpec)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_port_in_use_fails_the_start() -> TestResult {
        let taken = TcpListener::bind(("127.0.0.1", 0)).await?;
        let err = Forwarder::start_on(
            taken.local_addr()?,
            "/nonexistent/job.sock".into(),
            0,
            ForwardLimits::default(),
        )
        .err()
        .map(|err| err.kind());
        assert_eq!(err, Some(std::io::ErrorKind::AddrInUse));
        Ok(())
    }

    #[tokio::test]
    async fn dropping_the_forwarder_closes_the_port_and_open_connections() -> TestResult {
        let rig = Rig::start(Hold, limits(4, 60_000))?;
        let port = rig.forwarder.port();
        let mut client = rig.client().await?;
        assert!(stays_open(&mut client).await);
        let Rig {
            _dir,
            _socket,
            forwarder,
        } = rig;
        drop(forwarder);
        assert_eq!(reads_eof(&mut client).await?, Vec::<u8>::new());
        let end = tokio::time::Instant::now() + OUTER;
        while TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            assert!(tokio::time::Instant::now() < end, "port still open");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }
}
