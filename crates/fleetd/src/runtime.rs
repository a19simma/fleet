use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use fleet_core::{HookAllowlist, Identity, Redactor};
use sd_notify::NotifyState;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{Notify, watch};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio::time::{Interval, MissedTickBehavior};

use crate::Error;
use crate::app::{AppState, hook_router, hook_socket_router, socket_router};
use crate::backoff::SystemRandom;
use crate::box_log::BoxLogBuffer;
use crate::box_log::journal::{JOURNALCTL_PATH, JournalctlSource};
use crate::box_log::ship::{GrpcSink, Shipper, read_journal};
use crate::config::Config;
use crate::enrol::{EnrolFailure, Enrolment, GrpcEnroller, Timing};
use crate::enrol_store::{DEFAULT_PATH as SAVED_TOKEN_PATH, TokenStore};
use crate::env_launcher::{DEFAULT_RUN_ROOT, SystemdSetupLauncher};
use crate::events::Limits;
use crate::facts::{self, FactsReporter};
use crate::heartbeat::Heartbeat;
use crate::http1::{Failure, roundtrip};
use crate::jobenv::group_id;
use crate::jobs::{self, JobPoller};
use crate::login::{self, LoginReporter};
use crate::login_status::SYSTEMD_RUN_BIN;
use crate::managed_settings;
use crate::own_enrol::{GrpcOwnEnroller, OwnEnrolment};
use crate::poller::SERVER_URL_ENV;
use crate::shell::{
    BoxSites, JOB_POLL, SHELL_STOP_GRACE, ShellService, SystemdJobLiveness, SystemdShellLauncher,
};
use crate::store::Store;
use crate::system::read_identity;
use crate::systemd;
use crate::token::Token;
use crate::toolhook::HookHub;
use crate::update::{DEFAULT_BIN_ROOT, RestartSignal, UpdateWiring, start_production};

const DEFAULT_WATCHDOG_PERIOD: Duration = Duration::from_secs(20);
const MIN_WATCHDOG_PERIOD: Duration = Duration::from_millis(1);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const JOBS_GRACE: Duration = Duration::from_secs(15);
const MAX_HEALTH_TIMEOUT: Duration = Duration::from_secs(3);

/// Process signal streams for the daemon.
///
/// Register them before any other startup work so a signal that arrives early is held
/// instead of killing the process mid-start.
#[derive(Debug)]
pub struct Signals {
    term: Signal,
    int: Signal,
    hup: Signal,
}

impl Signals {
    /// Registers handlers for `SIGTERM`, `SIGINT` and `SIGHUP`.
    ///
    /// # Errors
    ///
    /// Fails when a handler cannot be installed.
    pub fn register() -> Result<Self, Error> {
        Ok(Self {
            term: signal(SignalKind::terminate()).map_err(Error::Runtime)?,
            int: signal(SignalKind::interrupt()).map_err(Error::Runtime)?,
            hup: signal(SignalKind::hangup()).map_err(Error::Runtime)?,
        })
    }

    /// Resolves on `SIGTERM` or `SIGINT`. `SIGHUP` is logged and ignored, since fleetd
    /// has no config reload.
    pub async fn terminated(mut self) {
        loop {
            tokio::select! {
                _ = self.term.recv() => return,
                _ = self.int.recv() => return,
                _ = self.hup.recv() => tracing::info!("SIGHUP ignored"),
            }
        }
    }
}

/// Binds the unix socket at `path` with mode 0600.
///
/// An existing file at `path` is removed only when it is a socket that refuses
/// connections, which marks it as left behind by a dead process.
///
/// # Errors
///
/// Fails when `path` holds anything but a stale socket, the old file cannot be removed,
/// the bind fails or the mode cannot be set.
pub fn bind_socket(path: &Path) -> Result<UnixListener, Error> {
    bind_with(path, 0o600, None)
}

/// Binds the hook socket at `path` with mode 0660 and group `gid`, when one is given.
///
/// Stale-socket handling is that of [`bind_socket`]. The group is set before the mode, so
/// the socket is never group-writable under the wrong group.
///
/// # Errors
///
/// Fails like [`bind_socket`], or when the group cannot be set.
pub fn bind_hook_socket(path: &Path, gid: Option<u32>) -> Result<UnixListener, Error> {
    bind_with(path, 0o660, gid)
}

/// Binds a Unix socket at `path`, then sets its group and mode.
///
/// When the chown or chmod fails after the bind, the socket file stays behind. The next start
/// treats it as a stale socket and replaces it.
fn bind_with(path: &Path, mode: u32, gid: Option<u32>) -> Result<UnixListener, Error> {
    let io = |source| Error::Io {
        path: path.to_owned(),
        source,
    };
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "path exists and is not a socket",
                )));
            }
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Err(io(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "another process is listening on the socket",
                )));
            }
            std::fs::remove_file(path).map_err(io)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(io(err)),
    }
    let listener = UnixListener::bind(path).map_err(io)?;
    if let Some(gid) = gid {
        std::os::unix::fs::chown(path, None, Some(gid)).map_err(io)?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(io)?;
    Ok(listener)
}

fn hook_group(config: &Config) -> Result<Option<u32>, Error> {
    let Some(spec) = config.hook_socket_group.as_deref() else {
        return Ok(None);
    };
    let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
    group_id(spec, &groups)
        .map(Some)
        .ok_or(Error::InvalidValue {
            name: "hook_socket_group",
            value: spec.to_owned(),
        })
}

fn load_redactor(config: &Config) -> Result<Redactor, Error> {
    match std::fs::read_to_string(&config.secrets_file.path) {
        Ok(text) => {
            let redactor = Redactor::from_env_file(&text);
            for key in redactor.skipped_keys() {
                tracing::warn!(key, "secret too short or trivial, not redacted");
            }
            tracing::info!(
                secrets = redactor.len(),
                skipped = ?redactor.skipped_keys(),
                "redaction loaded"
            );
            Ok(redactor)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !config.secrets_file.required => {
            tracing::warn!(path = %config.secrets_file.path.display(), "no secrets file, redaction disabled");
            Ok(Redactor::default())
        }
        Err(source) => Err(Error::Io {
            path: config.secrets_file.path.clone(),
            source,
        }),
    }
}

type ListenerExit = (&'static str, std::io::Result<()>);

fn serve(
    tasks: &mut JoinSet<ListenerExit>,
    name: &'static str,
    server: impl Future<Output = std::io::Result<()>> + Send + 'static,
) {
    tasks.spawn(async move { (name, server.await) });
}

fn listener_exit(joined: Result<ListenerExit, JoinError>) -> Result<(), Error> {
    let (name, cause) = match joined {
        Ok((name, Ok(()))) => (
            name,
            std::io::Error::other("listener ended before shutdown"),
        ),
        Ok((name, Err(err))) => (name, err),
        Err(err) => ("listener", std::io::Error::other(err)),
    };
    tracing::error!(%cause, listener = name, "listener stopped, exiting");
    Err(Error::Runtime(cause))
}

async fn wait_for(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

async fn exited(
    slot: &mut Option<JoinHandle<()>>,
    name: &'static str,
) -> Result<ListenerExit, JoinError> {
    let Some(handle) = slot.as_mut() else {
        return std::future::pending().await;
    };
    let joined = handle.await;
    *slot = None;
    joined.map(|()| (name, Ok(())))
}

async fn first_exit(
    tasks: &mut JoinSet<ListenerExit>,
    poller: &mut Option<JoinHandle<()>>,
    heartbeat: &mut Option<JoinHandle<()>>,
    restart: &RestartSignal,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Error> {
    tokio::select! {
        () = shutdown => Ok(()),
        () = restart.requested() => {
            tracing::info!("update applied, exiting for restart");
            Ok(())
        }
        Some(joined) = tasks.join_next() => listener_exit(joined),
        joined = exited(poller, "poller") => listener_exit(joined),
        joined = exited(heartbeat, "heartbeat") => listener_exit(joined),
    }
}

/// A listener the watchdog checks with a real `GET /healthz`.
#[derive(Debug, Clone)]
enum Listener {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

async fn healthz_ok(stream: impl AsyncRead + AsyncWrite + Unpin) -> std::io::Result<bool> {
    let request = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    match roundtrip(stream, request).await {
        Ok(response) => Ok(response.status == 200 && response.body.trim() == "ok"),
        Err(Failure::NotSent) => Err(std::io::Error::other("healthz request was not sent")),
        Err(Failure::Unanswered(err)) => Err(err),
    }
}

impl Listener {
    async fn healthy(&self, timeout: Duration) -> bool {
        let check = async {
            match self {
                Self::Tcp(addr) => healthz_ok(TcpStream::connect(addr).await?).await,
                Self::Unix(path) => healthz_ok(UnixStream::connect(path).await?).await,
            }
        };
        match tokio::time::timeout(timeout, check).await {
            Ok(Ok(true)) => true,
            Ok(Ok(false)) => {
                tracing::warn!(listener = ?self, "healthz did not answer 200 ok");
                false
            }
            Ok(Err(err)) => {
                tracing::warn!(%err, listener = ?self, "healthz round trip failed");
                false
            }
            Err(_) => {
                tracing::warn!(listener = ?self, "healthz round trip timed out");
                false
            }
        }
    }
}

async fn all_healthy(listeners: &[Listener], timeout: Duration) -> bool {
    let mut checks = JoinSet::new();
    for listener in listeners {
        let listener = listener.clone();
        checks.spawn(async move { listener.healthy(timeout).await });
    }
    let mut healthy = true;
    while let Some(done) = checks.join_next().await {
        healthy &= done.unwrap_or(false);
    }
    healthy
}

fn watchdog_interval(period: Duration) -> Interval {
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick
}

async fn watchdog(listeners: Vec<Listener>, period: Duration, ping: impl Fn()) {
    let timeout = probe_timeout(period);
    let mut tick = watchdog_interval(period);
    loop {
        tick.tick().await;
        if all_healthy(&listeners, timeout).await {
            ping();
        } else {
            tracing::error!("a listener failed its healthz check, withholding watchdog ping");
        }
    }
}

fn watchdog_period() -> Duration {
    period_for(sd_notify::watchdog_enabled())
}

fn period_for(limit: Option<Duration>) -> Duration {
    limit
        .map_or(DEFAULT_WATCHDOG_PERIOD, |limit| limit / 2)
        .max(MIN_WATCHDOG_PERIOD)
}

/// The health probe budget for a watchdog `period`: at most 3 seconds and always half
/// the period or less, so a probe ends before the next tick is due.
fn probe_timeout(period: Duration) -> Duration {
    MAX_HEALTH_TIMEOUT.min(period / 2)
}

/// Runs the daemon until `shutdown` resolves or a listener ends.
///
/// Opens the queue, binds the loopback listener and the unix socket, sends `READY=1`,
/// then pings the systemd watchdog every half `WatchdogSec`. Each tick makes one
/// `GET /healthz` round trip to each listener and sends `WATCHDOG=1` only when every
/// listener answers 200 within half the watchdog period, capped at 3 seconds. On
/// shutdown it stops the listeners, aborting any that outlast a 10 second grace period,
/// checkpoints the WAL and removes the socket file. While `FLEET_SERVER_URL` is set it
/// also sends a heartbeat every 30 seconds with `FLEET_TOKEN` as the bearer token, and a
/// job poller claims up to `max_jobs` jobs at once, one by default. On shutdown the poller stops
/// every running job's process group and each runner reports its job `FAILED`, within 15
/// seconds in all. The unit's
/// `TimeoutStopSec=15` equals that grace, so systemd can send `SIGKILL` before the final
/// report and cleanup finish. A bad URL or token disables the poller with a warning.
///
/// # Errors
///
/// Fails on config, queue or bind errors at startup. Fails after cleanup when a
/// listener, the job poller or the heartbeat ends before `shutdown`, so the process exits
/// non-zero.
pub async fn run(config: Config, shutdown: impl Future<Output = ()>) -> Result<(), Error> {
    run_with_env(config, &|name| std::env::var(name).ok(), shutdown).await
}

fn heartbeat_target(
    env: &dyn Fn(&str) -> Option<String>,
    token: Option<&Token>,
    update: &UpdateWiring,
) -> Option<Heartbeat> {
    match token.map_or_else(
        || Heartbeat::from_env(env),
        |token| Heartbeat::from_env_shared(env, token),
    ) {
        Ok(target) => target.map(|target| match update.health.clone() {
            Some(health) => target.with_on_success(move || health.mark_heartbeat_ok()),
            None => target,
        }),
        Err(err) => {
            tracing::warn!(%err, "heartbeat disabled");
            None
        }
    }
}

/// Runs the daemon like [`run`], reading `FLEET_SERVER_URL` and `FLEET_TOKEN` through `env`.
///
/// # Errors
///
/// Fails like [`run`].
pub async fn run_with_env(
    config: Config,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
    shutdown: impl Future<Output = ()>,
) -> Result<(), Error> {
    let shell = production_shell(&config);
    run_with_shell(config, env, shell, shutdown).await
}

fn production_shell(config: &Config) -> ShellService {
    let systemctl = config.systemctl_path.clone();
    let launcher = SystemdShellLauncher::new(SYSTEMD_RUN_BIN, systemctl.clone());
    let mut sites = BoxSites::new(&config.jobs_dir).with_box_user(config.login.user.clone());
    if let Some(account) = &config.job_user {
        sites = sites.with_job_account(account.clone());
    }
    let service = ShellService::new(Arc::new(launcher), Arc::new(sites));
    if config.agent_launcher == crate::AgentLauncher::Systemd {
        service.with_job_liveness(Arc::new(SystemdJobLiveness::new(systemctl)), JOB_POLL)
    } else {
        service
    }
}

/// Runs the daemon like [`run_with_env`] with `shell` serving the Box shell sessions of a
/// managed box. A test passes a service built on local seams; production passes the systemd one.
///
/// # Errors
///
/// Fails like [`run`].
pub async fn run_with_shell(
    config: Config,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
    shell: ShellService,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Error> {
    tokio::pin!(shutdown);
    let redactor = load_redactor(&config)?;
    let mut box_logs = BoxLogs::start(&config, &redactor);
    let managed = match enrol_at_boot(
        &config,
        env,
        check_enrol_env(&config, env),
        shutdown.as_mut(),
    )
    .await?
    {
        Booted::Stopped => return Ok(()),
        Booted::Held(held) => Some(*held),
        Booted::Static => None,
    };
    let identity = read_identity(match &managed {
        Some(held) => Some(held.box_name()),
        None => config.box_name.as_deref(),
    });
    let token = managed.as_ref().map(Held::token);
    tracing::info!(box_name = %identity.box_name, boot_id = %identity.boot_id, "starting");
    log_warnings(&config);
    let store = Store::open(
        &config.db_path,
        Limits {
            max_bytes: config.queue_max_bytes,
            max_age: config.queue_max_age,
        },
    )
    .await?;
    let update = UpdateWiring::for_bin_root(DEFAULT_BIN_ROOT);
    let (heartbeat, updater_task) = start_heartbeat(env, token.as_ref(), &config, &update);
    let shared = jobs::JobShared::new()
        .with_box_logs(box_logs.as_ref().map(|logs| Arc::clone(&logs.buffer)));
    let hub = shared.hub.clone();
    let busy_logins = shared.busy_logins.clone();
    let jobs = match jobs::build(
        &config,
        env,
        token.as_ref(),
        &identity.box_name,
        redactor.clone(),
        shared,
        &update,
    ) {
        Ok(poller) => poller,
        Err(err) => {
            tracing::warn!(%err, "job poller disabled");
            None
        }
    };
    let (renew_stop, renew_signal) = watch::channel(false);
    let [login_task, facts_task, backup_task] = start_reporters(
        managed.is_some(),
        token.as_ref(),
        env,
        &config,
        &renew_signal,
        busy_logins,
    );
    BoxLogs::ship_opt(
        &mut box_logs,
        managed.is_some(),
        token.as_ref(),
        env,
        &renew_signal,
    );
    let shell_task = start_shell_service(
        managed.as_ref().is_some_and(Held::is_managed),
        token.as_ref(),
        env,
        shell,
        &renew_signal,
    );
    let expiry = Expiry::default();
    let mut renewal = managed.map(|held| spawn_renewal(held, renew_signal, &expiry));
    let outcome = run_with_hub(
        config,
        store,
        identity,
        redactor,
        heartbeat,
        jobs,
        hub,
        update,
        Path::new(systemd::DEFAULT_RUN_DIR),
        Path::new(managed_settings::DEFAULT_PATH),
        expiry.or_expired(shutdown),
    )
    .await;
    let _ = renew_stop.send(true);
    stop_tasks(renewal.as_mut(), shell_task).await;
    abort_all([updater_task, login_task, facts_task, backup_task]);
    expiry.finish(outcome)
}

struct BoxLogs {
    buffer: Arc<BoxLogBuffer>,
    tasks: Vec<JoinHandle<()>>,
}

impl BoxLogs {
    fn start(config: &Config, redactor: &Redactor) -> Option<Self> {
        if config.managed.is_none() && config.own_box.is_none() {
            return None;
        }
        if !Path::new(JOURNALCTL_PATH).is_file() {
            tracing::info!("box logs disabled: no journalctl");
            return None;
        }
        let buffer = Arc::new(BoxLogBuffer::new(redactor));
        let reader = tokio::spawn(read_journal(
            JournalctlSource::new(JOURNALCTL_PATH),
            Arc::clone(&buffer),
            std::future::pending(),
        ));
        Some(Self {
            buffer,
            tasks: vec![reader],
        })
    }

    fn ship_opt(
        logs: &mut Option<Self>,
        managed: bool,
        token: Option<&Token>,
        env: &dyn Fn(&str) -> Option<String>,
        stop: &watch::Receiver<bool>,
    ) {
        if let Some(logs) = logs.as_mut() {
            logs.ship(managed, token, env, stop);
        }
    }

    fn ship(
        &mut self,
        managed: bool,
        token: Option<&Token>,
        env: &dyn Fn(&str) -> Option<String>,
        stop: &watch::Receiver<bool>,
    ) {
        let Some(token) = token.filter(|_| managed) else {
            return;
        };
        let Some(url) = env(SERVER_URL_ENV).filter(|url| !url.is_empty()) else {
            return;
        };
        let channel = match crate::transport::endpoint(&url, None) {
            Ok(endpoint) => endpoint.connect_lazy(),
            Err(err) => {
                tracing::warn!(%err, "box log reports disabled");
                return;
            }
        };
        let shipper = Shipper::new(
            Arc::clone(&self.buffer),
            GrpcSink::new(channel, token.clone()),
        );
        self.tasks
            .push(tokio::spawn(shipper.run(wait_for(stop.clone()))));
    }
}

impl Drop for BoxLogs {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn start_heartbeat(
    env: &dyn Fn(&str) -> Option<String>,
    token: Option<&Token>,
    config: &Config,
    update: &UpdateWiring,
) -> (Option<Heartbeat>, Option<JoinHandle<()>>) {
    let heartbeat = heartbeat_target(env, token, update);
    start_updater(
        heartbeat,
        || {
            start_production(
                &config.update_trust_root,
                config.update_trust_source,
                Path::new(DEFAULT_BIN_ROOT),
                update,
            )
        },
        |target, sink| target.with_on_reply(move |reply| sink.offer(reply)),
    )
}

fn start_reporters(
    managed: bool,
    token: Option<&Token>,
    env: &dyn Fn(&str) -> Option<String>,
    config: &Config,
    stop: &watch::Receiver<bool>,
    busy_logins: login::BusyLogins,
) -> [Option<JoinHandle<()>>; 3] {
    [
        start_login_reporter(managed, token, env, config, stop, busy_logins),
        start_facts_reporter(managed, token, env, config, stop),
        start_box_backup(managed, token, env, config, stop),
    ]
}

fn log_warnings(config: &Config) {
    for warning in &config.warnings {
        tracing::warn!("{warning}");
    }
}

fn abort_all(tasks: [Option<JoinHandle<()>>; 4]) {
    for task in tasks.into_iter().flatten() {
        task.abort();
    }
}

async fn stop_tasks(renewal: Option<&mut JoinHandle<()>>, shell_task: Option<JoinHandle<()>>) {
    if let Some(task) = renewal
        && tokio::time::timeout(SHUTDOWN_GRACE, &mut *task)
            .await
            .is_err()
    {
        task.abort();
    }
    if let Some(mut task) = shell_task
        && tokio::time::timeout(SHELL_STOP_GRACE, &mut task)
            .await
            .is_err()
    {
        task.abort();
    }
}

#[derive(Default)]
struct Expiry {
    failure: Arc<OnceLock<EnrolFailure>>,
    seen: Arc<Notify>,
}

impl Expiry {
    async fn or_expired(&self, shutdown: impl Future<Output = ()>) {
        tokio::select! {
            () = shutdown => {}
            () = self.seen.notified() => {}
        }
    }

    fn finish(&self, outcome: Result<(), Error>) -> Result<(), Error> {
        outcome.and_then(|()| {
            self.failure
                .get()
                .map_or(Ok(()), |failure| Err(Error::Enrol(*failure)))
        })
    }
}

fn spawn_renewal(held: Held, stop: watch::Receiver<bool>, expiry: &Expiry) -> JoinHandle<()> {
    let failure = expiry.failure.clone();
    let seen = expiry.seen.clone();
    tokio::spawn(async move {
        if let Err(err) = held.renew(wait_for(stop)).await {
            let _ = failure.set(err);
            seen.notify_one();
        }
    })
}

fn start_shell_service(
    managed: bool,
    token: Option<&Token>,
    env: &dyn Fn(&str) -> Option<String>,
    service: ShellService,
    stop: &watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    let token = token.filter(|_| managed)?;
    let url = env(SERVER_URL_ENV).filter(|url| !url.is_empty())?;
    let channel = match crate::transport::endpoint(&url, None) {
        Ok(endpoint) => endpoint.connect_lazy(),
        Err(err) => {
            tracing::warn!(%err, "box shell disabled");
            return None;
        }
    };
    Some(tokio::spawn(service.run(
        channel,
        token.clone(),
        stop.clone(),
    )))
}

fn start_login_reporter(
    managed: bool,
    token: Option<&Token>,
    env: &dyn Fn(&str) -> Option<String>,
    config: &Config,
    stop: &watch::Receiver<bool>,
    busy_logins: login::BusyLogins,
) -> Option<JoinHandle<()>> {
    let token = token.filter(|_| managed)?;
    let root = env(login::LOGINS_DIR_ENV).filter(|root| !root.is_empty())?;
    let url = env(SERVER_URL_ENV).filter(|url| !url.is_empty())?;
    let access = match jobs::login_access(config) {
        Ok(access) => access,
        Err(err) => {
            tracing::warn!(%err, "login reports disabled");
            return None;
        }
    };
    let root = PathBuf::from(root);
    let runner = match access.map(|access| jobs::login_status_runner(config, access, &root)) {
        Some(Ok(runner)) => Some(runner),
        Some(Err(err)) => {
            tracing::warn!(%err, "login reports disabled");
            return None;
        }
        None => None,
    };
    let job_runner = match access.map(|access| jobs::login_job_check_runner(config, access, &root))
    {
        Some(Ok(runner)) => runner,
        Some(Err(err)) => {
            tracing::warn!(%err, "login reports disabled");
            return None;
        }
        None => None,
    };
    if job_runner.is_none() {
        tracing::warn!("login job-account check is off");
    }
    let reporter = LoginReporter::new(&url, token, config.claude_bin.clone(), root);
    let reporter = reporter.map(|reporter| match runner {
        Some(runner) => reporter.with_runner(runner),
        None => reporter,
    });
    let reporter = reporter.map(|reporter| match job_runner {
        Some(runner) => reporter.with_job_runner(runner),
        None => reporter,
    });
    match reporter.map(|reporter| reporter.with_access(access).with_busy(busy_logins)) {
        Ok(reporter) => Some(tokio::spawn(reporter.run(wait_for(stop.clone())))),
        Err(err) => {
            tracing::warn!(%err, "login reports disabled");
            None
        }
    }
}

fn start_box_backup(
    managed: bool,
    token: Option<&Token>,
    env: &dyn Fn(&str) -> Option<String>,
    config: &Config,
    stop: &watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    use crate::box_backup::exec::{Exec, Sandbox};
    use crate::box_backup::worker::{BackupWorker, GrpcApi};
    let token = token.filter(|_| managed)?;
    let url = env(SERVER_URL_ENV).filter(|url| !url.is_empty())?;
    let passwd = std::fs::read(crate::shell::PASSWD_PATH).unwrap_or_default();
    let account = crate::shell::passwd_account(&passwd, &config.login.user)?;
    let fleetd_uid = rustix::process::geteuid().as_raw();
    let fleetd = std::env::current_exe().ok()?;
    let login_gid = jobs::login_access(config)
        .ok()
        .flatten()
        .map(|access| access.gid);
    let Some(sandbox) = Sandbox::production(
        config.agent_launcher == crate::AgentLauncher::Systemd,
        crate::login_status::StatusAccount {
            uid: account.uid,
            gid: account.gid,
        },
        fleetd_uid,
        login_gid,
        [
            PathBuf::from(SYSTEMD_RUN_BIN),
            config.systemctl_path.clone(),
        ],
    ) else {
        tracing::warn!("box backup disabled: it needs the systemd launcher and a box user");
        return None;
    };
    if !crate::box_backup::worker::secure_url(&url) {
        tracing::warn!("box backup disabled: the server URL is neither https nor loopback");
        return None;
    }
    let channel = match crate::transport::endpoint(&url, None) {
        Ok(endpoint) => endpoint.connect_lazy(),
        Err(err) => {
            tracing::warn!(%err, "box backup disabled");
            return None;
        }
    };
    let worker = BackupWorker::new(
        GrpcApi::new(channel, token.clone()),
        Exec::new(fleetd, account.home, sandbox),
    );
    Some(tokio::spawn(worker.run(stop.clone())))
}

fn start_facts_reporter(
    managed: bool,
    token: Option<&Token>,
    env: &dyn Fn(&str) -> Option<String>,
    config: &Config,
    stop: &watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    let token = token.filter(|_| managed)?;
    let url = env(SERVER_URL_ENV).filter(|url| !url.is_empty())?;
    let user = config
        .job_user
        .as_deref()
        .unwrap_or(config.login.user.as_str());
    let passwd = std::fs::read(crate::shell::PASSWD_PATH).unwrap_or_default();
    let account = crate::shell::passwd_account(&passwd, user);
    let home = account
        .as_ref()
        .map_or_else(|| PathBuf::from("/"), |account| account.home.clone());
    let runner = match account {
        Some(account)
            if config.agent_launcher == crate::AgentLauncher::Systemd
                && account.uid != 0
                && account.uid != rustix::process::geteuid().as_raw() =>
        {
            facts::ProbeRunner::Systemd {
                systemd_run: PathBuf::from(SYSTEMD_RUN_BIN),
                systemctl: config.systemctl_path.clone(),
                uid: account.uid,
                gid: account.gid,
                home: home.clone(),
            }
        }
        _ => facts::ProbeRunner::Local { home: home.clone() },
    };
    let sources = facts::Sources::system(config.jobs_dir.clone(), home);
    match FactsReporter::new(&url, token, runner, sources) {
        Ok(reporter) => {
            let reporter = reporter
                .with_image(env(facts::IMAGE_ENV).unwrap_or_default())
                .with_job_slots(u32::try_from(config.max_jobs).unwrap_or(u32::MAX))
                .with_logins_root(
                    env(login::LOGINS_DIR_ENV)
                        .filter(|root| !root.is_empty())
                        .map(PathBuf::from),
                );
            Some(tokio::spawn(reporter.run(wait_for(stop.clone()))))
        }
        Err(err) => {
            tracing::warn!(%err, "box facts reports disabled");
            None
        }
    }
}

enum Held {
    Managed(Enrolment<GrpcEnroller>),
    Own(OwnEnrolment<GrpcOwnEnroller, SystemRandom>),
}

impl Held {
    fn box_name(&self) -> &str {
        match self {
            Self::Managed(enrolment) => enrolment.box_name(),
            Self::Own(enrolment) => enrolment.box_name(),
        }
    }

    fn token(&self) -> Token {
        match self {
            Self::Managed(enrolment) => enrolment.token(),
            Self::Own(enrolment) => enrolment.token(),
        }
    }

    fn is_managed(&self) -> bool {
        matches!(self, Self::Managed(_))
    }

    async fn renew(self, stop: impl Future<Output = ()>) -> Result<(), EnrolFailure> {
        match self {
            Self::Managed(enrolment) => enrolment.renew(stop).await,
            Self::Own(enrolment) => enrolment.renew(stop).await,
        }
    }
}

enum Booted {
    Static,
    Held(Box<Held>),
    Stopped,
}

fn check_enrol_env(config: &Config, env: &dyn Fn(&str) -> Option<String>) -> Result<(), Error> {
    if config.own_box.is_some() {
        return check_own_env(env);
    }
    check_managed_env(config, env)
}

fn check_own_env(env: &dyn Fn(&str) -> Option<String>) -> Result<(), Error> {
    if env(crate::poller::TOKEN_ENV).is_some_and(|token| !token.is_empty()) {
        return Err(Error::OwnBox(
            "FLEET_TOKEN is set; an own box enrols for its token",
        ));
    }
    if env(jobs::ALLOW_PLAINTEXT_ENV).is_some_and(|value| !value.is_empty()) {
        return Err(Error::OwnBox(
            "FLEETD_ALLOW_PLAINTEXT_CREDENTIALS is not allowed in own box mode",
        ));
    }
    match env(SERVER_URL_ENV) {
        Some(url) if crate::enrol_config::server_url_is_valid(&url) => Ok(()),
        Some(url) if !url.is_empty() => {
            Err(Error::OwnBox("FLEET_SERVER_URL is not a valid server URL"))
        }
        _ => Err(Error::OwnBox("FLEET_SERVER_URL is not set")),
    }
}

fn check_managed_env(config: &Config, env: &dyn Fn(&str) -> Option<String>) -> Result<(), Error> {
    if config.managed.is_none() {
        return Ok(());
    }
    if env(crate::poller::TOKEN_ENV).is_some_and(|token| !token.is_empty()) {
        return Err(Error::Managed(
            "FLEET_TOKEN is set; a managed box enrols for its token",
        ));
    }
    if env(SERVER_URL_ENV).is_none_or(|url| url.is_empty()) {
        return Err(Error::Managed("FLEET_SERVER_URL is not set"));
    }
    Ok(())
}

async fn own_at_boot(
    own: &crate::enrol_config::OwnBoxConfig,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
    shutdown: impl Future<Output = ()>,
) -> Result<Booted, Error> {
    let url = env(SERVER_URL_ENV).unwrap_or_default();
    tracing::info!("own box: resuming or exchanging the enrol code");
    let booted = OwnEnrolment::boot(
        GrpcOwnEnroller::new(&url)?,
        &own.dir,
        SystemRandom::new(),
        own.timing,
    );
    tokio::select! {
        enrolled = booted => enrolled
            .map(|enrolment| Booted::Held(Box::new(Held::Own(enrolment))))
            .map_err(Error::Enrol),
        () = shutdown => Ok(Booted::Stopped),
    }
}

async fn enrol_at_boot(
    config: &Config,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
    checked: Result<(), Error>,
    shutdown: impl Future<Output = ()>,
) -> Result<Booted, Error> {
    checked?;
    if let Some(own) = &config.own_box {
        return own_at_boot(own, env, shutdown).await;
    }
    let Some(managed) = &config.managed else {
        tracing::info!("static box: using the configured box token, no enrolment");
        return Ok(Booted::Static);
    };
    tracing::info!(
        enrol_url = %managed.enrol_url,
        token_file = %managed.token_file.display(),
        token_file_present = managed.token_file.is_file(),
        managed_env_set = env(crate::enrol_config::MANAGED_ENV).is_some(),
        enrol_url_env_set = env(crate::enrol_config::ENROL_URL_ENV).is_some(),
        token_file_env_set = env(crate::enrol_config::TOKEN_FILE_ENV).is_some(),
        server_url_env_set = env("FLEET_SERVER_URL").is_some(),
        "managed box: enrolling for a box token"
    );
    let booted = Enrolment::boot_with_store(
        GrpcEnroller::new(&managed.enrol_url)?,
        managed.token_file.clone(),
        Some(TokenStore::new(SAVED_TOKEN_PATH)),
        SystemRandom::new(),
        Timing::default(),
    );
    tokio::select! {
        enrolled = booted => enrolled.map(|enrolment| Booted::Held(Box::new(Held::Managed(enrolment)))).map_err(Error::Enrol),
        () = shutdown => Ok(Booted::Stopped),
    }
}

type Bound = (TcpListener, SocketAddr, UnixListener, Option<UnixListener>);

async fn bind_all(config: &Config) -> Result<Bound, Error> {
    let gid = hook_group(config)?;
    let tcp = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, config.http_port)))
        .await
        .map_err(Error::Runtime)?;
    let tcp_addr = tcp.local_addr().map_err(Error::Runtime)?;
    let socket = bind_socket(&config.socket_path)?;
    let hook = match config.hook_socket.as_deref() {
        Some(path) => match bind_hook_socket(path, gid) {
            Ok(listener) => Some(listener),
            Err(err) => {
                let _ = std::fs::remove_file(&config.socket_path);
                return Err(err);
            }
        },
        None => None,
    };
    Ok((tcp, tcp_addr, socket, hook))
}

#[cfg(test)]
async fn run_with_store(
    config: Config,
    store: Store,
    identity: Identity,
    redactor: Redactor,
    heartbeat: Option<Heartbeat>,
    jobs: Option<JobPoller>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Error> {
    run_with_hub(
        config,
        store,
        identity,
        redactor,
        heartbeat,
        jobs,
        HookHub::new(),
        UpdateWiring::default(),
        Path::new(systemd::DEFAULT_RUN_DIR),
        Path::new(managed_settings::DEFAULT_PATH),
        shutdown,
    )
    .await
}

async fn stop_workers(poller: &mut Option<JoinHandle<()>>, heartbeat: &mut Option<JoinHandle<()>>) {
    if let Some(poller) = poller.as_mut()
        && tokio::time::timeout(JOBS_GRACE, &mut *poller)
            .await
            .is_err()
    {
        poller.abort();
    }
    if let Some(heartbeat) = heartbeat.as_mut()
        && tokio::time::timeout(SHUTDOWN_GRACE, &mut *heartbeat)
            .await
            .is_err()
    {
        heartbeat.abort();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one call site wires the shared pieces together"
)]
async fn run_with_hub(
    config: Config,
    store: Store,
    identity: Identity,
    redactor: Redactor,
    heartbeat: Option<Heartbeat>,
    jobs: Option<JobPoller>,
    hub: Arc<HookHub>,
    update: UpdateWiring,
    run_root: &Path,
    managed_settings: &Path,
    shutdown: impl Future<Output = ()>,
) -> Result<(), Error> {
    let (tcp, tcp_addr, socket, hook_socket) = match bind_all(&config).await {
        Ok(bound) => bound,
        Err(err) => {
            if let Err(close_err) = store.clone().close().await {
                tracing::warn!(%close_err, "closing the queue after a failed bind failed");
            }
            return Err(err);
        }
    };
    if config.agent_launcher == crate::AgentLauncher::Systemd {
        crate::envd::sweep_trees(run_root, &|_| false);
    }
    systemd::sweep_stale_runs(&config, run_root).await;
    sweep_setup_dirs(&config, Path::new(DEFAULT_RUN_ROOT)).await;
    managed_settings::audit(managed_settings);
    let heartbeat_identity = identity.clone();
    let state = AppState::with_hub(
        store.clone(),
        identity,
        HookAllowlist::new(config.hook_events.iter().cloned()),
        redactor,
        config.dedupe_window,
        hub,
    );

    tracing::info!(addr = %tcp_addr, socket = %config.socket_path.display(), "listening");

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = JoinSet::new();
    serve(
        &mut tasks,
        "tcp",
        axum::serve(tcp, hook_router(state.clone()))
            .with_graceful_shutdown(wait_for(stop_rx.clone()))
            .into_future(),
    );
    serve(
        &mut tasks,
        "socket",
        axum::serve(socket, socket_router(state.clone()))
            .with_graceful_shutdown(wait_for(stop_rx.clone()))
            .into_future(),
    );
    if let Some(listener) = hook_socket {
        serve(
            &mut tasks,
            "hook socket",
            axum::serve(listener, hook_socket_router(state))
                .with_graceful_shutdown(wait_for(stop_rx.clone()))
                .into_future(),
        );
    }
    let mut poller = jobs.map(|poller| tokio::spawn(poller.run(wait_for(stop_rx.clone()))));
    let mut heartbeat = heartbeat.map(|target| {
        tokio::spawn(target.run(heartbeat_identity, store.clone(), wait_for(stop_rx)))
    });
    let mut probed = vec![
        Listener::Tcp(tcp_addr),
        Listener::Unix(config.socket_path.clone()),
    ];
    probed.extend(config.hook_socket.iter().cloned().map(Listener::Unix));
    let dog = tokio::spawn(watchdog(probed, watchdog_period(), || {
        let _ = sd_notify::notify(&[NotifyState::Watchdog]);
    }));
    let _ = sd_notify::notify(&[NotifyState::Ready]);
    if let Some(health) = &update.health {
        health.mark_ready();
    }

    let outcome = first_exit(
        &mut tasks,
        &mut poller,
        &mut heartbeat,
        &update.restart,
        shutdown,
    )
    .await;
    tracing::info!("shutting down");
    let _ = sd_notify::notify(&[NotifyState::Stopping]);
    dog.abort();
    let _ = stop_tx.send(true);
    stop_workers(&mut poller, &mut heartbeat).await;
    let drained = tokio::time::timeout(SHUTDOWN_GRACE, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!("listeners did not drain in time, aborting them");
        tasks.abort_all();
    }
    let _ = std::fs::remove_file(&config.socket_path);
    if let Some(path) = &config.hook_socket {
        let _ = std::fs::remove_file(path);
    }
    let closed = store.close().await;
    let result = outcome.and(closed);
    if result.is_ok() {
        tracing::info!("stopped");
    }
    result
}

/// Starts the self-updater and wires its offer sink onto `heartbeat` with `wire`, returning the
/// heartbeat and the updater task. Self-update is gated on the heartbeat alone: the offer only
/// arrives in a heartbeat reply, so with no heartbeat `start` is never called. No configured
/// release host takes part (ADR-0085).
fn start_updater<H, S, T>(
    heartbeat: Option<H>,
    start: impl FnOnce() -> Option<(S, T)>,
    wire: impl FnOnce(H, S) -> H,
) -> (Option<H>, Option<T>) {
    let Some(target) = heartbeat else {
        return (None, None);
    };
    match start() {
        Some((sink, task)) => (Some(wire(target, sink)), Some(task)),
        None => (Some(target), None),
    }
}

/// Under the systemd launcher, stops leftover `fleet-env@*` units and shreds the setup
/// directories of Jobs that cannot still be running: at startup none is.
async fn sweep_setup_dirs(config: &Config, setup_root: &Path) {
    if config.agent_launcher != crate::AgentLauncher::Systemd {
        return;
    }
    SystemdSetupLauncher::new(&config.systemctl_path, setup_root)
        .sweep_stale(&|_| false)
        .await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::routing::get;
    use fleet_proto::v1::fleet_ingest_server::{FleetIngest, FleetIngestServer};
    use fleet_proto::v1::{HeartbeatReply, HeartbeatRequest, PushEventsReply, PushEventsRequest};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn self_update_starts_with_no_update_hosts() {
        let config = Config::resolve(None, &|_| None).unwrap();
        assert_eq!(config.warnings, Vec::<&str>::new());
        let calls = AtomicUsize::new(0);
        let got = start_updater(
            Some(1_u8),
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some((10_u8, "task"))
            },
            |beat, sink| beat + sink,
        );
        assert_eq!(got, (Some(11), Some("task")));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let off = start_updater(Some(1_u8), || None::<(u8, &str)>, |beat, sink| beat + sink);
        assert_eq!(off, (Some(1), None));
    }

    #[test]
    fn self_update_off_without_heartbeat() {
        let calls = AtomicUsize::new(0);
        let got = start_updater(
            None::<u8>,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some((10_u8, "task"))
            },
            |beat, sink| beat + sink,
        );
        assert_eq!(got, (None, None));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    fn app() -> Router {
        Router::new().route("/healthz", get(|| async { "ok" }))
    }

    async fn serve_tcp() -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app()).await;
        });
        (addr, task)
    }

    async fn closed_addr() -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        listener.local_addr().unwrap()
    }

    async fn pings_within(listeners: Vec<Listener>, wait: Duration) -> usize {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        let dog = tokio::spawn(watchdog(listeners, Duration::from_millis(20), move || {
            seen.fetch_add(1, Ordering::SeqCst);
        }));
        tokio::time::sleep(wait).await;
        dog.abort();
        count.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn tick_pings_when_every_listener_answers() {
        let dir = TempDir::new().unwrap();
        let (addr, _tcp) = serve_tcp().await;
        let path = dir.path().join("s.sock");
        let unix = UnixListener::bind(&path).unwrap();
        let _sock = tokio::spawn(async move {
            let _ = axum::serve(unix, app()).await;
        });
        let listeners = vec![Listener::Tcp(addr), Listener::Unix(path)];
        assert!(all_healthy(&listeners, Duration::from_secs(1)).await);
        assert!(pings_within(listeners, Duration::from_millis(300)).await >= 1);
    }

    #[tokio::test]
    async fn tick_withholds_when_a_listener_is_closed() {
        let (addr, _tcp) = serve_tcp().await;
        let dead = closed_addr().await;
        let listeners = vec![Listener::Tcp(addr), Listener::Tcp(dead)];
        assert!(!all_healthy(&listeners, Duration::from_secs(1)).await);
        assert_eq!(pings_within(listeners, Duration::from_millis(300)).await, 0);
    }

    #[tokio::test]
    async fn tick_withholds_when_the_listener_answers_something_else() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _task = tokio::spawn(async move {
            let _ = axum::serve(listener, Router::new()).await;
        });
        assert!(!all_healthy(&[Listener::Tcp(addr)], Duration::from_secs(1)).await);
    }

    #[test]
    fn probe_timeout_stays_below_every_period() {
        let limits = [
            None,
            Some(Duration::from_millis(2)),
            Some(Duration::from_secs(1)),
            Some(Duration::from_secs(30)),
            Some(Duration::from_secs(600)),
        ];
        for limit in limits {
            let period = period_for(limit);
            assert!(probe_timeout(period) < period, "{limit:?}");
            assert!(probe_timeout(period) <= MAX_HEALTH_TIMEOUT);
        }
    }

    #[tokio::test]
    async fn the_watchdog_interval_delays_missed_ticks() {
        let tick = watchdog_interval(Duration::from_millis(20));
        assert_eq!(tick.missed_tick_behavior(), MissedTickBehavior::Delay);
    }

    async fn exit_of(poller: Option<JoinHandle<()>>, heartbeat: Option<JoinHandle<()>>) -> bool {
        let mut tasks = JoinSet::new();
        let (mut poller, mut heartbeat) = (poller, heartbeat);
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            first_exit(
                &mut tasks,
                &mut poller,
                &mut heartbeat,
                &RestartSignal::new(),
                std::future::pending(),
            ),
        )
        .await;
        matches!(outcome, Ok(Err(Error::Runtime(_)))) && poller.is_none() && heartbeat.is_none()
    }

    #[tokio::test(start_paused = true)]
    async fn a_poller_that_ends_before_shutdown_is_fatal() {
        assert!(exit_of(Some(tokio::spawn(async {})), None).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_heartbeat_that_ends_before_shutdown_is_fatal() {
        assert!(exit_of(None, Some(tokio::spawn(async {}))).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_poller_is_fatal() {
        let task = tokio::spawn(async { panic!("poller panic") });
        assert!(exit_of(Some(task), None).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_poller_and_heartbeat_do_not_end_the_wait() {
        let mut tasks = JoinSet::new();
        let mut poller = Some(tokio::spawn(std::future::pending()));
        let mut heartbeat = Some(tokio::spawn(std::future::pending()));
        let outcome = first_exit(
            &mut tasks,
            &mut poller,
            &mut heartbeat,
            &RestartSignal::new(),
            async {},
        )
        .await;
        assert!(outcome.is_ok());
        assert!(poller.is_some() && heartbeat.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_tick_is_not_followed_by_catch_up_ticks() {
        let period = Duration::from_millis(60);
        let mut tick = watchdog_interval(period);
        tick.tick().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        tick.tick().await;
        let started = tokio::time::Instant::now();
        tick.tick().await;
        assert_eq!(started.elapsed(), period);
    }

    #[tokio::test(start_paused = true)]
    async fn a_listener_that_never_answers_is_probed_once_per_period()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&accepted);
        let _slow = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _held = stream;
                    std::future::pending::<()>().await;
                });
            }
        });
        let pings = pings_within(vec![Listener::Tcp(addr)], Duration::from_secs(10)).await;
        assert_eq!(pings, 0);
        let probes = accepted.load(Ordering::SeqCst);
        assert!((50..=501).contains(&probes), "{probes}");
        Ok(())
    }

    fn test_config(dir: &TempDir, port: u16) -> Result<Config, Error> {
        let file = format!(
            "http_port = {port}\nsocket_path = \"{}\"\n",
            dir.path().join("fleetd.sock").display()
        );
        Config::resolve(Some(&file), &|_| None)
    }

    async fn open_store(dir: &TempDir) -> Result<Store, Error> {
        Store::open(
            &dir.path().join("q.db"),
            Limits {
                max_bytes: u64::MAX,
                max_age: Duration::from_secs(60),
            },
        )
        .await
    }

    fn test_identity() -> Identity {
        Identity {
            box_name: "alpha".into(),
            hostname: "host".into(),
            machine_id: "machine".into(),
            boot_id: "boot".into(),
        }
    }

    #[tokio::test]
    async fn a_taken_port_fails_startup_and_closes_the_store()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = taken.local_addr()?.port();
        let store = open_store(&dir).await?;
        let result = run_with_store(
            test_config(&dir, port)?,
            store.clone(),
            test_identity(),
            Redactor::default(),
            None,
            None,
            std::future::pending(),
        )
        .await;
        assert!(matches!(result, Err(Error::Runtime(_))), "{result:?}");
        assert!(store.is_closed());
        Ok(())
    }

    #[tokio::test]
    async fn a_socket_bind_failure_closes_the_store() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let store = open_store(&dir).await?;
        let mut config = test_config(&dir, 0)?;
        config.socket_path = dir.path().join("missing").join("fleetd.sock");
        let result = run_with_store(
            config,
            store.clone(),
            test_identity(),
            Redactor::default(),
            None,
            None,
            std::future::pending(),
        )
        .await;
        assert!(result.is_err());
        assert!(store.is_closed());
        Ok(())
    }

    const GROUPS: &str = "root:x:0:\nfleet-work:x:996:agent,fleet-job\nbroken:x:abc:\n";

    #[test]
    fn group_id_takes_a_number_or_a_name_from_the_group_file() {
        assert_eq!(group_id("1234", GROUPS), Some(1234));
        assert_eq!(group_id("fleet-work", GROUPS), Some(996));
        assert_eq!(group_id("root", GROUPS), Some(0));
        assert_eq!(group_id("fleet", GROUPS), None);
        assert_eq!(group_id("broken", GROUPS), None);
        assert_eq!(group_id("nobody", ""), None);
    }

    #[tokio::test]
    async fn the_hook_socket_is_0660_and_takes_the_group() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::fs::MetadataExt;

        let dir = TempDir::new()?;
        let plain = dir.path().join("plain.sock");
        let _plain = bind_hook_socket(&plain, None)?;
        assert_eq!(std::fs::metadata(&plain)?.mode() & 0o777, 0o660);
        let gid = rustix::process::getegid().as_raw();
        let grouped = dir.path().join("grouped.sock");
        let _grouped = bind_hook_socket(&grouped, Some(gid))?;
        let meta = std::fs::metadata(&grouped)?;
        assert_eq!((meta.mode() & 0o777, meta.gid()), (0o660, gid));
        let main = dir.path().join("main.sock");
        let _main = bind_socket(&main)?;
        assert_eq!(std::fs::metadata(&main)?.mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn an_unknown_hook_group_is_a_startup_error() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let mut config = test_config(&dir, 0)?;
        config.hook_socket_group = Some("no-such-group-zz9".to_owned());
        assert!(matches!(
            hook_group(&config),
            Err(Error::InvalidValue {
                name: "hook_socket_group",
                ..
            })
        ));
        config.hook_socket_group = None;
        assert!(matches!(hook_group(&config), Ok(None)));
        Ok(())
    }

    #[tokio::test]
    async fn a_hook_socket_bind_failure_removes_the_main_socket_and_closes_the_store()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let store = open_store(&dir).await?;
        let mut config = test_config(&dir, 0)?;
        config.hook_socket = Some(dir.path().join("missing").join("hook.sock"));
        let result = run_with_store(
            config.clone(),
            store.clone(),
            test_identity(),
            Redactor::default(),
            None,
            None,
            std::future::pending(),
        )
        .await;
        assert!(result.is_err());
        assert!(store.is_closed());
        assert!(!config.socket_path.exists());
        Ok(())
    }

    const FAKE_SYSTEMCTL: &str = "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/calls.log\"\nprintf 'ActiveState=inactive\\nSubState=dead\\nResult=success\\nExecMainCode=0\\nExecMainStatus=0\\n'\n";

    fn fake_systemctl() -> &'static Path {
        use std::os::unix::fs::PermissionsExt;
        static DIR: OnceLock<TempDir> = OnceLock::new();
        let dir = DIR.get_or_init(|| {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("systemctl");
            std::fs::write(&path, FAKE_SYSTEMCTL).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            dir
        });
        dir.path()
    }

    #[test]
    fn only_the_systemd_launcher_gets_a_job_liveness_check()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let mut config = test_config(&dir, 0)?;
        config.agent_launcher = crate::config::AgentLauncher::Direct;
        assert!(!production_shell(&config).has_job_liveness());
        config.agent_launcher = crate::config::AgentLauncher::Systemd;
        assert!(production_shell(&config).has_job_liveness());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_bind_sweeps_no_run_dir_and_issues_no_systemctl_call()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let ctl = fake_systemctl();
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = taken.local_addr()?.port();
        let run_root = dir.path().join("run");
        let stale = run_root.join("job1");
        std::fs::create_dir_all(&stale)?;
        let mut config = test_config(&dir, port)?;
        config.agent_launcher = crate::config::AgentLauncher::Systemd;
        config.systemctl_path = ctl.join("systemctl");
        let store = open_store(&dir).await?;
        let result = run_with_hub(
            config,
            store,
            test_identity(),
            Redactor::default(),
            None,
            None,
            HookHub::new(),
            UpdateWiring::default(),
            &run_root,
            Path::new(managed_settings::DEFAULT_PATH),
            std::future::pending(),
        )
        .await;
        assert!(matches!(result, Err(Error::Runtime(_))), "{result:?}");
        assert!(stale.exists());
        assert!(!ctl.join("calls.log").exists());
        Ok(())
    }

    #[tokio::test]
    async fn the_setup_sweep_shreds_dead_dirs_and_links_under_systemd_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let ctl = fake_systemctl();
        let root = dir.path().join("env");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(root.join("job1/secrets"))?;
        std::fs::write(root.join("job1/secrets/TOKEN"), "s")?;
        std::fs::create_dir_all(&outside)?;
        std::fs::write(outside.join("keep"), "k")?;
        std::os::unix::fs::symlink(&outside, root.join("job2"))?;
        let mut config = test_config(&dir, 0)?;
        config.systemctl_path = ctl.join("systemctl");
        config.agent_launcher = crate::config::AgentLauncher::Direct;
        sweep_setup_dirs(&config, &root).await;
        assert!(root.join("job1").exists());
        config.agent_launcher = crate::config::AgentLauncher::Systemd;
        sweep_setup_dirs(&config, &root).await;
        assert!(!root.join("job1").exists());
        assert!(root.join("job2").symlink_metadata().is_err());
        assert!(outside.join("keep").exists());
        let calls = std::fs::read_to_string(ctl.join("calls.log"))?;
        assert!(calls.contains("list-units"), "{calls}");
        Ok(())
    }

    #[derive(Clone, Default)]
    struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("poisoned"))?
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
        type Writer = Self;
        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    #[tokio::test]
    async fn startup_warns_when_the_managed_settings_hold_http_hooks()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let settings = dir.path().join("managed-settings.json");
        std::fs::write(
            &settings,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"http","url":"http://127.0.0.1:7071/x"}]}]}}"#,
        )?;
        let sink = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let store = open_store(&dir).await?;
        let result = run_with_hub(
            test_config(&dir, 0)?,
            store,
            test_identity(),
            Redactor::default(),
            None,
            None,
            HookHub::new(),
            UpdateWiring::default(),
            &dir.path().join("run"),
            &settings,
            tokio::time::sleep(Duration::from_millis(200)),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        let out = String::from_utf8(sink.0.lock().unwrap().clone())?;
        assert!(out.contains("WARN") && out.contains("http hooks"), "{out}");
        Ok(())
    }

    #[tokio::test]
    async fn boot_logs_the_chosen_mode() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let sink = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let mut config = test_config(&dir, 0)?;
        config.managed = None;
        let booted = enrol_at_boot(&config, &|_| None, Ok(()), std::future::pending()).await?;
        assert!(matches!(booted, Booted::Static));
        let out = String::from_utf8(sink.0.lock().unwrap().clone())?;
        assert!(
            out.contains("static box: using the configured box token"),
            "{out}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn managed_boot_logs_the_resolved_settings() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let sink = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let mut config = test_config(&dir, 0)?;
        config.managed = Some(crate::enrol_config::ManagedConfig {
            enrol_url: String::from("https://enrol.example.com/"),
            token_file: dir.path().join("absent-token"),
        });
        let env = |name: &str| (name == "FLEETD_MANAGED").then(|| String::from("1"));
        let booted = enrol_at_boot(&config, &env, Ok(()), std::future::ready(())).await?;
        assert!(matches!(booted, Booted::Stopped));
        let out = String::from_utf8(sink.0.lock().unwrap().clone())?;
        assert!(out.contains("https://enrol.example.com/"), "{out}");
        assert!(out.contains("token_file_present=false"), "{out}");
        assert!(out.contains("managed_env_set=true"), "{out}");
        assert!(out.contains("enrol_url_env_set=false"), "{out}");
        Ok(())
    }

    async fn start_over(
        dir: &TempDir,
        launcher: crate::config::AgentLauncher,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let run_root = dir.path().join("run");
        let alias = dir.path().join("alias");
        let tree = run_root.join("job1").join(crate::envd::DELIVERY_DIR);
        std::fs::create_dir_all(&tree)?;
        std::fs::write(tree.join("TOKEN"), TREE_MARKER)?;
        std::fs::hard_link(tree.join("TOKEN"), &alias)?;
        let mut config = test_config(dir, 0)?;
        config.agent_launcher = launcher;
        config.systemctl_path = fake_systemctl().join("systemctl");
        let store = open_store(dir).await?;
        let result = run_with_hub(
            config,
            store,
            test_identity(),
            Redactor::default(),
            None,
            None,
            HookHub::new(),
            UpdateWiring::default(),
            &run_root,
            Path::new(managed_settings::DEFAULT_PATH),
            tokio::time::sleep(Duration::from_millis(200)),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        Ok(alias)
    }

    const TREE_MARKER: &str = "zq-tree-marker-7731-unlikely";

    #[tokio::test]
    async fn startup_shreds_the_delivery_trees_of_dead_jobs_under_the_systemd_launcher()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let alias = start_over(&dir, crate::config::AgentLauncher::Systemd).await?;
        let left = std::fs::read(alias)?;
        assert_eq!(left.len(), TREE_MARKER.len());
        assert!(left.iter().all(|byte| *byte == 0));
        Ok(())
    }

    #[tokio::test]
    async fn startup_leaves_a_delivery_tree_alone_under_the_direct_launcher()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let alias = start_over(&dir, crate::config::AgentLauncher::Direct).await?;
        assert_eq!(std::fs::read_to_string(alias)?, TREE_MARKER);
        Ok(())
    }

    async fn status_of(path: &Path, request: &str) -> Result<u16, Box<dyn std::error::Error>> {
        let stream = UnixStream::connect(path).await?;
        let response = roundtrip(stream, request.as_bytes())
            .await
            .map_err(|_| "no response")?;
        Ok(response.status)
    }

    #[tokio::test]
    async fn the_hook_socket_serves_only_hook_routes_and_is_removed_at_shutdown()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let store = open_store(&dir).await?;
        let mut config = test_config(&dir, 0)?;
        let hook = dir.path().join("hook.sock");
        config.hook_socket = Some(hook.clone());
        let main = config.socket_path.clone();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let daemon = tokio::spawn(run_with_store(
            config,
            store,
            test_identity(),
            Redactor::default(),
            None,
            None,
            async {
                let _ = stopped.await;
            },
        ));
        let mut waited = 0;
        while !(hook.exists() && main.exists()) && waited < 500 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            waited += 1;
        }
        let post = |path: &str| {
            format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
        };
        let get = "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
        assert_eq!(status_of(&hook, &post("/event")).await?, 404);
        assert_eq!(status_of(&hook, get).await?, 200);
        assert_eq!(status_of(&hook, &post("/hook/PostToolUse")).await?, 200);
        assert_eq!(status_of(&main, &post("/event")).await?, 400);
        let _ = stop.send(());
        daemon.await??;
        assert!(!hook.exists());
        assert!(!main.exists());
        Ok(())
    }

    struct Counter(tokio::sync::mpsc::UnboundedSender<()>);

    #[tonic::async_trait]
    impl FleetIngest for Counter {
        async fn push_events(
            &self,
            _request: tonic::Request<PushEventsRequest>,
        ) -> Result<tonic::Response<PushEventsReply>, tonic::Status> {
            Err(tonic::Status::unimplemented("unused"))
        }

        async fn heartbeat(
            &self,
            _request: tonic::Request<HeartbeatRequest>,
        ) -> Result<tonic::Response<HeartbeatReply>, tonic::Status> {
            let _ = self.0.send(());
            Ok(tonic::Response::new(HeartbeatReply {
                next_in_s: 30,
                ..HeartbeatReply::default()
            }))
        }
    }

    #[tokio::test]
    async fn a_server_target_spawns_the_heartbeat_and_shutdown_stops_it_first()
    -> Result<(), Box<dyn std::error::Error>> {
        let wide = Duration::from_secs(5);
        let (beats, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let incoming =
            tonic::transport::server::TcpIncoming::bind((Ipv4Addr::LOCALHOST, 0).into())?;
        let addr = incoming.local_addr()?;
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetIngestServer::new(Counter(beats)))
                .serve_with_incoming(incoming),
        );
        let target = Heartbeat::new(&format!("http://{addr}"), "runtime-token-0123456789")?
            .with_period(Duration::from_millis(100));
        let dir = TempDir::new()?;
        let store = open_store(&dir).await?;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(run_with_store(
            test_config(&dir, 0)?,
            store.clone(),
            test_identity(),
            Redactor::default(),
            Some(target),
            None,
            async move {
                let _ = stopped.await;
            },
        ));
        for _ in 0..2 {
            tokio::time::timeout(wide, rx.recv())
                .await?
                .ok_or("stub closed")?;
        }
        let _ = stop.send(());
        tokio::time::timeout(wide, task).await???;
        assert!(store.is_closed());
        while rx.try_recv().is_ok() {}
        let late = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
        assert!(
            late.is_err(),
            "heartbeat sent after run_with_store returned"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_listener_finishing_is_the_fatal_exit() {
        let mut tasks = JoinSet::new();
        serve(&mut tasks, "tcp", async { Ok(()) });
        let outcome = first_exit(
            &mut tasks,
            &mut None,
            &mut None,
            &RestartSignal::new(),
            std::future::pending(),
        )
        .await;
        assert!(matches!(outcome, Err(Error::Runtime(_))));
    }

    #[tokio::test]
    async fn shutdown_without_a_listener_exit_is_clean() {
        let mut tasks = JoinSet::new();
        serve(&mut tasks, "tcp", std::future::pending());
        assert!(
            first_exit(
                &mut tasks,
                &mut None,
                &mut None,
                &RestartSignal::new(),
                async {}
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn a_restart_request_ends_the_wait_cleanly_before_shutdown() {
        let mut tasks = JoinSet::new();
        serve(&mut tasks, "tcp", std::future::pending());
        let restart = RestartSignal::new();
        restart.request();
        let outcome = first_exit(
            &mut tasks,
            &mut None,
            &mut None,
            &restart,
            std::future::pending(),
        )
        .await;
        assert!(outcome.is_ok());
    }

    #[tokio::test]
    async fn the_daemon_returns_ok_once_a_restart_is_requested()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let store = open_store(&dir).await?;
        let wiring = UpdateWiring::default();
        wiring.restart.request();
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            run_with_hub(
                test_config(&dir, 0)?,
                store,
                test_identity(),
                Redactor::default(),
                None,
                None,
                HookHub::new(),
                wiring,
                &dir.path().join("run"),
                Path::new(managed_settings::DEFAULT_PATH),
                std::future::pending(),
            ),
        )
        .await?;
        assert!(result.is_ok());
        Ok(())
    }
}
