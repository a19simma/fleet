//! The daemon's job path: claim, prepare a worktree, run the agent, publish the result.

#![expect(
    clippy::redundant_pub_crate,
    reason = "unreachable_pub forbids plain pub in a private module"
)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fleet_core::Redactor;
use fleet_core::host::{HostKind, HostName};
use fleet_forge::{ForgeApi, RepoRef};
use fleet_proto::v1::{Job, JobKind};
use rustls::ClientConfig;
use tokio::net::UnixStream;
use tonic::codegen::http::Uri;
use tonic::transport::Channel;

use crate::AgentLauncher;
use crate::Error;
use crate::agent_config::Bundle;
use crate::ask::{AskGates, AskIdentity, AskService, AskWiring, GrpcAskBackend};
use crate::backoff::SystemRandom;
use crate::bg_command::{BgConfig, PueueCli};
use crate::broker::{Broker, MirrorGit};
use crate::config::Config;
use crate::connect_proxy::{ConnectProxy, ProxyLimits};
use crate::cred::{CredentialBook, CredentialClient, ERR_NO_AGENT, JobCredentials};
use crate::env_launcher::{DEFAULT_RUN_ROOT, SystemdSetupLauncher};
use crate::env_setup::{
    DEFAULT_BUDGET, ERR_SETUP_UNAVAILABLE, EgressHook, EnvSetup, PHASE_SETUP, SetupLauncher,
    UnavailableLauncher,
};
use crate::envd::{
    ERR_ENV_DENIED, EnvDelivery, EnvironmentClient, Owner, ReleasedEnvironment, StatfsCheck,
};
use crate::fetch::{Dialer, Fetcher, Resolver, SystemResolver, TcpDialer, webpki_tls_config};
use crate::fetch_service::{FeedBook, FetchRecorder, FetchService, MAX_CONCURRENT_FETCHES};
use crate::forge::{ApiChecks, Forges, HostApi, HostPolicy, JobForge, NoGit, PinnedHttp, repo_ref};
use crate::jobenv::group_id;
use crate::jobsock::{JobContext, PerJob, ServeFuture, Service, ServiceName, Services};
use crate::netguard::{AdmissionError, RepoHostAdmission, RepoHostGuard};
use crate::poller::{
    GrpcReporter, GrpcTimingTransport, JobRunner, PollRandom, Poller, RunError, SERVER_URL_ENV,
    Shutdown, TOKEN_ENV, TimingReporter, TimingTransport, Token, TokioClock, channel,
};
use crate::publish::{PublishGh, PublishGit};
use crate::runner::{
    AgentOutcome, AgentRunner, Interrupt, JobEnd, PueueBg, Reporter, ReporterSink, RunConfig,
    TimingWiring, ToolPreflight, is_legacy_github_host,
};
use crate::systemd::{
    DEFAULT_RUN_DIR, HostsHook, JobSocketSetup, select_launcher_delivering, select_tool_installer,
};
use crate::telemetry::{FetchPhase, FetchRecordError};
use crate::toolhook::HookHub;
use crate::tools::{TOOL_CACHE_ROOT, ToolCache};
use crate::update::{TrackedRunner, UpdateWiring};
use crate::workspace::{RepoPolicy, Workspace, broker_scratch_path, job_owner};

const ERR_WORKSPACE: &str = "workspace could not be prepared";
const ERR_PREPARE_TIMEOUT: &str = "workspace preparation timed out";
const ERR_SHUTDOWN: &str = "agent stopped by daemon shutdown";
const ERR_BROKER: &str = "job broker could not be set up";
const ERR_ASKS: &str = "job ask service could not be set up";
const ERR_REPO_HOST: &str = "repository host refused";

/// Admits one Job repository host in every service that gates egress, and returns the guards
/// that withdraw it. The runner holds them for the whole Job.
pub(crate) type RepoHostAdmit =
    Arc<dyn Fn(&str, RepoHostAdmission) -> Vec<RepoHostGuard> + Send + Sync>;

/// The poller the daemon runs.
pub(crate) type JobPoller = Poller<TrackedRunner<DaemonRunner<GrpcReporter>>>;

/// Runs one claimed job from checkout to terminal report.
pub struct DaemonRunner<R> {
    workspace: Workspace,
    agent: Arc<AgentRunner<R>>,
    box_name: String,
    broker: Option<BrokerWiring>,
    asks: Option<AskWiring>,
    credentials: Option<Arc<CredentialBook>>,
    environment: Option<Arc<EnvironmentClient>>,
    delivery: Option<Arc<EnvDelivery>>,
    repo_hosts: Option<RepoHostAdmit>,
}

/// A [`Broker`] with its executor types erased, so one [`PerJob`] registry holds them all.
pub struct DynBroker(Box<dyn Service>);

impl Service for DynBroker {
    fn serve(&self, ctx: JobContext, stream: UnixStream) -> ServeFuture<'_> {
        self.0.serve(ctx, stream)
    }
}

/// What the runner needs to build and register the broker of a claimed job.
pub struct BrokerWiring {
    registry: PerJob<DynBroker>,
    launcher: AgentLauncher,
    host: String,
    /// Used only by a runner with no credential book. With a book, each job's token is its
    /// owner's held GitHub credential and this value is ignored.
    token: String,
    redactor: Redactor,
}

impl BrokerWiring {
    /// The broker settings of a daemon: the registry the job socket reads, the launcher kind,
    /// the token host, its token and the redactor.
    #[must_use]
    pub const fn new(
        registry: PerJob<DynBroker>,
        launcher: AgentLauncher,
        host: String,
        token: String,
        redactor: Redactor,
    ) -> Self {
        Self {
            registry,
            launcher,
            host,
            token,
            redactor,
        }
    }
}

impl<R: Reporter + Send + Sync + 'static> DaemonRunner<R> {
    #[cfg(test)]
    pub(crate) fn timing_enabled(&self) -> bool {
        self.agent.timing_enabled()
    }

    /// A runner over `workspace` and `agent`, for the box named `box_name`.
    #[must_use]
    pub fn new(workspace: Workspace, agent: AgentRunner<R>, box_name: &str) -> Self {
        Self {
            workspace,
            agent: Arc::new(agent),
            box_name: box_name.to_owned(),
            broker: None,
            asks: None,
            credentials: None,
            environment: None,
            delivery: None,
            repo_hosts: None,
        }
    }

    /// Admits the Forgejo repository host a job's credentials name through `admit`, once they
    /// are held and checked, and withdraws it when the job ends on any path. Without it a
    /// Forgejo host is admitted nowhere.
    #[must_use]
    pub fn with_repo_hosts(mut self, admit: RepoHostAdmit) -> Self {
        self.repo_hosts = Some(admit);
        self
    }

    /// Fetches the credentials of each job into `book` once its profile is loaded and before
    /// its workspace is prepared, and fails the job with the fixed reason when the fetch fails.
    /// The caller also adds [`CredentialBook::end_hook`] to the runner's job end hooks, so the
    /// credentials drop on every end path.
    #[must_use]
    pub fn with_credentials(mut self, book: Arc<CredentialBook>) -> Self {
        if let Some(agent) = Arc::get_mut(&mut self.agent) {
            agent.credentials = Some(Arc::clone(&book));
        }
        self.credentials = Some(book);
        self
    }

    /// Fetches the Environment secrets of each pinned job through `client` once its credentials
    /// are held and before its workspace is prepared, and fails the job with
    /// [`ERR_ENV_DENIED`] when the fetch fails. A job with no pin makes no call. A pinned job on
    /// a runner without a client fails the same way.
    #[must_use]
    pub fn with_environment(mut self, client: Arc<EnvironmentClient>) -> Self {
        self.environment = Some(client);
        self
    }

    /// Hands each fetched environment to `delivery`, which the systemd launcher writes into the
    /// run dir before the unit starts. The caller also adds [`EnvDelivery::end_hook`] to the
    /// runner's job end hooks, so the tree is shredded and the values dropped on every end path.
    /// Without it the runner holds the values for the job and delivers none.
    #[must_use]
    pub fn with_delivery(mut self, delivery: Arc<EnvDelivery>) -> Self {
        self.delivery = Some(delivery);
        self
    }

    /// The workspace of `job`: this runner's, keyed to the job's user so two users of one repo
    /// never share a mirror. With a credential book, its mirror fetch carries the job
    /// owner's GitHub token and its git output scrubs the job's credentials. Without one, the
    /// workspace keeps the credential it was built with.
    fn workspace_for(&self, job: &Job) -> Workspace {
        let workspace = self.workspace.clone().with_owner(job_owner(job));
        let Some(book) = &self.credentials else {
            return workspace;
        };
        let forgejo = book.get(&job.job_id).and_then(|held| {
            held.hosts()
                .first()
                .filter(|entry| entry.kind() == HostKind::Forgejo)
                .and_then(|entry| entry.host().map(str::to_owned))
        });
        let (workspace, source) = match forgejo {
            Some(host) => (
                workspace.with_job_host(&host),
                self.agent.token_source_for(&job.job_id, &host),
            ),
            None => (workspace, self.agent.token_source(&job.job_id)),
        };
        workspace
            .with_token_source(self.agent.config.askpass_bin.clone(), source)
            .with_redactor(self.agent.job_redactor(&job.job_id).as_ref().clone())
    }

    /// Holds the job's credentials, checks that they name the job repository host and no other,
    /// and admits that host when it is a Forgejo host. The returned guards withdraw the
    /// admission when dropped, so the caller holds them for the whole job.
    ///
    /// A reply whose entries do not match the repository host fails the job and revokes the
    /// held token. A reply with no entries comes from a server that predates them and is not
    /// checked. A refresh keeps the host set of the first fetch, so it needs no second check.
    async fn fetch_credentials(
        &self,
        job: &Job,
        mut shutdown: Shutdown,
    ) -> Result<Vec<RepoHostGuard>, RunError> {
        let Some(book) = &self.credentials else {
            return Ok(Vec::new());
        };
        let has_login = matches!(self.agent.login_dir(job), Ok(Some(_)));
        if job.kind() != JobKind::Judge && !has_login {
            tracing::warn!(reason = ERR_NO_AGENT, "job credentials refused");
            self.agent.fail_job(job, ERR_NO_AGENT).await;
            return Err(RunError);
        }
        let work = book.fetch(&job.job_id, job.attempt, &self.box_name);
        let guarded = tokio::select! {
            guarded = self.agent.keep_alive(job, work) => guarded,
            () = shutdown.requested() => {
                self.agent.fail_job(job, ERR_SHUTDOWN).await;
                return Err(RunError);
            }
        };
        match guarded {
            Ok(Ok(held)) => {
                let repo_host = repo_ref(&job.repo).map(|repo| repo.host().as_str().to_owned());
                if !held.hosts().is_empty()
                    && let Err(failure) = held.check_job_host(repo_host.as_deref())
                {
                    book.end(&job.job_id);
                    tracing::warn!(reason = failure.reason(), "job credentials refused");
                    self.agent.fail_job(job, failure.reason()).await;
                    return Err(RunError);
                }
                let Ok(guards) = self.admit_repo_host(&job.job_id, &held) else {
                    book.end(&job.job_id);
                    tracing::warn!(reason = ERR_REPO_HOST, "job credentials refused");
                    self.agent.fail_job(job, ERR_REPO_HOST).await;
                    return Err(RunError);
                };
                self.agent.adopt_credentials(&job.job_id, &held);
                Ok(guards)
            }
            Ok(Err(failure)) => {
                tracing::warn!(reason = failure.reason(), "job credentials refused");
                self.agent.fail_job(job, failure.reason()).await;
                Err(RunError)
            }
            Err(Interrupt::Cancelled) => {
                self.agent.cancel_job(job).await;
                Err(RunError)
            }
            Err(_) => Err(RunError),
        }
    }

    /// The guards that admit the Forgejo host of `held` in the egress and fetch services. Empty
    /// for a `github.com` entry, a file repository entry, a reply with no entries and a runner
    /// with no admit hook.
    ///
    /// # Errors
    ///
    /// [`AdmissionError`] when the entry is not an admissible host.
    fn admit_repo_host(
        &self,
        job_id: &str,
        held: &JobCredentials,
    ) -> Result<Vec<RepoHostGuard>, AdmissionError> {
        let Some(entry) = held
            .hosts()
            .first()
            .filter(|entry| entry.kind() == HostKind::Forgejo)
        else {
            return Ok(Vec::new());
        };
        let Some(host) = entry.host() else {
            return Ok(Vec::new());
        };
        let admission = RepoHostAdmission::new(host, entry.allow_private(), entry.approved_ips())?;
        Ok(self
            .repo_hosts
            .as_ref()
            .map_or_else(Vec::new, |admit| admit(job_id, admission)))
    }

    async fn require_setup(
        &self,
        job: &Job,
        environment: Option<&ReleasedEnvironment>,
    ) -> Result<(), RunError> {
        if environment.is_some_and(|held| !held.scripts().is_empty()) && !self.agent.has_setup() {
            tracing::warn!(reason = ERR_SETUP_UNAVAILABLE, "job environment refused");
            self.agent
                .fail_job_in(job, PHASE_SETUP, ERR_SETUP_UNAVAILABLE)
                .await;
            return Err(RunError);
        }
        Ok(())
    }

    async fn fetch_environment(
        &self,
        job: &Job,
        mut shutdown: Shutdown,
    ) -> Result<Option<ReleasedEnvironment>, RunError> {
        if !job.has_environment {
            return Ok(None);
        }
        let Some(client) = &self.environment else {
            tracing::warn!(reason = ERR_ENV_DENIED, "job environment refused");
            self.agent.fail_job(job, ERR_ENV_DENIED).await;
            return Err(RunError);
        };
        let work = client.fetch(&job.job_id, job.attempt, &self.box_name);
        let guarded = tokio::select! {
            guarded = self.agent.keep_alive(job, work) => guarded,
            () = shutdown.requested() => {
                self.agent.fail_job(job, ERR_SHUTDOWN).await;
                return Err(RunError);
            }
        };
        match guarded {
            Ok(Ok(held)) => {
                self.agent.adopt_environment(job, &held);
                Ok(Some(held))
            }
            Ok(Err(denied)) => {
                tracing::warn!(reason = denied.reason(), "job environment refused");
                self.agent.fail_job(job, denied.reason()).await;
                Err(RunError)
            }
            Err(Interrupt::Cancelled) => {
                self.agent.cancel_job(job).await;
                Err(RunError)
            }
            Err(_) => Err(RunError),
        }
    }

    /// Registers the broker of each job in `wiring` before its agent launches.
    #[must_use]
    pub fn with_broker(mut self, wiring: BrokerWiring) -> Self {
        self.broker = Some(wiring);
        self
    }

    /// Registers the ask service of each job in `wiring` before its agent launches.
    #[must_use]
    pub fn with_asks(mut self, wiring: AskWiring) -> Self {
        self.asks = Some(wiring);
        self
    }

    async fn load_profile(&self, job: &Job, mut shutdown: Shutdown) -> Result<(), RunError> {
        let work = self.agent.load_profile(job, &self.box_name);
        let guarded = tokio::select! {
            guarded = self.agent.keep_alive(job, work) => guarded,
            () = shutdown.requested() => {
                self.agent.fail_job(job, ERR_SHUTDOWN).await;
                return Err(RunError);
            }
        };
        match guarded {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                tracing::warn!(reason = err.reason(), "job profile refused");
                self.agent.fail_job(job, err.reason()).await;
                Err(RunError)
            }
            Err(Interrupt::Cancelled) => {
                self.agent.cancel_job(job).await;
                Err(RunError)
            }
            Err(_) => Err(RunError),
        }
    }

    async fn preflight_tools(&self, job: &Job, mut shutdown: Shutdown) -> Result<(), RunError> {
        let work = self.agent.preflight_tools(job);
        let guarded = tokio::select! {
            guarded = self.agent.keep_alive(job, work) => guarded,
            () = shutdown.requested() => {
                self.agent.fail_job(job, ERR_SHUTDOWN).await;
                return Err(RunError);
            }
        };
        match guarded {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => {
                self.agent.fail_job(job, reason).await;
                Err(RunError)
            }
            Err(Interrupt::Cancelled) => {
                self.agent.cancel_job(job).await;
                Err(RunError)
            }
            Err(_) => Err(RunError),
        }
    }

    async fn load_judge(&self, job: &Job, mut shutdown: Shutdown) -> Result<PathBuf, RunError> {
        let work = self.agent.load_judge(job, &self.box_name);
        let guarded = tokio::select! {
            guarded = self.agent.keep_alive(job, work) => guarded,
            () = shutdown.requested() => {
                self.agent.fail_job(job, ERR_SHUTDOWN).await;
                return Err(RunError);
            }
        };
        match guarded {
            Ok(Ok(dir)) => Ok(dir),
            Ok(Err(err)) => {
                tracing::warn!(reason = err.reason(), "judge transcript refused");
                self.agent.fail_job(job, err.reason()).await;
                Err(RunError)
            }
            Err(Interrupt::Cancelled) => {
                self.agent.cancel_job(job).await;
                Err(RunError)
            }
            Err(_) => Err(RunError),
        }
    }

    async fn run_judge(&self, job: &Job, shutdown: Shutdown) -> Result<(), RunError> {
        if let Err(stop) = self.load_profile(job, shutdown.clone()).await {
            self.agent.clear_profile(job);
            return Err(stop);
        }
        let dir = match self.load_judge(job, shutdown.clone()).await {
            Ok(dir) => dir,
            Err(stop) => {
                self.agent.clear_judge(job);
                self.agent.clear_profile(job);
                return Err(stop);
            }
        };
        let outcome = self.agent.run(job, &dir, shutdown).await;
        let result = match outcome {
            Ok(AgentOutcome::Succeeded) => {
                self.agent.finish_judge(job).await;
                Ok(())
            }
            Ok(other) => {
                tracing::info!(outcome = ?other, "judge ended without a verdict");
                Ok(())
            }
            Err(stop) => Err(stop),
        };
        self.agent.clear_judge(job);
        self.agent.clear_profile(job);
        result
    }

    async fn prepare(&self, job: &Job, mut shutdown: Shutdown) -> Result<PathBuf, RunError> {
        let workspace = self.workspace_for(job);
        let work = self.agent.timed_clone(
            job,
            tokio::time::timeout(
                self.agent.prepare_timeout(),
                workspace.prepare(&job.job_id, &job.repo, crate::resume::start_ref(job)),
            ),
        );
        let guarded = tokio::select! {
            guarded = self.agent.keep_alive(job, work) => guarded,
            () = shutdown.requested() => {
                self.agent.fail_job(job, ERR_SHUTDOWN).await;
                return Err(RunError);
            }
        };
        match guarded {
            Ok(Ok(Ok(checkout))) => Ok(checkout.path),
            Ok(Ok(Err(err))) => {
                tracing::warn!(
                    error = %err,
                    detail = err.detail().unwrap_or_default(),
                    "job workspace could not be prepared"
                );
                self.agent.fail_job(job, ERR_WORKSPACE).await;
                Err(RunError)
            }
            Ok(Err(_)) => {
                tracing::warn!("job workspace preparation timed out");
                self.agent.fail_job(job, ERR_PREPARE_TIMEOUT).await;
                Err(RunError)
            }
            Err(Interrupt::Cancelled) => {
                self.agent.cancel_job(job).await;
                Err(RunError)
            }
            Err(_) => Err(RunError),
        }
    }

    async fn execute(&self, job: &Job, path: &Path, shutdown: Shutdown) -> Result<(), RunError> {
        let outcome = self.agent.run(job, path, shutdown.clone()).await?;
        if matches!(outcome, AgentOutcome::Succeeded) {
            self.agent.finish(job, path, shutdown).await?;
        } else {
            tracing::info!(outcome = ?outcome, "job ended without a publish step");
        }
        Ok(())
    }
}

impl<R: Reporter + Send + Sync + 'static> DaemonRunner<R> {
    /// Builds the broker of `job` and registers it before the agent launches.
    ///
    /// Only the systemd launcher gets one: the direct launcher refuses the job socket, so
    /// nothing is built, no scratch dir is made, and the decision is logged. A failure fails the
    /// job with a fixed message; the detail only goes to the log.
    async fn register_broker(&self, job: &Job, cwd: &Path) -> Result<(), RunError> {
        let Some(wiring) = &self.broker else {
            return Ok(());
        };
        if wiring.launcher != AgentLauncher::Systemd {
            tracing::info!("no job broker: the direct launcher serves no job socket");
            return Ok(());
        }
        match self.build_broker(wiring, job, cwd) {
            Ok(()) => Ok(()),
            Err(detail) => {
                tracing::warn!(detail, "job broker could not be set up");
                self.agent.fail_job(job, ERR_BROKER).await;
                Err(RunError)
            }
        }
    }

    /// Registers the ask service of `job` before the agent launches. A failure fails the job
    /// with a fixed message; the detail only goes to the log.
    async fn register_asks(&self, job: &Job) -> Result<(), RunError> {
        let Some(wiring) = &self.asks else {
            return Ok(());
        };
        let identity = AskIdentity {
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            box_name: self.box_name.clone(),
        };
        match wiring.register(identity, &self.agent.job_redactor(&job.job_id)) {
            Ok(()) => Ok(()),
            Err(detail) => {
                tracing::warn!(detail, "job ask service could not be set up");
                self.agent.fail_job(job, ERR_ASKS).await;
                Err(RunError)
            }
        }
    }

    /// The hosts `job` may reach: with a credential book, the entries the server sent for it;
    /// without one, or when the reply names none, `github.com` when it is the wiring's host and
    /// nothing else.
    fn host_policies(&self, wiring: &BrokerWiring, job: &Job) -> Vec<HostPolicy> {
        let legacy = || {
            if !is_legacy_github_host(&wiring.host) {
                return Vec::new();
            }
            HostName::normalise(&wiring.host)
                .ok()
                .map(|host| HostPolicy::new(host, HostKind::Github, Vec::new()))
                .into_iter()
                .collect()
        };
        self.credentials.as_ref().map_or_else(legacy, |book| {
            book.get(&job.job_id).map_or_else(Vec::new, |held| {
                if held.hosts().is_empty() {
                    return legacy();
                }
                held.hosts()
                    .iter()
                    .filter_map(HostPolicy::from_entry)
                    .collect()
            })
        })
    }

    /// The `pr_checks` executor of `job` over `forge`. With a credential book it resolves the
    /// token the job holds for the repo host through [`TokenSource`] on every call, so a refresh
    /// between two calls never leaves it with a revoked token. Without one it keeps the wiring's
    /// token.
    fn checks_over<F: ForgeApi>(
        &self,
        forge: F,
        repo: RepoRef,
        wiring: &BrokerWiring,
        job: &Job,
    ) -> ApiChecks<F> {
        let host = repo.host().as_str().to_owned();
        let checks = ApiChecks::new(forge, repo, &job.base_ref, wiring.token.clone());
        if self.credentials.is_some() {
            checks.with_token_source(self.agent.token_source_for(&job.job_id, &host))
        } else {
            checks
        }
    }

    /// The `pr_checks` executor of `job`: the adapter of the repo host's kind. `None` when the
    /// repo is no `https` URL or its host has no policy, and then every `pr_checks` call gets the
    /// broker's fixed error.
    fn api_checks(
        &self,
        wiring: &BrokerWiring,
        job: &Job,
    ) -> Option<ApiChecks<HostApi<PinnedHttp, NoGit>>> {
        let repo = repo_ref(&job.repo)?;
        let forges = Forges::new(self.host_policies(wiring, job));
        match forges.for_host(repo.host().as_str()) {
            Ok(forge) => Some(self.checks_over(forge, repo, wiring, job)),
            Err(error) => {
                tracing::warn!(%error, "no forge adapter for the job repo host");
                None
            }
        }
    }

    /// The push, pull request and fetch forge of `job`: the adapter of the repo host's kind over a
    /// pinned client. With a credential book it resolves the token the job holds for the repo
    /// host through [`TokenSource`] on every call. `None` when the repo is no `https` URL or its
    /// host has no policy, and then those broker calls get the fixed error.
    fn job_forge(&self, wiring: &BrokerWiring, job: &Job) -> Option<JobForge<PinnedHttp>> {
        let repo = repo_ref(&job.repo)?;
        let host = repo.host().as_str().to_owned();
        let forges = Forges::new(self.host_policies(wiring, job));
        let http = match forges.http_for(&host) {
            Ok(http) => http,
            Err(error) => {
                tracing::warn!(%error, "no forge adapter for the job repo host");
                return None;
            }
        };
        let forge = JobForge::new(forges, http, repo, &job.base_ref, wiring.token.clone());
        Some(if self.credentials.is_some() {
            forge.with_token_source(self.agent.token_source_for(&job.job_id, &host))
        } else {
            forge
        })
    }

    fn build_broker(&self, wiring: &BrokerWiring, job: &Job, cwd: &Path) -> Result<(), String> {
        self.workspace
            .create_broker_scratch(&job.job_id)
            .map_err(|err| err.to_string())?;
        let git = PublishGit::new(
            Arc::clone(&self.agent),
            job.clone(),
            cwd.to_path_buf(),
            MirrorGit::new(self.workspace_for(job), job),
            self.job_forge(wiring, job),
        );
        let gh = PublishGh::new(
            Arc::clone(&self.agent),
            job.clone(),
            self.api_checks(wiring, job),
            self.job_forge(wiring, job),
        );
        let redactor = wiring
            .redactor
            .merged(&self.agent.job_redactor(&job.job_id));
        let broker =
            Broker::new(wiring.launcher, job, git, gh, redactor).map_err(|err| err.to_string())?;
        wiring
            .registry
            .register(&job.job_id, Arc::new(DynBroker(Box::new(broker))))
            .map_err(|err| format!("{err:?}"))
    }
}

impl<R: Reporter + Send + Sync + 'static> JobRunner for DaemonRunner<R> {
    async fn run(&self, job: Job, shutdown: Shutdown) -> Result<(), RunError> {
        let _ended = self.agent.end_guard(&job);
        if crate::agent::is_removed(&job.agent) {
            tracing::warn!(reason = ERR_NO_AGENT, "job names a removed agent");
            self.agent.fail_job(&job, ERR_NO_AGENT).await;
            return Err(RunError);
        }
        if crate::agent::resolve(&job.agent).is_none() {
            tracing::warn!("job names an unsupported agent");
            self.agent
                .fail_job(&job, crate::agent::ERR_UNKNOWN_AGENT)
                .await;
            return Err(RunError);
        }
        if job.kind() == JobKind::Judge {
            return self.run_judge(&job, shutdown).await;
        }
        if let Err(stop) = self.load_profile(&job, shutdown.clone()).await {
            self.agent.clear_profile(&job);
            return Err(stop);
        }
        if let Err(stop) = self.preflight_tools(&job, shutdown.clone()).await {
            self.agent.clear_profile(&job);
            return Err(stop);
        }
        let _admitted = match self.fetch_credentials(&job, shutdown.clone()).await {
            Ok(guards) => guards,
            Err(stop) => {
                self.agent.clear_profile(&job);
                return Err(stop);
            }
        };
        let environment = match self.fetch_environment(&job, shutdown.clone()).await {
            Ok(held) => held,
            Err(stop) => {
                self.agent.clear_profile(&job);
                return Err(stop);
            }
        };
        if let Err(stop) = self.require_setup(&job, environment.as_ref()).await {
            self.agent.clear_profile(&job);
            return Err(stop);
        }
        let _environment = match (&self.delivery, environment) {
            (Some(delivery), Some(held)) => {
                delivery.hold(&job.job_id, held);
                None
            }
            (_, held) => held,
        };
        let result = match self.prepare(&job, shutdown.clone()).await {
            Ok(path) => match self.register_broker(&job, &path).await {
                Ok(()) => match self.register_asks(&job).await {
                    Ok(()) => self.execute(&job, &path, shutdown).await,
                    Err(stop) => Err(stop),
                },
                Err(stop) => Err(stop),
            },
            Err(stop) => Err(stop),
        };
        self.agent.clear_profile(&job);
        if self.workspace.remove(&job.job_id, &job.repo).await.is_err() {
            tracing::warn!("job workspace could not be removed");
        }
        result
    }
}

fn agent_binaries(config: &Config) -> RunConfig {
    let mut run = RunConfig::new(&config.claude_bin, config.disposable);
    run.gh_bin.clone_from(&config.gh_bin);
    run.model_allowlist.clone_from(&config.model_allowlist);
    run
}

fn job_gid(config: &Config) -> Result<Option<u32>, Error> {
    let Some(spec) = config.job_group.as_deref() else {
        return Ok(None);
    };
    let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
    group_id(spec, &groups)
        .map(Some)
        .ok_or(Error::InvalidValue {
            name: "job_group",
            value: spec.to_owned(),
        })
}

pub(crate) fn login_access(config: &Config) -> Result<Option<crate::login::LoginAccess>, Error> {
    if config.login.access.is_some() {
        return Ok(config.login.access);
    }
    let Some(group) = config.login.group.as_deref() else {
        return Ok(None);
    };
    let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
    let passwd = std::fs::read(crate::shell::PASSWD_PATH).unwrap_or_default();
    let fleetd_uid = rustix::process::geteuid().as_raw();
    crate::login::LoginAccess::resolve(group, &config.login.user, &groups, &passwd, fleetd_uid)
        .map(Some)
        .map_err(|err| match err {
            crate::login::AccessError::Group => Error::InvalidValue {
                name: "login_group",
                value: group.to_owned(),
            },
            _ => Error::InvalidValue {
                name: "login_user",
                value: config.login.user.clone(),
            },
        })
}

pub(crate) fn login_status_runner(
    config: &Config,
    access: crate::login::LoginAccess,
    root: &Path,
) -> Result<crate::login_status::StatusRunner, Error> {
    use crate::login_status::{StatusAccount, StatusRunner, SystemdStatus};
    if config.agent_launcher != AgentLauncher::Systemd {
        return Ok(StatusRunner::Local {
            claude_bin: config.claude_bin.clone(),
        });
    }
    let user = config.login.status_user.as_str();
    let passwd = std::fs::read(crate::shell::PASSWD_PATH).unwrap_or_default();
    let fleetd_uid = rustix::process::geteuid().as_raw();
    let account =
        StatusAccount::resolve(user, &passwd, fleetd_uid).map_err(|_| Error::InvalidValue {
            name: "login_status_user",
            value: user.to_owned(),
        })?;
    Ok(StatusRunner::Systemd(SystemdStatus {
        systemd_run: PathBuf::from(crate::login_status::SYSTEMD_RUN_BIN),
        systemctl: config.systemctl_path.clone(),
        exe: PathBuf::from(crate::refresher::FLEETD_BIN),
        claude_bin: config.claude_bin.clone(),
        root: root.to_path_buf(),
        account,
        access,
    }))
}

/// The probe of a login as the job account (ADR-0135), `None` without the systemd launcher or a
/// `job_user`.
///
/// # Errors
///
/// [`Error::InvalidValue`] when `job_user` is root, fleetd's own user or unknown.
pub(crate) fn login_job_check_runner(
    config: &Config,
    access: crate::login::LoginAccess,
    root: &Path,
) -> Result<Option<crate::login_status::StatusRunner>, Error> {
    use crate::login_status::{StatusAccount, StatusRunner, SystemdJobCheck};
    let (AgentLauncher::Systemd, Some(user)) = (config.agent_launcher, config.job_user.as_deref())
    else {
        return Ok(None);
    };
    let passwd = std::fs::read(crate::shell::PASSWD_PATH).unwrap_or_default();
    let fleetd_uid = rustix::process::geteuid().as_raw();
    let account =
        StatusAccount::resolve(user, &passwd, fleetd_uid).map_err(|_| Error::InvalidValue {
            name: "job_user",
            value: user.to_owned(),
        })?;
    Ok(Some(StatusRunner::JobCheck(SystemdJobCheck {
        systemd_run: PathBuf::from(crate::login_status::SYSTEMD_RUN_BIN),
        systemctl: config.systemctl_path.clone(),
        exe: PathBuf::from(crate::refresher::FLEETD_BIN),
        root: root.to_path_buf(),
        account,
        access,
    })))
}

/// The login refresh of a box that runs Login Jobs (ADR-0123, ADR-0133), `None` without a logins
/// root or `login_access`.
fn login_refresh(
    config: &Config,
    run: &RunConfig,
) -> Result<Option<Arc<dyn crate::auth_signal::LoginRefresh>>, Error> {
    use crate::login_status::StatusAccount;
    use crate::refresher::{ChildRunner, FLEETD_BIN, Refresher, SystemdRefresh};
    let (Some(access), Some(_)) = (run.login_access, run.logins_dir.as_deref()) else {
        return Ok(None);
    };
    let runner = if config.agent_launcher == AgentLauncher::Systemd {
        let user = config.login.status_user.as_str();
        let passwd = std::fs::read(crate::shell::PASSWD_PATH).unwrap_or_default();
        let account = StatusAccount::resolve(user, &passwd, rustix::process::geteuid().as_raw())
            .map_err(|_| Error::InvalidValue {
                name: "login_status_user",
                value: user.to_owned(),
            })?;
        ChildRunner::Systemd(SystemdRefresh {
            systemd_run: PathBuf::from(crate::login_status::SYSTEMD_RUN_BIN),
            systemctl: config.systemctl_path.clone(),
            exe: PathBuf::from(FLEETD_BIN),
            claude_bin: config.claude_bin.clone(),
            account,
            access,
        })
    } else {
        let scratch_root = local_scratch_root(config);
        crate::login_refresh::sweep_private(&scratch_root);
        ChildRunner::Local {
            exe: std::env::current_exe().map_err(|_| Error::InvalidValue {
                name: "login_refresh_exe",
                value: String::new(),
            })?,
            claude_bin: config.claude_bin.clone(),
            scratch_root,
        }
    };
    Ok(Some(Arc::new(Refresher::new(runner))))
}

/// The scratch root of the local refresh runner: `login-refresh` under the first
/// `STATE_DIRECTORY` entry, else under the jobs directory. The child refuses a root that is not
/// private to the box user.
fn local_scratch_root(config: &Config) -> PathBuf {
    std::env::var("STATE_DIRECTORY")
        .ok()
        .and_then(|raw| {
            raw.split(':')
                .next()
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from(&config.jobs_dir))
        .join("login-refresh")
}

fn env_delivery(config: &Config, job_gid: Option<u32>) -> Result<Option<Arc<EnvDelivery>>, Error> {
    if config.agent_launcher != AgentLauncher::Systemd {
        return Ok(None);
    }
    let owner = Owner {
        uid: config.job_uid,
        gid: job_gid,
    };
    EnvDelivery::new(Path::new(DEFAULT_RUN_DIR), owner, Arc::new(StatfsCheck))
        .map(|delivery| Some(Arc::new(delivery)))
        .map_err(|err| Error::InvalidValue {
            name: "run_dir",
            value: err.to_string(),
        })
}

fn apply_limits(run: &mut RunConfig, config: &Config) {
    run.max_turns = config.max_turns;
    run.max_budget_usd = config.max_budget_usd;
    run.timeout = config.agent_timeout;
    run.ci_deadline = config.ci_deadline;
}

fn job_workspace(config: &Config, run: &mut RunConfig) -> Workspace {
    let mut policy = RepoPolicy::new(config.repo_hosts.iter().cloned())
        .with_token_host(config.token_host.clone());
    if config.allow_file_repos {
        policy = policy.with_file_repos();
    }
    run.repo_policy = policy.clone();
    Workspace::new(PathBuf::from(&config.jobs_dir))
        .with_policy(policy)
        .with_job_group(run.job_gid)
}

/// Env var that allows a plain `http` `FLEET_SERVER_URL` off loopback. Set it to `1`.
pub(crate) const ALLOW_PLAINTEXT_ENV: &str = "FLEETD_ALLOW_PLAINTEXT_CREDENTIALS";

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether the credential channel may use `url`: `https`, or `http` to a loopback host, or
/// `http` with `opt_in`. The host is the URI authority host, so userinfo, a path or a
/// lookalike label never counts as loopback. Anything that does not parse is refused.
pub(crate) fn credential_channel_allowed(url: &str, opt_in: bool) -> bool {
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    match uri.scheme_str() {
        Some("https") => true,
        Some("http") => opt_in || uri.host().is_some_and(is_loopback_host),
        _ => false,
    }
}

struct BookRecorder(Arc<FeedBook>);

impl FetchRecorder for BookRecorder {
    fn record(&self, job_id: &str, url: &str, phase: FetchPhase) -> Result<(), FetchRecordError> {
        self.0.record(job_id, url, phase)
    }
}

/// What [`job_services`] builds: the services and the hook that clears their per-job state.
pub struct JobServices<R = SystemResolver, D = TcpDialer> {
    /// The services by handshake name.
    pub services: Services,
    /// The hook the runner fires when a job ends.
    pub end: JobEnd,
    /// The registry behind the `Broker` service, filled at claim time.
    pub broker: PerJob<DynBroker>,
    /// The registry behind the `Ask` service, filled at claim time.
    pub asks: PerJob<AskService>,
    /// The open-ask gates the agent runner reads.
    pub gates: AskGates,
    /// The egress proxy behind the `EgressProxy` service.
    pub proxy: Arc<ConnectProxy<R, D>>,
    /// Admits a Job repository host in the egress proxy and the fetch service.
    pub admit: RepoHostAdmit,
}

/// The services every Job socket of this daemon offers, built once and shared by all sockets.
///
/// `Fetch` is a [`FetchService`] over the config's policy and caps, system DNS and plain TCP,
/// recording through `feeds`. `EgressProxy` is a [`ConnectProxy`] over the config's
/// `egress_allow` list (the model API host is allowed to a job never narrowed) with the system
/// resolver and dialer, so every dial is pinned to an address that passed
/// `netguard::is_public_address`.
/// Both key their per-job state by the job id of the socket, never by the client. The `end`
/// hook of the result calls [`ConnectProxy::set_job_hosts`] before the agent starts and
/// [`FetchService::forget`] and [`ConnectProxy::forget`] when the job ends, so the
/// runner passes it to [`AgentRunner::with_job_end`] and a job id reused later starts at zero.
/// `Broker` is a [`PerJob`] registry the runner fills at claim time ([`DaemonRunner`]); the
/// `end` hook unregisters the job id from it and removes the job's broker scratch dir, so a
/// connection after the job ended finds no broker. The direct launcher refuses a socket and
/// drops these in [`select_launcher`].
#[must_use]
pub(crate) fn job_services(config: &Config, feeds: &Arc<FeedBook>) -> JobServices {
    job_services_with(
        config,
        feeds,
        SystemResolver,
        TcpDialer,
        webpki_tls_config(),
    )
}

/// [`job_services`] over an injected resolver, dialer and TLS client config.
///
/// The fetch and egress guards stay in force: every address the resolver returns still has to
/// pass `netguard::is_public_address`, so a test fakes the lookup and the connect, never the
/// guard. Exposed for the integration test of the live wiring.
#[doc(hidden)]
#[must_use]
pub fn job_services_with<R, D>(
    config: &Config,
    feeds: &Arc<FeedBook>,
    resolver: R,
    dialer: D,
    tls: Arc<ClientConfig>,
) -> JobServices<R, D>
where
    R: Resolver + Clone + 'static,
    D: Dialer + Clone + 'static,
{
    let fetcher = Fetcher::new(
        config.fetch_policy.clone(),
        config.fetch_caps,
        resolver.clone(),
        dialer.clone(),
        tls,
    );
    let fetch = Arc::new(FetchService::new(
        config.fetch_policy.clone(),
        config.fetch_caps,
        MAX_CONCURRENT_FETCHES,
        fetcher,
        BookRecorder(Arc::clone(feeds)),
    ));
    let proxy = Arc::new(
        ConnectProxy::new(
            config.egress_allow.clone(),
            ProxyLimits::default(),
            resolver,
            dialer,
        )
        .with_observe(config.egress_observe),
    );
    let mut services = Services::new();
    let end = JobEnd::new()
        .on_hosts({
            let proxy = Arc::clone(&proxy);
            move |job_id, hosts| {
                proxy.set_job_hosts(job_id, hosts);
            }
        })
        .on_end({
            let fetch = Arc::clone(&fetch);
            move |job_id| fetch.forget(job_id)
        })
        .on_end({
            let proxy = Arc::clone(&proxy);
            move |job_id| proxy.forget(job_id)
        });
    let admit: RepoHostAdmit = {
        let fetch = Arc::clone(&fetch);
        let proxy = Arc::clone(&proxy);
        Arc::new(move |job_id, admission| {
            vec![
                proxy.admit_repo_host(job_id, admission.clone()),
                fetch.admit_repo_host(job_id, admission),
            ]
        })
    };
    let broker = PerJob::new();
    let asks = PerJob::new();
    let gates = AskGates::new();
    let end = end.unregistering(asks.clone()).on_end({
        let gates = gates.clone();
        move |job_id| gates.forget(job_id)
    });
    let jobs_dir = PathBuf::from(&config.jobs_dir);
    let end = end.unregistering(broker.clone()).on_end(move |job_id| {
        if let Some(scratch) = broker_scratch_path(&jobs_dir, job_id) {
            let _ = std::fs::remove_dir_all(scratch);
        }
    });
    services.insert(ServiceName::Broker, Arc::new(broker.clone()));
    services.insert(ServiceName::Fetch, fetch);
    services.insert(ServiceName::EgressProxy, Arc::new(Arc::clone(&proxy)));
    if config.ask_enabled {
        services.insert(ServiceName::Ask, Arc::new(asks.clone()));
    }
    JobServices {
        services,
        end,
        broker,
        asks,
        gates,
        proxy,
        admit,
    }
}

/// The [`RunConfig`] of a box: the binaries, the job dirs, the login pool and the limits.
fn run_config(
    config: &Config,
    env: &dyn Fn(&str) -> Option<String>,
    busy_logins: crate::login::BusyLogins,
) -> Result<RunConfig, Error> {
    let mut run = agent_binaries(config);
    run.jobs_dir = Some(config.jobs_dir.clone());
    run.baked_rust = Some(PathBuf::from(crate::tools::BAKED_RUST_DIR)).filter(|dir| dir.is_dir());
    run.job_gid = job_gid(config)?;
    run.login_access = login_access(config)?;
    run.busy_logins = busy_logins;
    run.logins_dir = env(crate::login::LOGINS_DIR_ENV)
        .filter(|root| !root.is_empty())
        .map(PathBuf::from);
    apply_limits(&mut run, config);
    run.env_passthrough
        .clone_from(&config.agent_env_passthrough);
    if let Some(dir) = &config.agent_config_dir {
        run.bundle = Bundle::from_dir(dir).map_err(|err| Error::InvalidValue {
            name: "agent_config_dir",
            value: err.to_string(),
        })?;
    }
    Ok(run)
}

/// The ask wiring of a box: `None` unless `ask_enabled` is set and the launcher is systemd, the
/// only launcher that serves a job socket.
fn ask_wiring(
    config: &Config,
    (asks, gates): (&PerJob<AskService>, &AskGates),
    channel: &Channel,
    token: &Token,
    redactor: &Redactor,
) -> Result<Option<AskWiring>, Error> {
    if !config.ask_enabled || config.agent_launcher != AgentLauncher::Systemd {
        return Ok(None);
    }
    let backend = GrpcAskBackend::new(channel.clone(), token)?;
    Ok(Some(AskWiring::new(
        asks.clone(),
        gates.clone(),
        Arc::new(backend),
        redactor.clone(),
    )))
}

/// The tool pre-flight of a box: `None` without `tool_cache_uid` and without a `[mise]` table, so
/// every tool profile fails with the fixed message. With `tool_cache_uid` alone, or with the
/// table and the uid, it reads the cache `/var/lib/fleet/tools` as that uid and installs misses
/// through [`select_tool_installer`], which exists only
/// with the systemd launcher.
///
/// # Errors
///
/// Fails when `[mise]` is set and `tool_cache_uid` is not.
pub(crate) fn tool_preflight(
    config: &Config,
    job_gid: Option<u32>,
    services: Services,
    hosts: Option<HostsHook>,
) -> Result<Option<ToolPreflight>, Error> {
    let Some(owner) = config.tool_cache_owner()? else {
        return Ok(None);
    };
    let preflight = ToolPreflight::new(ToolCache::new(TOOL_CACHE_ROOT, owner));
    Ok(Some(
        match select_tool_installer(config, job_gid, services, hosts) {
            Some(installer) => preflight.with_installer(installer),
            None => preflight,
        },
    ))
}

/// Fixed directories searched for `pueue`, in order. fleetd runs the first regular file it finds
/// there without checking owner or mode, so these directories must be writable by root only.
const PUEUE_SEARCH_DIRS: [&str; 4] = ["/usr/local/bin", "/usr/bin", "/opt/homebrew/bin", "/bin"];
/// Environment variables passed to `pueue`.
const PUEUE_ENV_KEYS: [&str; 2] = ["HOME", "XDG_RUNTIME_DIR"];

fn find_pueue(dirs: &[&str]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| Path::new(dir).join("pueue"))
        .find(|candidate| candidate.is_file())
}

fn timing_wiring<T: TimingTransport + 'static>(
    config: &Config,
    transport: T,
    pueue: Option<PueueCli>,
) -> Option<TimingWiring> {
    config.require_host_netns().ok()?;
    let reporter = TimingReporter::new(transport, TokioClock::default(), SystemRandom::new());
    let wiring = TimingWiring::new(Arc::new(ReporterSink::new(reporter)));
    Some(match pueue {
        Some(cli) => wiring.with_bg(Arc::new(PueueBg::new(cli, BgConfig::default()))),
        None => wiring,
    })
}

fn timed<R: Reporter, T: TimingTransport + 'static>(
    agent: AgentRunner<R>,
    config: &Config,
    transport: T,
    pueue: Option<PueueCli>,
) -> AgentRunner<R> {
    match timing_wiring(config, transport, pueue) {
        Some(timing) => agent.with_timing(timing),
        None => agent,
    }
}

fn wire_agent<R: Reporter, T: TimingTransport + 'static>(
    agent: AgentRunner<R>,
    config: &Config,
    transport: T,
    env: &dyn Fn(&str) -> Option<String>,
    pueue_dirs: &[&str],
) -> AgentRunner<R> {
    timed(agent, config, transport, pueue_cli(env, pueue_dirs))
}

fn pueue_cli(env: &dyn Fn(&str) -> Option<String>, dirs: &[&str]) -> Option<PueueCli> {
    let bin = find_pueue(dirs)?;
    let vars = PUEUE_ENV_KEYS
        .iter()
        .filter_map(|key| env(key).map(|value| ((*key).to_owned(), value)))
        .collect();
    Some(PueueCli::new(bin, vars))
}

/// What the Setup driver needs from the daemon: how scripts start, where their directories
/// live, what the declared egress hosts feed and which job socket services their unit may use.
pub(crate) struct SetupSeams<'a> {
    pub(crate) launcher: AgentLauncher,
    pub(crate) systemctl: &'a Path,
    pub(crate) run_root: &'a Path,
    pub(crate) services: &'a Services,
    pub(crate) hosts: HostsHook,
}

fn setup_launcher(seams: &SetupSeams<'_>, job_gid: Option<u32>) -> Arc<dyn SetupLauncher> {
    if seams.launcher != AgentLauncher::Systemd {
        return Arc::new(UnavailableLauncher);
    }
    let egress: Services = seams
        .services
        .get(&ServiceName::EgressProxy)
        .map(|service| HashMap::from([(ServiceName::EgressProxy, Arc::clone(service))]))
        .unwrap_or_default();
    let mut launcher =
        SystemdSetupLauncher::new(seams.systemctl, seams.run_root).with_job_gid(job_gid);
    if !egress.is_empty() {
        launcher = launcher.with_job_socket(JobSocketSetup::new(egress));
    }
    Arc::new(launcher)
}

fn production_setup(
    config: &Config,
    end: JobEnd,
    delivery: Option<&Arc<EnvDelivery>>,
    job_gid: Option<u32>,
    services: &Services,
    hosts: HostsHook,
) -> (JobEnd, Option<Arc<EnvSetup>>) {
    let seams = SetupSeams {
        launcher: config.agent_launcher,
        systemctl: &config.systemctl_path,
        run_root: Path::new(DEFAULT_RUN_ROOT),
        services,
        hosts,
    };
    setup_wiring(end, delivery, job_gid, &seams)
}

pub(crate) fn setup_wiring(
    mut end: JobEnd,
    delivery: Option<&Arc<EnvDelivery>>,
    job_gid: Option<u32>,
    seams: &SetupSeams<'_>,
) -> (JobEnd, Option<Arc<EnvSetup>>) {
    let Some(delivery) = delivery else {
        return (end, None);
    };
    let hosts = Arc::clone(&seams.hosts);
    let egress: EgressHook = Arc::new(move |job_id, declared| hosts(job_id, declared));
    let setup = Arc::new(
        EnvSetup::new(
            setup_launcher(seams, job_gid),
            Arc::clone(delivery),
            seams.run_root,
        )
        .with_job_gid(job_gid)
        .with_budget(DEFAULT_BUDGET)
        .with_egress(egress),
    );
    end = end.on_end(delivery.end_hook());
    let ended = Arc::clone(&setup);
    end = end.on_end(move |job_id| ended.end(job_id));
    (end, Some(setup))
}

fn resolve_token(
    shared: Option<&Token>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Token, Error> {
    shared.map_or_else(
        || {
            env(TOKEN_ENV)
                .filter(|token| !token.is_empty())
                .map(Token::new)
                .ok_or(Error::InvalidValue {
                    name: TOKEN_ENV,
                    value: String::from("<redacted>"),
                })
        },
        |shared| Ok(shared.clone()),
    )
}

/// State the job poller shares with other fleetd tasks.
#[derive(Debug, Clone)]
pub(crate) struct JobShared {
    /// The hook hub the runner and the hook sockets use.
    pub(crate) hub: Arc<HookHub>,
    /// The logins Jobs run on, read by the login reporter.
    pub(crate) busy_logins: crate::login::BusyLogins,
    /// The box log buffer whose tail a failed job report carries.
    pub(crate) box_logs: Option<Arc<crate::box_log::BoxLogBuffer>>,
}

impl JobShared {
    /// Shares `buffer` with the runner, whose failed job reports carry its tail.
    #[must_use]
    pub(crate) fn with_box_logs(
        mut self,
        buffer: Option<Arc<crate::box_log::BoxLogBuffer>>,
    ) -> Self {
        self.box_logs = buffer;
        self
    }

    /// A fresh hub and an empty busy set.
    pub(crate) fn new() -> Self {
        Self {
            hub: HookHub::new(),
            busy_logins: crate::login::BusyLogins::default(),
            box_logs: None,
        }
    }
}

fn lifecycle(config: &Config, box_name: &str) -> Option<crate::runner::Lifecycle> {
    config.lifecycle.then(|| crate::runner::Lifecycle {
        box_name: box_name.to_owned(),
        resume_session: config.resume_session,
        checkpoint: crate::checkpoint::Policy::default(),
    })
}

/// Builds the poller when `FLEET_SERVER_URL` is set and non-empty, else `None`.
///
/// Every gRPC client reads `token` at call time when it is given, so a renewal reaches the
/// reporter, the credential and environment clients, the timing transport and the claim loop.
/// Without it the clients share one handle over `FLEET_TOKEN`.
///
/// # Errors
///
/// Fails when the URL or the token is unusable. The error never holds either value.
pub(crate) fn build(
    config: &Config,
    env: &dyn Fn(&str) -> Option<String>,
    token: Option<&Token>,
    box_name: &str,
    redactor: Redactor,
    shared: JobShared,
    update: &UpdateWiring,
) -> Result<Option<JobPoller>, Error> {
    let Some(url) = env(SERVER_URL_ENV).filter(|url| !url.is_empty()) else {
        return Ok(None);
    };
    config.mise_pins().map_err(|err| Error::InvalidValue {
        name: "mise",
        value: err.to_string(),
    })?;
    let opt_in = env(ALLOW_PLAINTEXT_ENV).is_some_and(|value| value == "1");
    if !credential_channel_allowed(&url, opt_in) {
        return Err(Error::InvalidValue {
            name: SERVER_URL_ENV,
            value: String::from("<redacted>"),
        });
    }
    let token = resolve_token(token, env)?;
    let channel: Channel = channel(&url)?;
    let reporter = GrpcReporter::new(channel.clone(), &token)?;
    let book = Arc::new(
        CredentialBook::new(CredentialClient::shared(channel.clone(), &token)?)
            .with_revoker(Arc::new(crate::revoke::Revoker::github())),
    );
    let environment = Arc::new(EnvironmentClient::shared(channel.clone(), &token)?);
    let mut run = run_config(config, env, shared.busy_logins)?;
    run.lifecycle = lifecycle(config, box_name);
    let workspace = job_workspace(config, &mut run).with_redactor(redactor.clone());
    let feeds = Arc::new(FeedBook::default());
    let wired = job_services(config, &feeds);
    let proxy = Arc::clone(&wired.proxy);
    let admit = Arc::clone(&wired.admit);
    let hosts: HostsHook = Arc::new(move |job_id, hosts| {
        proxy.set_job_hosts(job_id, hosts);
    });
    let gid = run.job_gid;
    let preflight = tool_preflight(config, gid, wired.services.clone(), Some(hosts.clone()))?;
    let delivery = env_delivery(config, run.job_gid)?;
    let services = wired.services.clone();
    let launcher = select_launcher_delivering(config, run.job_gid, services, delivery.clone());
    let host = run.repo_policy.token_host().unwrap_or("github.com");
    let wiring = BrokerWiring::new(
        wired.broker,
        config.agent_launcher,
        host.to_owned(),
        String::new(),
        redactor.clone(),
    );
    let asks = ask_wiring(
        config,
        (&wired.asks, &wired.gates),
        &channel,
        &token,
        &redactor,
    )?;
    let gates = wired.gates.clone();
    let end = wired.end.on_end(book.end_hook());
    let (end, setup) =
        production_setup(config, end, delivery.as_ref(), gid, &wired.services, hosts);
    let refresher = login_refresh(config, &run)?;
    let mut agent = AgentRunner::new(run, reporter, redactor)
        .with_hook_hub(shared.hub)
        .with_failure_tail(shared.box_logs)
        .with_launcher(launcher)
        .with_login_refresh_opt(refresher);
    if let Some(preflight) = preflight {
        agent = agent.with_tool_preflight(preflight);
    }
    agent = agent.with_setup_opt(setup);
    if asks.is_some() {
        agent = agent.with_ask_gates(gates);
    }
    let transport = GrpcTimingTransport::new(channel.clone(), &token)?;
    agent = wire_agent(agent, config, transport, env, &PUEUE_SEARCH_DIRS);
    let mut runner = DaemonRunner::new(
        workspace,
        agent.with_feed_book(feeds).with_job_end(end.on_end({
            let tracker = update.tracker.clone();
            move |job_id| tracker.end(job_id)
        })),
        box_name,
    )
    .with_credentials(book)
    .with_environment(environment)
    .with_repo_hosts(admit)
    .with_broker(wiring);
    if let Some(asks) = asks {
        runner = runner.with_asks(asks);
    }
    if let Some(delivery) = delivery {
        runner = runner.with_delivery(delivery);
    }
    Poller::with_channel(
        channel,
        &token,
        box_name.to_owned(),
        TrackedRunner::new(runner, update.tracker.clone()),
        PollRandom::system(),
    )
    .map(|poller| Some(gated(poller, update, config)))
}

fn gated<R: JobRunner>(poller: Poller<R>, update: &UpdateWiring, config: &Config) -> Poller<R> {
    poller
        .with_gate(update.gate.clone())
        .with_max_jobs(config.max_jobs)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use std::sync::{Arc, Mutex, PoisonError};

    use fleet_core::Profile;
    use fleet_core::model_allowlist::ModelAllowlist;
    use fleet_proto::v1::{
        GetProfileBlobReply, GetProfileBlobRequest, ProfileRef, ReportJobReply, ReportJobRequest,
        ReportTimingReply, ReportTimingRequest,
    };
    use tokio::sync::mpsc;
    use tonic::Status;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct Recorder(mpsc::UnboundedSender<ReportJobRequest>);

    struct Reporter0;

    impl Reporter for Reporter0 {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            _request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            std::future::ready(Ok(ReportJobReply::default()))
        }
    }

    impl Reporter for Recorder {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            let _ = self.0.send(request);
            std::future::ready(Ok(ReportJobReply::default()))
        }
    }

    #[test]
    fn the_configured_binaries_reach_the_run_config() -> TestResult {
        let config = Config::resolve(
            Some("claude_bin = \"/opt/claude\"\ngh_bin = \"/opt/gh\"\n"),
            &|_| None,
        )?;
        let run = agent_binaries(&config);
        assert_eq!(run.claude_bin, PathBuf::from("/opt/claude"));
        assert_eq!(run.gh_bin, PathBuf::from("/opt/gh"));
        Ok(())
    }

    #[test]
    fn the_agent_timeout_reaches_the_run_config() -> TestResult {
        let config = Config::resolve(Some("agent_timeout_secs = 77\n"), &|_| None)?;
        let mut run = RunConfig::new("claude", false);
        apply_limits(&mut run, &config);
        assert_eq!(run.timeout, Duration::from_secs(77));
        Ok(())
    }

    #[test]
    fn the_ci_deadline_reaches_the_run_config() -> TestResult {
        let config = Config::resolve(Some("ci_deadline_secs = 77\n"), &|_| None)?;
        let mut run = RunConfig::new("claude", false);
        apply_limits(&mut run, &config);
        assert_eq!(run.ci_deadline, Duration::from_secs(77));
        Ok(())
    }

    #[tokio::test]
    async fn the_box_gh_token_env_value_never_reaches_the_mirror_fetch() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let git = dir.path().join("rec-git");
        std::fs::write(
            &git,
            "#!/bin/sh\ncase \"$*\" in\n*\" fetch \"*) [ -n \"$GH_TOKEN\" ] && printf %s \"$GH_TOKEN\" > \"$(dirname \"$HOME\")/tok\" ;;\nesac\nexit 0\n",
        )?;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755))?;
        let jobs = dir.path().join("jobs");
        let mut config = Config::resolve(None, &|_| None)?;
        config.jobs_dir.clone_from(&jobs);
        let mut run = RunConfig::new("claude", false);
        let workspace = job_workspace(&config, &mut run).with_git(&git, Duration::from_secs(10));
        workspace
            .prepare("job1", "https://github.com/o/r.git", "main")
            .await?;
        assert!(!jobs.join("tok").exists());
        Ok(())
    }

    #[derive(Default)]
    struct Fake(Mutex<Vec<(String, ReportTimingRequest)>>);

    impl TimingTransport for Arc<Fake> {
        fn report_timing(
            &self,
            idempotency_key: &str,
            request: ReportTimingRequest,
        ) -> impl Future<Output = Result<ReportTimingReply, Status>> + Send {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((idempotency_key.to_owned(), request));
            std::future::ready(Ok(ReportTimingReply::default()))
        }
    }

    fn attested() -> Result<Config, Error> {
        Config::resolve(Some("host_netns_attested = true\n"), &|_| None)
    }

    #[tokio::test]
    async fn an_attested_runner_reports_timing_through_the_transport() -> TestResult {
        let fake = Arc::new(Fake::default());
        let reporter = Reporter0;
        let agent = AgentRunner::new(
            RunConfig::new("claude", false),
            reporter,
            Redactor::default(),
        );
        assert!(!agent.timing_enabled());
        let wiring = timing_wiring(&attested()?, Arc::clone(&fake), None).ok_or("no wiring")?;
        let request = ReportTimingRequest {
            job_id: String::from("job1"),
            attempt: 1,
            ..ReportTimingRequest::default()
        };
        let outcome = wiring.sink.send(request).await?;
        assert!(matches!(
            outcome,
            crate::poller::TimingOutcome::Acked { .. }
        ));
        let seen = fake.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1.job_id, "job1");
        let timed_agent = timed(agent, &attested()?, Arc::clone(&fake), None);
        assert!(timed_agent.timing_enabled());
        Ok(())
    }

    fn git(dir: &Path, args: &[&str]) -> TestResult {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()?;
        assert!(out.status.success());
        Ok(())
    }

    async fn run_wired_job(config: &Config, fake: Arc<Fake>) -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let origin = dir.path().join("origin.git");
        let seed = dir.path().join("seed");
        std::fs::create_dir(&origin)?;
        std::fs::create_dir(&seed)?;
        git(&origin, &["init", "--bare", "--quiet", "-b", "main"])?;
        git(&seed, &["init", "--quiet", "-b", "main"])?;
        std::fs::write(seed.join("a.txt"), "a")?;
        git(&seed, &["add", "."])?;
        git(&seed, &["commit", "--quiet", "-m", "seed"])?;
        git(
            &seed,
            &["push", "--quiet", &origin.to_string_lossy(), "main"],
        )?;
        let claude = dir.path().join("claude");
        std::fs::write(&claude, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
        let policy = RepoPolicy::new(["github.com"]).with_file_repos();
        let checkout = Workspace::new(dir.path().join("work"))
            .with_policy(policy.clone())
            .prepare("job1", &origin.to_string_lossy(), "main")
            .await?;
        let mut run = RunConfig::new(&claude, false);
        run.repo_policy = policy;
        run.jobs_dir = Some(dir.path().join("work"));
        run.base_env = vec![("HOME".into(), dir.path().into())];
        run.base_env
            .extend(std::env::var_os("PATH").map(|path| ("PATH".into(), path)));
        let agent = AgentRunner::new(run, Reporter0, Redactor::default());
        let env = |_: &str| None;
        let agent = wire_agent(agent, config, fake, &env, &[]);
        let job = Job {
            repo: origin.to_string_lossy().into_owned(),
            job_id: String::from("job1"),
            attempt: 1,
            r#box: String::from("boxa"),
            base_ref: String::from("main"),
            ..Job::default()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        let ran = agent.run(&job, &checkout.path, shutdown.clone()).await?;
        assert_eq!(ran, AgentOutcome::Succeeded);
        let finished = agent.finish(&job, &checkout.path, shutdown).await?;
        assert!(matches!(
            finished,
            crate::runner::FinishOutcome::Succeeded { .. }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn an_attested_job_reports_its_timing_to_the_transport() -> TestResult {
        let fake = Arc::new(Fake::default());
        run_wired_job(&attested()?, Arc::clone(&fake)).await?;
        let seen = fake.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1.job_id, "job1");
        assert_eq!(seen[0].1.attempt, 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_unattested_job_sends_no_timing_and_still_succeeds() -> TestResult {
        let fake = Arc::new(Fake::default());
        run_wired_job(&Config::resolve(None, &|_| None)?, Arc::clone(&fake)).await?;
        let seen = fake.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(seen.len(), 0);
        Ok(())
    }

    #[test]
    fn an_unattested_host_gets_no_timing() -> TestResult {
        let config = Config::resolve(None, &|_| None)?;
        assert!(config.require_host_netns().is_err());
        assert!(timing_wiring(&config, Arc::new(Fake::default()), None).is_none());
        let agent = AgentRunner::new(
            RunConfig::new("claude", false),
            Reporter0,
            Redactor::default(),
        );
        let agent = timed(agent, &config, Arc::new(Fake::default()), None);
        assert!(!agent.timing_enabled());
        Ok(())
    }

    #[test]
    fn pueue_is_watched_only_when_its_binary_exists() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let dirs = [dir.path().to_str().ok_or("path")?];
        let env = |_: &str| None;
        assert!(pueue_cli(&env, &dirs).is_none());
        std::fs::write(dir.path().join("pueue"), "")?;
        let cli = pueue_cli(&env, &dirs).ok_or("cli")?;
        let config = attested()?;
        let without = timing_wiring(&config, Arc::new(Fake::default()), None).ok_or("w")?;
        assert!(format!("{without:?}").contains("bg: false"));
        let with = timing_wiring(&config, Arc::new(Fake::default()), Some(cli)).ok_or("w")?;
        assert!(format!("{with:?}").contains("bg: true"));
        Ok(())
    }

    #[test]
    fn the_pueue_child_env_holds_only_the_named_keys() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        std::fs::write(dir.path().join("pueue"), "")?;
        let dirs = [dir.path().to_str().ok_or("path")?];
        let env = |name: &str| Some(format!("v-{name}"));
        let cli = pueue_cli(&env, &dirs).ok_or("cli")?;
        let text = format!("{cli:?}");
        assert!(
            text.contains("v-HOME") && text.contains("v-XDG_RUNTIME_DIR"),
            "{text}"
        );
        assert!(!text.contains("v-FLEET_TOKEN"), "{text}");
        Ok(())
    }

    fn build_with(
        url: &str,
        extra: Option<(&'static str, &'static str)>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let dir = tempfile::TempDir::new()?;
        let mut config = Config::resolve(None, &|_| None)?;
        config.jobs_dir = dir.path().join("jobs");
        let url = url.to_owned();
        let env = move |name: &str| match name {
            "FLEET_SERVER_URL" => Some(url.clone()),
            "FLEET_TOKEN" => Some(String::from("tok-wired-0123456789")),
            other => extra.and_then(|(key, value)| (key == other).then(|| value.to_owned())),
        };
        Ok(build(
            &config,
            &env,
            None,
            "box",
            Redactor::default(),
            JobShared::new(),
            &UpdateWiring::default(),
        )
        .is_ok())
    }

    fn timing_of_build(text: Option<&str>) -> Result<bool, Box<dyn std::error::Error>> {
        let dir = tempfile::TempDir::new()?;
        let mut config = Config::resolve(text, &|_| None)?;
        config.jobs_dir = dir.path().join("jobs");
        let env = |name: &str| match name {
            "FLEET_SERVER_URL" => Some(String::from("http://127.0.0.1:1")),
            "FLEET_TOKEN" => Some(String::from("tok-wired-0123456789")),
            _ => None,
        };
        let poller = build(
            &config,
            &env,
            None,
            "box",
            Redactor::default(),
            JobShared::new(),
            &UpdateWiring::default(),
        )?
        .ok_or("no poller")?;
        Ok(poller.runner().inner().timing_enabled())
    }

    #[tokio::test]
    async fn build_enables_timing_only_on_an_attested_host() -> TestResult {
        assert!(timing_of_build(Some("host_netns_attested = true\n"))?);
        assert!(!timing_of_build(None)?);
        Ok(())
    }

    fn build_with_mise(text: &str) -> Result<bool, Box<dyn std::error::Error>> {
        let dir = tempfile::TempDir::new()?;
        let mut config = Config::resolve(Some(text), &|_| None)?;
        config.jobs_dir = dir.path().join("jobs");
        let env = |name: &str| match name {
            "FLEET_SERVER_URL" => Some(String::from("http://127.0.0.1:1")),
            "FLEET_TOKEN" => Some(String::from("tok-wired-0123456789")),
            _ => None,
        };
        Ok(build(
            &config,
            &env,
            None,
            "box",
            Redactor::default(),
            JobShared::new(),
            &UpdateWiring::default(),
        )
        .is_ok())
    }

    #[test]
    fn the_tool_preflight_exists_with_the_cache_uid_and_mise_needs_it() -> TestResult {
        let mise = "[mise]\nversion = \"2024.11.3\"\nsha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\nsignature_path = \"/etc/mise.minisig\"\npublic_key_path = \"/etc/mise.pub\"\n";
        let make = |text: &str| -> Result<Option<ToolPreflight>, Error> {
            let config = Config::resolve(Some(text), &|_| None)?;
            tool_preflight(&config, None, Services::new(), None)
        };
        assert!(
            make("agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n")?
                .is_none()
        );
        let uid_only = make(
            "tool_cache_uid = 990\nagent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n",
        )?;
        assert!(
            format!("{uid_only:?}").contains("installer: Some"),
            "{uid_only:?}"
        );
        let refused = make(&format!(
            "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n{mise}"
        ));
        assert!(matches!(
            refused,
            Err(Error::InvalidValue {
                name: "tool_cache_uid",
                ..
            })
        ));
        let systemd = make(&format!(
            "tool_cache_uid = 990\nagent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n{mise}"
        ))?;
        assert!(
            format!("{systemd:?}").contains("installer: Some"),
            "{systemd:?}"
        );
        let direct = make(&format!("tool_cache_uid = 990\n{mise}"))?;
        assert!(
            format!("{direct:?}").contains("installer: None"),
            "{direct:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_validates_the_mise_pins_and_refuses_a_partial_section() -> TestResult {
        let full = "tool_cache_uid = 990\n[mise]\nversion = \"2024.11.3\"\nsha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\nsignature_path = \"/etc/mise.minisig\"\npublic_key_path = \"/etc/mise.pub\"\n";
        assert!(build_with_mise(full)?);
        assert!(!build_with_mise(
            full.trim_start_matches("tool_cache_uid = 990\n")
        )?);
        assert!(!build_with_mise("[mise]\nversion = \"2024.11.3\"\n")?);
        assert!(build_with_mise("")?);
        Ok(())
    }

    #[tokio::test]
    async fn the_built_poller_claims_through_the_update_gate() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let mut config = Config::resolve(None, &|_| None)?;
        config.jobs_dir = dir.path().join("jobs");
        let env = |name: &str| match name {
            "FLEET_SERVER_URL" => Some(String::from("http://127.0.0.1:1")),
            "FLEET_TOKEN" => Some(String::from("tok-wired-0123456789")),
            _ => None,
        };
        let wiring = UpdateWiring::default();
        let mut poller = build(
            &config,
            &env,
            None,
            "box",
            Redactor::default(),
            JobShared::new(),
            &wiring,
        )?
        .ok_or("no poller")?;
        wiring.gate.pause();
        let paused = poller.claim().await;
        assert!(matches!(
            paused,
            Ok(crate::poller::Claimed::Idle(wait)) if wait.is_zero()
        ));
        wiring.gate.resume();
        assert!(poller.claim().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn plaintext_http_off_loopback_is_refused_for_the_credential_channel() -> TestResult {
        let hostile = [
            "http://203.0.113.9:7071",
            "http://server.example:7071",
            "http://0.0.0.0:7071",
            "http://127.0.0.1.evil.example:7071",
            "http://localhost.evil.example:7071",
            "http://127.0.0.1@evil.example:7071",
            "http://user:pw@evil.example:7071",
            "http://evil.example:7071/@127.0.0.1",
            "http://evil.example:7071?127.0.0.1",
            "http://evil.example:7071#127.0.0.1",
            "http://LOCALHOST.example:7071",
        ];
        for url in hostile {
            assert!(!build_with(url, None)?, "{url}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn loopback_http_https_and_an_explicit_opt_in_are_accepted() -> TestResult {
        for url in [
            "http://127.0.0.1:7071",
            "http://127.1.2.3:7071",
            "http://[::1]:7071",
            "http://localhost:7071",
            "http://LocalHost:7071",
            "https://server.example:7071",
            "HTTPS://server.example:7071",
        ] {
            assert!(build_with(url, None)?, "{url}");
        }
        let opt_in = Some(("FLEETD_ALLOW_PLAINTEXT_CREDENTIALS", "1"));
        assert!(build_with("http://203.0.113.9:7071", opt_in)?);
        for off in ["0", "", "yes", "true"] {
            let opt_in = Some(("FLEETD_ALLOW_PLAINTEXT_CREDENTIALS", off));
            assert!(!build_with("http://203.0.113.9:7071", opt_in)?, "{off}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_slow_prepare_renews_the_lease_before_it_returns() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let git = dir.path().join("slow-git");
        std::fs::write(&git, "#!/bin/sh\nsleep 1\nexit 1\n")?;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755))?;
        let mut cfg = RunConfig::new("claude", false);
        cfg.report_interval = Duration::from_millis(100);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let runner = DaemonRunner::new(
            Workspace::new(dir.path().join("jobs"))
                .with_policy(RepoPolicy::new(Vec::<String>::new()).with_file_repos())
                .with_git(&git, Duration::from_secs(10)),
            AgentRunner::new(cfg, Recorder(tx), Redactor::default()),
            "",
        );
        let job = Job {
            job_id: "job1".into(),
            repo: "file:///nonexistent.git".into(),
            base_ref: "main".into(),
            attempt: 1,
            ..Job::default()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(runner.run(job, shutdown).await.is_err());
        let mut renewals = 0;
        let mut terminal = false;
        while let Ok(report) = rx.try_recv() {
            if report.terminal_state.is_some() {
                terminal = true;
            } else if report.chunks.is_empty() {
                assert!(!terminal);
                renewals += 1;
            }
        }
        assert!(terminal);
        assert!(renewals >= 2, "renewals: {renewals}");
        Ok(())
    }

    struct Stale(mpsc::UnboundedSender<ReportJobRequest>);

    impl Reporter for Stale {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            let _ = self.0.send(request);
            std::future::ready(Err(Status::failed_precondition("stale")))
        }
    }

    fn script(dir: &Path, body: &str) -> Result<PathBuf, std::io::Error> {
        let git = dir.join("fake-git");
        std::fs::write(&git, format!("#!/bin/sh\n{body}\n"))?;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755))?;
        Ok(git)
    }

    fn workspace(dir: &Path, git: &Path) -> Workspace {
        Workspace::new(dir.join("jobs"))
            .with_policy(RepoPolicy::new(Vec::<String>::new()).with_file_repos())
            .with_git(git, Duration::from_secs(60))
    }

    fn sample_job() -> Job {
        Job {
            job_id: "job1".into(),
            repo: "file:///nonexistent.git".into(),
            base_ref: "main".into(),
            attempt: 1,
            ..Job::default()
        }
    }

    #[test]
    fn legacy_github_fallback_answers_for_github_com_only() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let long = format!("{}.com", "a".repeat(250));
        let hostile = [
            "github.com\u{85}",
            "github.com\u{2028}",
            "github.com\r",
            "github.com\r\n",
            long.as_str(),
            "github..com",
            ".github.com",
            "[::1]:443",
            "github.com:443",
            "user@github.com",
            "user:pw@github.com",
            "github.com.",
            "github.com..",
            "GitHub.com",
            "GITHUB.COM",
            "g\u{456}thub.com",
            "github.com ",
            "",
        ];
        for host in std::iter::once("github.com").chain(hostile) {
            let (tx, _rx) = mpsc::unbounded_channel();
            let runner = DaemonRunner::new(
                Workspace::new(dir.path().join("jobs")),
                AgentRunner::new(
                    RunConfig::new("claude", false),
                    Recorder(tx),
                    Redactor::default(),
                ),
                "",
            );
            let wiring = BrokerWiring::new(
                PerJob::new(),
                AgentLauncher::Systemd,
                host.to_owned(),
                String::new(),
                Redactor::default(),
            );
            let policies = runner.host_policies(&wiring, &sample_job());
            let want = usize::from(host == "github.com");
            assert_eq!(policies.len(), want, "host {host:?}");
        }
        Ok(())
    }

    #[test]
    fn legacy_predicate_is_the_shared_one() {
        assert!(is_legacy_github_host("github.com"));
        assert!(!is_legacy_github_host("GITHUB.COM"));
    }

    #[tokio::test]
    async fn a_lost_lease_during_prepare_ends_the_job_without_a_terminal_report() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let git = script(dir.path(), "sleep 30")?;
        let mut cfg = RunConfig::new("claude", false);
        cfg.report_interval = Duration::from_millis(100);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let runner = DaemonRunner::new(
            workspace(dir.path(), &git),
            AgentRunner::new(cfg, Stale(tx), Redactor::default()),
            "",
        );
        let (_trigger, shutdown) = Shutdown::channel();
        let ended =
            tokio::time::timeout(Duration::from_secs(20), runner.run(sample_job(), shutdown))
                .await?;
        assert!(ended.is_err());
        while let Ok(report) = rx.try_recv() {
            assert!(report.terminal_state.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_prepare_past_its_deadline_reports_failed() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let git = script(dir.path(), "sleep 30")?;
        let mut cfg = RunConfig::new("claude", false);
        cfg.prepare_timeout = Duration::from_millis(200);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let runner = DaemonRunner::new(
            workspace(dir.path(), &git),
            AgentRunner::new(cfg, Recorder(tx), Redactor::default()),
            "",
        );
        let (_trigger, shutdown) = Shutdown::channel();
        let ended =
            tokio::time::timeout(Duration::from_secs(20), runner.run(sample_job(), shutdown))
                .await?;
        assert!(ended.is_err());
        let mut errors = Vec::new();
        while let Ok(report) = rx.try_recv() {
            errors.extend(report.error);
        }
        assert_eq!(errors, vec![ERR_PREPARE_TIMEOUT.to_owned()]);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_prepare_removes_what_it_left_behind() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let git = script(dir.path(), "exit 1")?;
        let leftover = dir.path().join("jobs").join("job1");
        std::fs::create_dir_all(&leftover)?;
        let (tx, _rx) = mpsc::unbounded_channel();
        let runner = DaemonRunner::new(
            workspace(dir.path(), &git),
            AgentRunner::new(
                RunConfig::new("claude", false),
                Recorder(tx),
                Redactor::default(),
            ),
            "",
        );
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(runner.run(sample_job(), shutdown).await.is_err());
        assert!(!leftover.exists());
        Ok(())
    }

    struct Blob {
        reports: mpsc::UnboundedSender<ReportJobRequest>,
        reply: Result<GetProfileBlobReply, Status>,
        asked: Arc<Mutex<Vec<GetProfileBlobRequest>>>,
    }

    impl Reporter for Blob {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            let _ = self.reports.send(request);
            std::future::ready(Ok(ReportJobReply::default()))
        }

        fn profile_blob(
            &self,
            request: GetProfileBlobRequest,
        ) -> impl Future<Output = Result<GetProfileBlobReply, Status>> + Send {
            self.asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request);
            std::future::ready(self.reply.clone())
        }
    }

    struct Fixture {
        runner: DaemonRunner<Blob>,
        reports: mpsc::UnboundedReceiver<ReportJobRequest>,
        asked: Arc<Mutex<Vec<GetProfileBlobRequest>>>,
        marker: PathBuf,
        dir: tempfile::TempDir,
    }

    fn fixture(reply: Result<GetProfileBlobReply, Status>) -> Result<Fixture, std::io::Error> {
        fixture_with(reply, false)
    }

    fn fixture_with(
        reply: Result<GetProfileBlobReply, Status>,
        jobs_dir: bool,
    ) -> Result<Fixture, std::io::Error> {
        fixture_full(reply, jobs_dir, None)
    }

    fn fixture_full(
        reply: Result<GetProfileBlobReply, Status>,
        jobs_dir: bool,
        allowlist: Option<ModelAllowlist>,
    ) -> Result<Fixture, std::io::Error> {
        let dir = tempfile::TempDir::new()?;
        let marker = dir.path().join("git-ran");
        let git = script(dir.path(), &format!("touch {}\nexit 1", marker.display()))?;
        let (tx, reports) = mpsc::unbounded_channel();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let blob = Blob {
            reports: tx,
            reply,
            asked: Arc::clone(&asked),
        };
        let mut config = RunConfig::new("claude", false);
        config.model_allowlist = allowlist;
        if jobs_dir {
            config.jobs_dir = Some(dir.path().join("agent-jobs"));
        }
        let runner = DaemonRunner::new(
            workspace(dir.path(), &git),
            AgentRunner::new(config, blob, Redactor::default()),
            "the-box",
        );
        Ok(Fixture {
            runner,
            reports,
            asked,
            marker,
            dir,
        })
    }

    fn profile_job(profile: &Profile) -> Job {
        Job {
            profile: Some(ProfileRef {
                name: "p".into(),
                version: 3,
                hash: profile.hash().to_string(),
            }),
            profile_tools_granted: !profile.tools.is_empty(),
            ..sample_job()
        }
    }

    fn reply_for(job: &Job, content: Vec<u8>) -> GetProfileBlobReply {
        GetProfileBlobReply {
            profile: job.profile.clone(),
            content,
            catalog: Vec::new(),
        }
    }

    fn kimi_selecting(item_id: &str) -> Result<(Job, Profile), Box<dyn std::error::Error>> {
        let profile = Profile {
            selection: fleet_core::Selection::from_json(
                format!(r#"[{{"item_id":"{item_id}"}}]"#).as_bytes(),
            )?,
            ..Profile::default()
        };
        let job = Job {
            agent: "kimi".into(),
            ..profile_job(&profile)
        };
        Ok((job, profile))
    }

    fn snapshot_subagent(
        id: &str,
    ) -> Result<fleet_proto::v1::CatalogItem, fleet_core::catalog::CatalogError> {
        let item = fleet_core::catalog::CatalogItem::new(
            fleet_core::catalog::CatalogKind::Subagent,
            id,
            id,
            "body",
        )?;
        Ok(fleet_proto::v1::CatalogItem {
            id: id.to_owned(),
            kind: fleet_proto::v1::CatalogKind::Subagent.into(),
            name: id.to_owned(),
            content: "body".to_owned(),
            digest: item.digest().to_vec(),
            admin_enabled: true,
        })
    }

    #[tokio::test]
    async fn a_kimi_job_without_a_snapshot_loads_its_profile_with_no_catalog_note() -> TestResult {
        let (job, profile) = kimi_selecting("agent-0")?;
        let fx = fixture(Ok(reply_for(&job, profile.canonical_json())))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.load_profile(&job, shutdown).await.is_ok());
        assert!(fx.runner.agent.has_profile(&job));
        assert!(!fx.runner.agent.has_notes(&job));
        Ok(())
    }

    #[tokio::test]
    async fn a_kimi_job_with_a_legacy_snapshot_queues_a_catalog_note() -> TestResult {
        let (job, profile) = kimi_selecting("agent-0")?;
        let mut reply = reply_for(&job, profile.canonical_json());
        reply.catalog = vec![snapshot_subagent("agent-0")?, snapshot_subagent("agent-1")?];
        let fx = fixture(Ok(reply))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.load_profile(&job, shutdown).await.is_ok());
        assert!(fx.runner.agent.has_notes(&job));
        Ok(())
    }

    fn errors(reports: &mut mpsc::UnboundedReceiver<ReportJobRequest>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(report) = reports.try_recv() {
            out.extend(report.error);
        }
        out
    }

    #[tokio::test]
    async fn a_judge_job_never_clones_and_fails_with_a_fixed_reason() -> TestResult {
        let mut fx = fixture(Err(Status::unavailable("down")))?;
        let job = Job {
            kind: JobKind::Judge.into(),
            target_job_id: Some("target1".into()),
            ..sample_job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert_eq!(
            errors(&mut fx.reports),
            vec!["judge workspace could not be prepared".to_owned()]
        );
        assert!(!fx.marker.exists());
        assert!(fx.asked.lock().is_ok_and(|asked| asked.is_empty()));
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_judge_job_leaves_no_transcript_on_disk() -> TestResult {
        let mut fx = fixture_with(Err(Status::unavailable("down")), true)?;
        let stale = fx.dir.path().join("agent-jobs").join("job1");
        std::fs::create_dir_all(&stale)?;
        std::fs::write(stale.join("transcript.jsonl"), "secret")?;
        let job = Job {
            kind: JobKind::Judge.into(),
            target_job_id: Some("target1".into()),
            ..sample_job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert_eq!(
            errors(&mut fx.reports),
            vec!["judge transcript could not be fetched".to_owned()]
        );
        assert!(!stale.exists());
        Ok(())
    }

    #[tokio::test]
    async fn an_unknown_agent_fails_the_job_with_a_fixed_message_before_the_clone() -> TestResult {
        let profile = Profile::default();
        let job = Job {
            agent: "no-such-agent".into(),
            ..profile_job(&profile)
        };
        let mut fx = fixture(Ok(reply_for(&job, profile.canonical_json())))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert_eq!(
            errors(&mut fx.reports),
            vec!["agent is not supported".to_owned()]
        );
        assert!(!fx.marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_tampered_profile_fails_the_job_before_the_clone() -> TestResult {
        let profile = Profile {
            model: Some("opus".into()),
            ..Profile::default()
        };
        let job = profile_job(&profile);
        let tampered = Profile {
            model: Some("haiku".into()),
            ..Profile::default()
        };
        let mut fx = fixture(Ok(reply_for(&job, tampered.canonical_json())))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert_eq!(
            errors(&mut fx.reports),
            vec!["profile invalid: profile hash does not match the job".to_owned()]
        );
        assert!(!fx.marker.exists());
        Ok(())
    }

    fn tool_profile() -> Result<Profile, fleet_core::tools::ToolError> {
        Ok(Profile {
            model: Some("opus".into()),
            tools: vec![fleet_core::tools::ToolSpec::new("jq", "1.7.1")?],
            ..Profile::default()
        })
    }

    #[derive(Debug)]
    struct Refusing;

    impl crate::runner::ToolInstaller for Refusing {
        fn install<'a>(
            &'a self,
            _: &'a str,
            _: &'a [fleet_core::tools::ToolSpec],
        ) -> crate::runner::InstallFuture<'a> {
            Box::pin(std::future::ready(Err(std::io::Error::other(
                "secret-stderr /opt/tool/path",
            ))))
        }
    }

    #[tokio::test]
    async fn a_tool_profile_on_a_box_without_a_preflight_fails_before_the_clone() -> TestResult {
        let profile = tool_profile()?;
        let job = profile_job(&profile);
        let mut fx = fixture(Ok(reply_for(&job, profile.canonical_json())))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert_eq!(
            errors(&mut fx.reports),
            vec![crate::runner::TOOL_PREFLIGHT_FAILED.to_owned()]
        );
        assert!(!fx.marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_install_gives_the_fixed_message_and_no_clone() -> TestResult {
        let profile = tool_profile()?;
        let job = profile_job(&profile);
        let mut fx = fixture(Ok(reply_for(&job, profile.canonical_json())))?;
        let cache = ToolCache::new(fx.dir.path().join("tools"), 0);
        let (tx, reports) = mpsc::unbounded_channel();
        let blob = Blob {
            reports: tx,
            reply: Ok(reply_for(&job, profile.canonical_json())),
            asked: Arc::clone(&fx.asked),
        };
        let git = fx.dir.path().join("git");
        fx.runner = DaemonRunner::new(
            workspace(fx.dir.path(), &git),
            AgentRunner::new(RunConfig::new("claude", false), blob, Redactor::default())
                .with_tool_preflight(ToolPreflight::new(cache).with_installer(Arc::new(Refusing))),
            "the-box",
        );
        fx.reports = reports;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        let seen = errors(&mut fx.reports);
        assert_eq!(seen, vec![crate::runner::TOOL_PREFLIGHT_FAILED.to_owned()]);
        assert!(
            seen.iter()
                .all(|e| !e.contains("secret") && !e.contains("jq"))
        );
        assert!(!fx.marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_blob_fetch_fails_the_job_before_the_clone() -> TestResult {
        let profile = Profile::default();
        let mut fx = fixture(Err(Status::permission_denied("no")))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(
            fx.runner
                .run(profile_job(&profile), shutdown)
                .await
                .is_err()
        );
        assert_eq!(
            errors(&mut fx.reports),
            vec!["profile invalid: profile could not be fetched".to_owned()]
        );
        assert!(!fx.marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn an_invalid_profile_fails_the_job_before_the_clone() -> TestResult {
        let profile = Profile {
            model: Some(String::new()),
            ..Profile::default()
        };
        let job = profile_job(&profile);
        let mut fx = fixture(Ok(reply_for(&job, profile.canonical_json())))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert_eq!(
            errors(&mut fx.reports),
            vec!["profile invalid: profile model name is not allowed".to_owned()]
        );
        assert!(!fx.marker.exists());
        Ok(())
    }

    fn model_profile(model: &str) -> Profile {
        Profile {
            model: Some(model.to_owned()),
            ..Profile::default()
        }
    }

    fn allowlisted_fixture(
        job: &Job,
        profile: &Profile,
        listed: &[&str],
    ) -> Result<Fixture, std::io::Error> {
        let allowlist = ModelAllowlist::new(listed.iter().copied())
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        fixture_full(
            Ok(reply_for(job, profile.canonical_json())),
            true,
            Some(allowlist),
        )
    }

    #[tokio::test]
    async fn a_model_outside_the_box_allowlist_fails_the_job_before_anything_spawns() -> TestResult
    {
        let hostile = [
            "claude-haiku-4-5",
            "claude-opus-4-1 ",
            "CLAUDE-OPUS-4-1",
            "claude-opus-4-1\n",
            "claude-opus-4-1\r\n",
            "claude-opus-4-1\u{2028}",
            "claude-opus-4-1\0",
            "claude-opus-4-1\u{85}",
            "claude-opus-4-1/../x",
            "claude-opus-4-1,claude-haiku-4-5",
            "claude-opus-\u{0661}",
            "-claude-opus-4-1",
            "",
        ];
        for model in hostile {
            let profile = model_profile(model);
            let job = profile_job(&profile);
            let mut fx = allowlisted_fixture(&job, &profile, &["claude-opus-4-1"])?;
            let (_trigger, shutdown) = Shutdown::channel();
            assert!(
                fx.runner.run(job.clone(), shutdown).await.is_err(),
                "{model:?}"
            );
            let got = errors(&mut fx.reports);
            assert_eq!(got.len(), 1, "{model:?} {got:?}");
            assert!(
                got[0] == crate::floor::MODEL_DENIED_REASON
                    || got[0] == "profile invalid: profile model name is not allowed",
                "{model:?} {got:?}"
            );
            assert!(!fx.marker.exists(), "{model:?}");
            assert!(!fx.dir.path().join("jobs").exists(), "{model:?}");
            assert!(!fx.dir.path().join("agent-jobs").exists(), "{model:?}");
            assert!(!fx.runner.agent.has_profile(&job), "{model:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_off_list_model_reports_the_exact_denied_reason() -> TestResult {
        let profile = model_profile("claude-haiku-4-5");
        let job = profile_job(&profile);
        let mut fx = allowlisted_fixture(&job, &profile, &["claude-opus-4-1"])?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert_eq!(
            errors(&mut fx.reports),
            vec![crate::floor::MODEL_DENIED_REASON.to_owned()]
        );
        assert!(!fx.marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_listed_model_passes_the_allowlist_and_reaches_the_clone() -> TestResult {
        let profile = model_profile("claude-opus-4-1");
        let job = profile_job(&profile);
        let mut fx = allowlisted_fixture(&job, &profile, &["claude-opus-4-1"])?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert!(fx.marker.exists());
        assert_eq!(errors(&mut fx.reports), vec![ERR_WORKSPACE.to_owned()]);
        Ok(())
    }

    #[tokio::test]
    async fn a_verified_profile_is_fetched_with_the_lease_and_reaches_the_clone() -> TestResult {
        let profile = Profile::default();
        let job = profile_job(&profile);
        let mut fx = fixture(Ok(reply_for(&job, profile.canonical_json())))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job, shutdown).await.is_err());
        assert!(fx.marker.exists());
        assert_eq!(errors(&mut fx.reports), vec![ERR_WORKSPACE.to_owned()]);
        let asked = fx.asked.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].job_id, "job1");
        assert_eq!(asked[0].attempt, 1);
        assert_eq!(asked[0].r#box, "the-box");
        Ok(())
    }

    #[tokio::test]
    async fn a_job_without_a_profile_fetches_nothing() -> TestResult {
        let fx = fixture(Err(Status::internal("must not be called")))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(sample_job(), shutdown).await.is_err());
        assert!(fx.marker.exists());
        assert_eq!(
            fx.asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_kept_profile_is_cleared_when_the_job_ends() -> TestResult {
        let profile = Profile::default();
        let job = profile_job(&profile);
        let fx = fixture(Ok(reply_for(&job, profile.canonical_json())))?;
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(fx.runner.run(job.clone(), shutdown).await.is_err());
        assert!(!fx.runner.agent.has_profile(&job));
        Ok(())
    }

    mod wired {
        use std::io;
        use std::sync::{Arc, Mutex, PoisonError};
        use std::time::Duration;

        use fleet_core::Redactor;
        use tempfile::TempDir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;
        use tokio::time::{Instant, timeout};

        use crate::config::Config;
        use crate::connect_proxy::FORBIDDEN;
        use crate::feed::Feed;
        use crate::fetch_service::{FeedBook, Refusal};
        use crate::jobsock::{
            AGENT_SLICE, JobSocket, Limits, Peer, PeerId, ServiceName, Services, read_frame,
            write_frame,
        };
        use crate::systemd::select_launcher;

        use super::super::job_services;

        type TestResult = Result<(), Box<dyn std::error::Error>>;

        const OUTER: Duration = Duration::from_secs(10);

        struct Cgroup;

        impl Peer for Cgroup {
            fn identity(&self, _: &UnixStream) -> io::Result<PeerId> {
                Ok(PeerId {
                    pid: 7,
                    cgroup: format!("0::/{AGENT_SLICE}/fleet-agent@job1.service\n"),
                })
            }
        }

        fn config_of(file: &str) -> Result<Config, Box<dyn std::error::Error>> {
            Ok(Config::resolve(Some(file), &|_| None)?)
        }

        fn names(services: &Services) -> Vec<&'static str> {
            let mut names: Vec<_> = services.keys().map(|name| name.as_str()).collect();
            names.sort_unstable();
            names
        }

        fn served(config: &Config, feeds: &Arc<FeedBook>) -> Vec<&'static str> {
            let launcher = select_launcher(config, None, job_services(config, feeds).services);
            let mut names: Vec<_> = launcher
                .job_services()
                .into_iter()
                .map(ServiceName::as_str)
                .collect();
            names.sort_unstable();
            names
        }

        struct Rig {
            _dir: TempDir,
            socket: JobSocket,
        }

        fn rig(config: &Config, feeds: &Arc<FeedBook>) -> Result<Rig, Box<dyn std::error::Error>> {
            rig_with(job_services(config, feeds).services)
        }

        fn rig_with(services: Services) -> Result<Rig, Box<dyn std::error::Error>> {
            let dir = TempDir::new()?;
            let socket = JobSocket::bind(
                &dir.path().join("job.sock"),
                "job1",
                services,
                Arc::new(Cgroup),
                Limits::default(),
            )?;
            Ok(Rig { _dir: dir, socket })
        }

        impl Rig {
            async fn open(&self, handshake: &[u8]) -> io::Result<UnixStream> {
                let mut stream = UnixStream::connect(self.socket.path()).await?;
                write_frame(&mut stream, handshake).await?;
                Ok(stream)
            }

            async fn fetch(&self, request: &[u8]) -> Result<String, Box<dyn std::error::Error>> {
                let stream = self.open(ServiceName::Fetch.as_str().as_bytes()).await?;
                let (read, mut write) = stream.into_split();
                write_frame(&mut write, request).await?;
                let mut read = BufReader::new(read);
                let frame = timeout(OUTER, read_frame(&mut read)).await??;
                Ok(String::from_utf8(frame)?)
            }

            async fn connect(&self, head: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
                let mut stream = self
                    .open(ServiceName::EgressProxy.as_str().as_bytes())
                    .await?;
                stream.write_all(head).await?;
                let mut got = Vec::new();
                timeout(OUTER, stream.read_to_end(&mut got)).await??;
                Ok(got)
            }
        }

        fn register(feeds: &FeedBook, job: &str) -> Arc<Mutex<Feed>> {
            let feed = Arc::new(Mutex::new(Feed::new(Instant::now())));
            feeds.register(job, Arc::clone(&feed), Redactor::default());
            feed
        }

        #[test]
        fn a_default_config_serves_exactly_broker_fetch_and_egress_proxy_under_systemd()
        -> TestResult {
            let feeds = Arc::new(FeedBook::default());
            let config = config_of(
                "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n",
            )?;
            assert_eq!(served(&config, &feeds), ["broker", "egress proxy", "fetch"]);
            assert_eq!(
                names(&job_services(&config, &feeds).services),
                ["broker", "egress proxy", "fetch"]
            );
            Ok(())
        }

        #[test]
        fn the_direct_launcher_serves_nothing_even_with_a_full_service_set() -> TestResult {
            let feeds = Arc::new(FeedBook::default());
            let config = config_of("agent_launcher = \"direct\"\n")?;
            assert_eq!(names(&job_services(&config, &feeds).services).len(), 3);
            assert_eq!(served(&config, &feeds), Vec::<&str>::new());
            let default = config_of("")?;
            assert_eq!(served(&default, &feeds), Vec::<&str>::new());
            Ok(())
        }

        #[tokio::test]
        async fn an_unknown_or_unregistered_service_name_closes_with_no_reply() -> TestResult {
            let feeds = Arc::new(FeedBook::default());
            let rig = rig(
                &config_of(
                    "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n",
                )?,
                &feeds,
            )?;
            let names: [&[u8]; 8] = [
                b"broker", b"bogus", b"Fetch", b"FETCH", b"fetch ", b"egress", b"fetch\0", b"",
            ];
            for name in names {
                let mut stream = rig.open(name).await?;
                let mut seen = Vec::new();
                timeout(OUTER, stream.read_to_end(&mut seen)).await??;
                assert_eq!(seen, Vec::<u8>::new(), "{name:?}");
            }
            Ok(())
        }

        #[tokio::test]
        async fn fetch_refuses_hostile_requests_with_fixed_text_and_never_echoes_them() -> TestResult
        {
            let feeds = Arc::new(FeedBook::default());
            let rig = rig(
                &config_of(
                    "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n",
                )?,
                &feeds,
            )?;
            let invalid = format!(
                r#"{{"status":"error","error":"{}"}}"#,
                Refusal::InvalidRequest.message()
            );
            let table: [(&str, &[u8], Option<&str>); 9] = [
                ("empty object", b"{}", None),
                ("not json", b"GET / HTTP/1.1", None),
                ("url not a string", br#"{"url":1}"#, None),
                (
                    "unknown key",
                    br#"{"url":"https://a.example/","x":1}"#,
                    None,
                ),
                (
                    "duplicate url",
                    br#"{"url":"https://a.example/","url":"https://b.example/"}"#,
                    None,
                ),
                (
                    "file scheme",
                    br#"{"url":"file:///etc/passwd"}"#,
                    Some("passwd"),
                ),
                (
                    "loopback literal",
                    br#"{"url":"http://127.0.0.1:9/secret"}"#,
                    Some("secret"),
                ),
                (
                    "userinfo",
                    br#"{"url":"https://user:hunter2@a.example/"}"#,
                    Some("hunter2"),
                ),
                (
                    "ipv6 literal",
                    br#"{"url":"http://[::1]/leak"}"#,
                    Some("leak"),
                ),
            ];
            for (label, request, leak) in table {
                let reply = rig.fetch(request).await?;
                assert!(
                    reply.starts_with(r#"{"status":"error","error":""#),
                    "{label}: {reply}"
                );
                if let Some(leak) = leak {
                    assert!(!reply.contains(leak), "{label}: {reply}");
                } else {
                    assert_eq!(reply, invalid, "{label}");
                }
            }
            Ok(())
        }

        #[tokio::test]
        async fn fetch_for_a_job_with_no_registered_feed_is_refused_before_any_lookup() -> TestResult
        {
            let feeds = Arc::new(FeedBook::default());
            let rig = rig(
                &config_of(
                    "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n",
                )?,
                &feeds,
            )?;
            let reply = rig.fetch(br#"{"url":"https://docs.example/page"}"#).await?;
            assert_eq!(
                reply,
                format!(
                    r#"{{"status":"error","error":"{}"}}"#,
                    Refusal::NotRecorded.message()
                )
            );
            Ok(())
        }

        #[tokio::test]
        async fn fetch_for_a_registered_job_records_its_intent_in_that_jobs_feed() -> TestResult {
            let feeds = Arc::new(FeedBook::default());
            let feed = register(&feeds, "job1");
            let other = register(&feeds, "job2");
            let config = config_of(
                "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\nfetch_connect_timeout_secs = 2\n",
            )?;
            let rig = rig(&config, &feeds)?;
            let reply = rig
                .fetch(br#"{"url":"https://nohost.invalid/page"}"#)
                .await?;
            assert!(reply.starts_with(r#"{"status":"error""#), "{reply}");
            assert!(!reply.contains(Refusal::NotRecorded.message()), "{reply}");
            let events = feed.lock().unwrap_or_else(PoisonError::into_inner).batch();
            assert!(!events.is_empty(), "the intent reached the feed of job1");
            let others = other.lock().unwrap_or_else(PoisonError::into_inner).batch();
            assert!(others.is_empty(), "job2 saw nothing");
            Ok(())
        }

        #[tokio::test]
        async fn fetch_after_the_feed_is_forgotten_is_refused_again() -> TestResult {
            let feeds = Arc::new(FeedBook::default());
            let _feed = register(&feeds, "job1");
            feeds.forget("job1");
            let rig = rig(
                &config_of(
                    "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n",
                )?,
                &feeds,
            )?;
            let reply = rig.fetch(br#"{"url":"https://docs.example/page"}"#).await?;
            assert!(reply.contains(Refusal::NotRecorded.message()), "{reply}");
            Ok(())
        }

        #[tokio::test]
        async fn the_egress_proxy_refuses_every_hostile_connect_with_the_one_403() -> TestResult {
            let feeds = Arc::new(FeedBook::default());
            let rig = rig(
                &config_of(
                    "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n",
                )?,
                &feeds,
            )?;
            let table: [(&str, &[u8]); 9] = [
                (
                    "host off the allow list",
                    b"CONNECT evil.example:443 HTTP/1.1\r\n\r\n",
                ),
                (
                    "allowed host, wrong port",
                    b"CONNECT api.anthropic.com:80 HTTP/1.1\r\n\r\n",
                ),
                ("ip literal", b"CONNECT 8.8.8.8:443 HTTP/1.1\r\n\r\n"),
                (
                    "userinfo trick",
                    b"CONNECT evil.example@api.anthropic.com:443 HTTP/1.1\r\n\r\n",
                ),
                (
                    "plain GET",
                    b"GET http://api.anthropic.com/ HTTP/1.1\r\n\r\n",
                ),
                (
                    "sibling domain",
                    b"CONNECT x.api.anthropic.com:443 HTTP/1.1\r\n\r\n",
                ),
                (
                    "loopback name off the list",
                    b"CONNECT localhost:443 HTTP/1.1\r\n\r\n",
                ),
                (
                    "metadata address",
                    b"CONNECT 169.254.169.254:443 HTTP/1.1\r\n\r\n",
                ),
                ("garbage", b"\x00\x01\x02\r\n\r\n"),
            ];
            for (label, head) in table {
                assert_eq!(rig.connect(head).await?, FORBIDDEN, "{label}");
            }
            Ok(())
        }

        #[tokio::test]
        async fn an_allowed_name_that_resolves_to_loopback_is_refused_by_the_pinned_dial()
        -> TestResult {
            let feeds = Arc::new(FeedBook::default());
            let config = config_of(
                "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\negress_allow = [\"localhost\"]\n",
            )?;
            let rig = rig(&config, &feeds)?;
            let got = rig
                .connect(b"CONNECT localhost:443 HTTP/1.1\r\n\r\n")
                .await?;
            assert_eq!(got, FORBIDDEN);
            Ok(())
        }

        mod broker_wired {
            use std::os::unix::fs::{PermissionsExt, symlink};
            use std::path::{Path, PathBuf};
            use std::process::Command;

            use fleet_proto::v1::{Job, JobState, ReportJobRequest};
            use tokio::sync::mpsc;

            use super::*;
            use crate::AgentLauncher;
            use crate::broker::{Broker, ExecError, GhExecutor, GitExecutor, PushTarget};
            use crate::jobsock::{JobContext, ServeFuture, Service};
            use crate::poller::{JobRunner, RunError, Shutdown};
            use crate::runner::{
                AgentRunner, AgentSpec, DirectLauncher, Launched, Launcher, RunConfig,
            };
            use crate::workspace::{RepoPolicy, Workspace, scratch_is_private};

            use super::super::super::{
                BrokerWiring, DaemonRunner, DynBroker, ERR_BROKER, JobServices, job_workspace,
            };
            use super::super::Recorder;

            const SYSTEMD: &str =
                "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\n";
            const LAUNCHES: Duration = Duration::from_secs(60);

            struct Fixture {
                dir: TempDir,
                origin: PathBuf,
                claude: PathBuf,
            }

            fn run_git(dir: &Path, args: &[&str]) -> TestResult {
                let status = Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                    .args(args)
                    .status()?;
                assert!(status.success(), "git {args:?}");
                Ok(())
            }

            fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
                let dir = TempDir::new()?;
                let origin = dir.path().join("origin.git");
                let seed = dir.path().join("seed");
                std::fs::create_dir_all(&origin)?;
                run_git(&origin, &["init", "--bare", "-b", "main"])?;
                run_git(
                    dir.path(),
                    &["clone", origin.to_str().unwrap_or(""), "seed"],
                )?;
                run_git(&seed, &["commit", "--allow-empty", "-m", "init"])?;
                run_git(&seed, &["push", "origin", "HEAD:main"])?;
                let claude = dir.path().join("claude");
                std::fs::write(
                    &claude,
                    "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '2.1.289 (Claude Code)'; fi\nexit 0\n",
                )?;
                std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
                Ok(Fixture {
                    dir,
                    origin,
                    claude,
                })
            }

            impl Fixture {
                fn jobs(&self) -> PathBuf {
                    self.dir.path().join("jobs")
                }

                fn job(&self, id: &str) -> Job {
                    Job {
                        job_id: id.into(),
                        repo: format!("file://{}", self.origin.display()),
                        base_ref: "main".into(),
                        attempt: 1,
                        ..Job::default()
                    }
                }

                fn services(&self) -> Result<JobServices, Box<dyn std::error::Error>> {
                    let mut config = config_of(SYSTEMD)?;
                    config.jobs_dir = self.jobs();
                    Ok(job_services(&config, &Arc::new(FeedBook::default())))
                }

                fn runner(
                    &self,
                    wired: &JobServices,
                    launcher: AgentLauncher,
                    spy: Spy,
                ) -> (
                    DaemonRunner<Recorder>,
                    mpsc::UnboundedReceiver<ReportJobRequest>,
                ) {
                    let (tx, rx) = mpsc::unbounded_channel();
                    let policy = RepoPolicy::new(Vec::<String>::new()).with_file_repos();
                    let workspace = Workspace::new(self.jobs()).with_policy(policy.clone());
                    let mut cfg = RunConfig::new(&self.claude, false);
                    cfg.repo_policy = policy;
                    let agent = AgentRunner::new(cfg, Recorder(tx), Redactor::default())
                        .with_launcher(Arc::new(spy))
                        .with_job_end(wired.end.clone());
                    let wiring = BrokerWiring {
                        registry: wired.broker.clone(),
                        launcher,
                        host: "github.com".to_owned(),
                        token: "tok".to_owned(),
                        redactor: Redactor::default(),
                    };
                    (
                        DaemonRunner::new(workspace, agent, "").with_broker(wiring),
                        rx,
                    )
                }
            }

            type OnLaunch = Arc<dyn Fn(&AgentSpec) + Send + Sync>;

            struct Spy {
                on_launch: OnLaunch,
                fail: bool,
            }

            impl Spy {
                fn new(on_launch: impl Fn(&AgentSpec) + Send + Sync + 'static) -> Self {
                    Self {
                        on_launch: Arc::new(on_launch),
                        fail: false,
                    }
                }

                const fn failing(mut self) -> Self {
                    self.fail = true;
                    self
                }
            }

            impl std::fmt::Debug for Spy {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.debug_struct("Spy").finish_non_exhaustive()
                }
            }

            impl Launcher for Spy {
                fn launch(&self, spec: AgentSpec) -> io::Result<Launched> {
                    (self.on_launch)(&spec);
                    if self.fail {
                        return Err(io::Error::other("spy"));
                    }
                    DirectLauncher.launch(spec)
                }
            }

            fn push_to<T>(log: &Arc<Mutex<Vec<T>>>, entry: T) {
                log.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(entry);
            }

            fn taken<T: Clone>(log: &Arc<Mutex<Vec<T>>>) -> Vec<T> {
                log.lock().unwrap_or_else(PoisonError::into_inner).clone()
            }

            async fn finished(
                runner: &DaemonRunner<Recorder>,
                job: Job,
            ) -> Result<Result<(), RunError>, Box<dyn std::error::Error>> {
                let (_trigger, shutdown) = Shutdown::channel();
                Ok(timeout(LAUNCHES, runner.run(job, shutdown)).await?)
            }

            fn succeeded(rx: &mut mpsc::UnboundedReceiver<ReportJobRequest>) -> bool {
                let mut done = false;
                while let Ok(report) = rx.try_recv() {
                    done |= report.terminal_state == Some(JobState::Succeeded as i32);
                }
                done
            }

            #[tokio::test]
            async fn the_broker_is_registered_with_a_private_scratch_before_the_agent_launches()
            -> TestResult {
                let fx = fixture()?;
                let wired = fx.services()?;
                let seen = Arc::new(Mutex::new(Vec::new()));
                let scratch = fx.jobs().join(".broker").join("job1");
                let spy = Spy::new({
                    let seen = Arc::clone(&seen);
                    let registry = wired.broker.clone();
                    let scratch = scratch.clone();
                    move |_| {
                        push_to(
                            &seen,
                            (registry.contains("job1"), scratch_is_private(&scratch)),
                        );
                    }
                });
                let (runner, mut rx) = fx.runner(&wired, AgentLauncher::Systemd, spy);
                let ended = finished(&runner, fx.job("job1")).await?;
                assert!(ended.is_ok(), "{ended:?}");
                assert_eq!(taken(&seen), [(true, true)]);
                assert!(succeeded(&mut rx));
                assert!(!wired.broker.contains("job1"), "unregistered at the end");
                assert!(!scratch.exists(), "scratch removed at the end");
                Ok(())
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn two_concurrent_jobs_get_their_own_broker_and_distinct_scratch_dirs()
            -> TestResult {
                let fx = fixture()?;
                let wired = fx.services()?;
                let seen = Arc::new(Mutex::new(Vec::new()));
                let gate = Arc::new((Mutex::new(None::<usize>), std::sync::Condvar::new()));
                let spy = Spy::new({
                    let seen = Arc::clone(&seen);
                    let gate = Arc::clone(&gate);
                    let registry = wired.broker.clone();
                    let jobs = fx.jobs();
                    move |spec| {
                        let id = spec
                            .cwd
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let scratch = jobs.join(".broker").join(&id);
                        let (live, both) = &*gate;
                        let mut live = live.lock().unwrap_or_else(PoisonError::into_inner);
                        push_to(&seen, (id, scratch.clone(), scratch_is_private(&scratch)));
                        if taken(&seen).len() == 2 {
                            *live = Some(registry.len());
                            drop(live);
                            both.notify_all();
                            return;
                        }
                        tokio::task::block_in_place(|| {
                            drop(
                                both.wait_timeout_while(live, LAUNCHES, |live| live.is_none())
                                    .unwrap_or_else(PoisonError::into_inner),
                            );
                        });
                    }
                });
                let (runner, _rx) = fx.runner(&wired, AgentLauncher::Systemd, spy);
                let runner = Arc::new(runner);
                let tasks: Vec<_> = ["job1", "job2"]
                    .into_iter()
                    .map(|id| {
                        let runner = Arc::clone(&runner);
                        let job = fx.job(id);
                        tokio::spawn(async move {
                            let (_trigger, shutdown) = Shutdown::channel();
                            runner.run(job, shutdown).await
                        })
                    })
                    .collect();
                for task in tasks {
                    let ended = timeout(LAUNCHES, task).await??;
                    assert!(ended.is_ok(), "{ended:?}");
                }
                let mut got = taken(&seen);
                got.sort();
                assert_eq!(got.len(), 2);
                assert_ne!(got[0].1, got[1].1, "distinct scratch dirs");
                assert!(got.iter().all(|entry| entry.2), "both private");
                assert_eq!(
                    *gate.0.lock().unwrap_or_else(PoisonError::into_inner),
                    Some(2),
                    "both brokers live while both launch"
                );
                assert!(wired.broker.is_empty());
                Ok(())
            }

            #[tokio::test]
            async fn a_reused_job_id_gets_a_fresh_scratch_dir() -> TestResult {
                let fx = fixture()?;
                let wired = fx.services()?;
                let stale = Workspace::new(fx.jobs()).create_broker_scratch("job1")?;
                std::fs::write(stale.join("leftover"), "old")?;
                let seen = Arc::new(Mutex::new(Vec::new()));
                let spy = Spy::new({
                    let seen = Arc::clone(&seen);
                    let stale = stale.clone();
                    move |_| {
                        push_to(
                            &seen,
                            (stale.join("leftover").exists(), scratch_is_private(&stale)),
                        );
                    }
                });
                let (runner, _rx) = fx.runner(&wired, AgentLauncher::Systemd, spy);
                let ended = finished(&runner, fx.job("job1")).await?;
                assert!(ended.is_ok(), "{ended:?}");
                assert_eq!(taken(&seen), [(false, true)]);
                Ok(())
            }

            #[tokio::test]
            async fn the_direct_launcher_registers_no_broker_and_makes_no_scratch() -> TestResult {
                let fx = fixture()?;
                let wired = fx.services()?;
                let seen = Arc::new(Mutex::new(Vec::new()));
                let spy = Spy::new({
                    let seen = Arc::clone(&seen);
                    let registry = wired.broker.clone();
                    let broker_dir = fx.jobs().join(".broker");
                    move |_| push_to(&seen, (registry.len(), broker_dir.exists()))
                });
                let (runner, mut rx) = fx.runner(&wired, AgentLauncher::Direct, spy);
                let ended = finished(&runner, fx.job("job1")).await?;
                assert!(ended.is_ok(), "{ended:?}");
                assert_eq!(taken(&seen), [(0, false)]);
                assert!(succeeded(&mut rx));
                Ok(())
            }

            #[tokio::test]
            async fn a_symlink_at_the_scratch_path_fails_the_job_and_the_agent_never_launches()
            -> TestResult {
                let fx = fixture()?;
                let wired = fx.services()?;
                let scratch = Workspace::new(fx.jobs()).create_broker_scratch("job1")?;
                std::fs::remove_dir_all(&scratch)?;
                let victim = fx.dir.path().join("victim");
                std::fs::create_dir(&victim)?;
                std::fs::write(victim.join("keep"), "x")?;
                symlink(&victim, &scratch)?;
                let launches = Arc::new(Mutex::new(Vec::new()));
                let spy = Spy::new({
                    let launches = Arc::clone(&launches);
                    move |_| push_to(&launches, ())
                });
                let (runner, mut rx) = fx.runner(&wired, AgentLauncher::Systemd, spy);
                let ended = finished(&runner, fx.job("job1")).await?;
                assert!(ended.is_err());
                assert!(taken(&launches).is_empty(), "never launched");
                assert_eq!(super::super::errors(&mut rx), vec![ERR_BROKER.to_owned()]);
                assert!(victim.join("keep").exists(), "target untouched");
                assert!(wired.broker.is_empty());
                Ok(())
            }

            #[tokio::test]
            async fn a_launch_error_leaves_no_publish_state_and_no_broker() -> TestResult {
                let fx = fixture()?;
                let wired = fx.services()?;
                let launches = Arc::new(Mutex::new(Vec::new()));
                let spy = Spy::new({
                    let launches = Arc::clone(&launches);
                    move |_| push_to(&launches, ())
                })
                .failing();
                let (runner, _rx) = fx.runner(&wired, AgentLauncher::Systemd, spy);
                let ended = finished(&runner, fx.job("job1")).await?;
                let _ = ended;
                assert_eq!(taken(&launches).len(), 1);
                assert!(
                    runner
                        .agent
                        .publishing
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_empty(),
                    "publish state leaked"
                );
                assert!(wired.broker.is_empty());
                assert!(!fx.jobs().join(".broker").join("job1").exists());
                Ok(())
            }

            struct Live;

            impl Service for Live {
                fn serve(&self, _: JobContext, mut stream: UnixStream) -> ServeFuture<'_> {
                    Box::pin(async move {
                        let _ = stream.write_all(b"live").await;
                    })
                }
            }

            async fn broker_bytes(rig: &Rig) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
                let mut stream = rig.open(ServiceName::Broker.as_str().as_bytes()).await?;
                let mut got = Vec::new();
                timeout(OUTER, stream.read_to_end(&mut got)).await??;
                Ok(got)
            }

            #[tokio::test]
            async fn a_connection_after_the_job_ended_reaches_no_broker() -> TestResult {
                let fx = fixture()?;
                let mut wired = fx.services()?;
                wired
                    .broker
                    .register("job1", Arc::new(DynBroker(Box::new(Live))))?;
                let rig = rig_with(std::mem::take(&mut wired.services))?;
                assert_eq!(broker_bytes(&rig).await?, b"live");
                let (tx, _rx) = mpsc::unbounded_channel();
                let agent = AgentRunner::new(
                    RunConfig::new("claude", false),
                    Recorder(tx),
                    Redactor::default(),
                )
                .with_job_end(wired.end.clone());
                agent.end_job(&fx.job("job1"));
                assert_eq!(broker_bytes(&rig).await?, Vec::<u8>::new());
                Ok(())
            }

            struct FakeGit;

            impl GitExecutor for FakeGit {
                fn push(
                    &self,
                    _: &PushTarget,
                ) -> impl Future<Output = Result<String, ExecError>> + Send {
                    std::future::ready(Ok("pushed".to_owned()))
                }

                fn fetch(&self) -> impl Future<Output = Result<String, ExecError>> + Send {
                    std::future::ready(Ok("fetched".to_owned()))
                }
            }

            struct FakeGh;

            impl GhExecutor for FakeGh {
                fn pr_create(
                    &self,
                    _: &PushTarget,
                    _: &str,
                    _: &str,
                ) -> impl Future<Output = Result<String, ExecError>> + Send {
                    std::future::ready(Err(ExecError))
                }

                fn pr_checks(
                    &self,
                    _: &PushTarget,
                    _: &str,
                ) -> impl Future<Output = Result<String, ExecError>> + Send {
                    std::future::ready(Err(ExecError))
                }
            }

            async fn ask(rig: &Rig, request: &[u8]) -> Result<String, Box<dyn std::error::Error>> {
                let stream = rig.open(ServiceName::Broker.as_str().as_bytes()).await?;
                let (read, mut write) = stream.into_split();
                write_frame(&mut write, request).await?;
                let mut read = BufReader::new(read);
                let frame = timeout(OUTER, read_frame(&mut read)).await??;
                Ok(String::from_utf8(frame)?)
            }

            #[tokio::test]
            async fn a_registered_broker_answers_requests_over_the_job_socket() -> TestResult {
                let fx = fixture()?;
                let mut wired = fx.services()?;
                let broker = Broker::new(
                    AgentLauncher::Systemd,
                    &fx.job("job1"),
                    FakeGit,
                    FakeGh,
                    Redactor::default(),
                )?;
                wired
                    .broker
                    .register("job1", Arc::new(DynBroker(Box::new(broker))))?;
                let rig = rig_with(std::mem::take(&mut wired.services))?;
                assert_eq!(
                    ask(&rig, br#"{"op":"fetch"}"#).await?,
                    r#"{"status":"done","output":"fetched"}"#
                );
                let hostile =
                    ask(&rig, br#"{"op":"fetch","repo":"https://evil.example/x"}"#).await?;
                assert!(hostile.contains("invalid_request"), "{hostile}");
                assert!(!hostile.contains("evil"), "{hostile}");
                Ok(())
            }

            #[test]
            fn the_job_group_reaches_the_workspace_the_broker_clones_for_its_mirror() -> TestResult
            {
                let config = config_of("")?;
                let mut run = RunConfig::new("claude", false);
                run.job_gid = Some(4242);
                let workspace = job_workspace(&config, &mut run);
                assert_eq!(workspace.job_group(), Some(4242));
                Ok(())
            }
        }

        mod ended {
            use std::os::unix::fs::PermissionsExt;
            use std::path::Path;
            use std::process::Command;

            use fleet_proto::v1::{Job, JobState, ReportJobReply, ReportJobRequest};
            use tokio::sync::mpsc;
            use tonic::Status;

            use super::*;
            use crate::connect_proxy::ProxyStats;
            use crate::fetch_service::FetchRecorder;
            use crate::jobsock::{JobContext, PerJob, ServeFuture, Service};
            use crate::poller::JobRunner;
            use crate::runner::{AgentRunner, Reporter, RunConfig};
            use crate::telemetry::{FetchPhase, FetchRecordError};
            use crate::workspace::{RepoPolicy, Workspace};

            use super::super::super::{DaemonRunner, DynBroker, JobServices};

            const URL: &str = "https://nohost.invalid/page";
            const FETCH: &[u8] = br#"{"url":"https://nohost.invalid/page"}"#;
            const HOSTILE: &[u8] = b"CONNECT localhost:443 HTTP/1.1\r\n\r\n";
            const CONFIG: &str = "agent_launcher = \"systemd\"\nclaude_bin = \"/usr/local/bin/claude-real\"\nfetch_max_per_job = 1\nfetch_connect_timeout_secs = 2\n";

            struct Probe;

            impl Service for Probe {
                fn serve(&self, _: JobContext, stream: UnixStream) -> ServeFuture<'_> {
                    Box::pin(async move { drop(stream) })
                }
            }

            struct Wiring {
                feeds: Arc<FeedBook>,
                registry: PerJob<Probe>,
                rig: Rig,
                services: JobServices,
                end: crate::runner::JobEnd,
            }

            fn wiring() -> Result<Wiring, Box<dyn std::error::Error>> {
                let feeds = Arc::new(FeedBook::default());
                let mut services = job_services(&config_of(CONFIG)?, &feeds);
                let registry = PerJob::new();
                registry.register("job1", Arc::new(Probe))?;
                services
                    .broker
                    .register("job1", Arc::new(DynBroker(Box::new(Probe))))?;
                let end = services.end.clone().unregistering(registry.clone());
                let rig = rig_with(std::mem::take(&mut services.services))?;
                Ok(Wiring {
                    feeds,
                    registry,
                    rig,
                    services,
                    end,
                })
            }

            fn job(id: &str) -> Job {
                Job {
                    job_id: id.into(),
                    repo: "file:///nonexistent.git".into(),
                    base_ref: "main".into(),
                    attempt: 1,
                    ..Job::default()
                }
            }

            impl Wiring {
                fn agent<R: Reporter>(&self, cfg: RunConfig, reporter: R) -> AgentRunner<R> {
                    AgentRunner::new(cfg, reporter, Redactor::default())
                        .with_feed_book(Arc::clone(&self.feeds))
                        .with_job_end(self.end.clone())
                }

                async fn spend(&self) -> TestResult {
                    register(&self.feeds, "job1");
                    let first = self.rig.fetch(FETCH).await?;
                    assert!(!first.contains(Refusal::CapReached.message()), "{first}");
                    let second = self.rig.fetch(FETCH).await?;
                    assert!(second.contains(Refusal::CapReached.message()), "{second}");
                    assert_eq!(self.rig.connect(HOSTILE).await?, FORBIDDEN);
                    assert_eq!(self.services.proxy.stats("job1").refusals, 1);
                    assert!(self.registry.contains("job1"));
                    assert!(self.services.broker.contains("job1"));
                    Ok(())
                }

                async fn assert_cleared(&self) -> TestResult {
                    assert!(!self.registry.contains("job1"), "registry entry");
                    assert!(!self.services.broker.contains("job1"), "broker entry");
                    assert_eq!(
                        self.feeds.record("job1", URL, FetchPhase::Intent),
                        Err(FetchRecordError::Closed),
                        "feed"
                    );
                    assert_eq!(self.services.proxy.stats("job1"), ProxyStats::default());
                    register(&self.feeds, "job1");
                    let first = self.rig.fetch(FETCH).await?;
                    assert!(!first.contains(Refusal::CapReached.message()), "{first}");
                    let second = self.rig.fetch(FETCH).await?;
                    assert!(second.contains(Refusal::CapReached.message()), "{second}");
                    Ok(())
                }
            }

            struct Cancelling;

            impl Reporter for Cancelling {
                fn job_layers(
                    &self,
                    _request: fleet_proto::v1::GetJobLayersRequest,
                ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
                {
                    std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
                }
                fn report(
                    &self,
                    _: ReportJobRequest,
                ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
                    std::future::ready(Ok(ReportJobReply {
                        cancel_requested: true,
                        ..ReportJobReply::default()
                    }))
                }
            }

            struct Panicking;

            impl Reporter for Panicking {
                fn job_layers(
                    &self,
                    _request: fleet_proto::v1::GetJobLayersRequest,
                ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
                {
                    std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
                }
                fn report(
                    &self,
                    _: ReportJobRequest,
                ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
                    assert!(std::hint::black_box(false), "boom");
                    std::future::ready(Ok(ReportJobReply::default()))
                }
            }

            fn slow_prepare(dir: &Path) -> Result<Workspace, io::Error> {
                let git = super::super::script(dir, "sleep 30")?;
                Ok(super::super::workspace(dir, &git))
            }

            fn fast() -> RunConfig {
                let mut cfg = RunConfig::new("claude", false);
                cfg.report_interval = Duration::from_millis(100);
                cfg
            }

            #[tokio::test]
            async fn a_lost_lease_clears_every_service_and_the_next_job_starts_at_zero()
            -> TestResult {
                let wiring = wiring()?;
                wiring.spend().await?;
                let dir = TempDir::new()?;
                let (tx, _rx) = mpsc::unbounded_channel();
                let runner = DaemonRunner::new(
                    slow_prepare(dir.path())?,
                    wiring.agent(fast(), super::super::Stale(tx)),
                    "",
                );
                let (_trigger, shutdown) = crate::poller::Shutdown::channel();
                let ended =
                    timeout(Duration::from_secs(20), runner.run(job("job1"), shutdown)).await?;
                assert!(ended.is_err());
                wiring.assert_cleared().await
            }

            #[tokio::test]
            async fn a_cancelled_job_clears_every_service_and_the_next_job_starts_at_zero()
            -> TestResult {
                let wiring = wiring()?;
                wiring.spend().await?;
                let dir = TempDir::new()?;
                let runner = DaemonRunner::new(
                    slow_prepare(dir.path())?,
                    wiring.agent(fast(), Cancelling),
                    "",
                );
                let (_trigger, shutdown) = crate::poller::Shutdown::channel();
                let ended =
                    timeout(Duration::from_secs(20), runner.run(job("job1"), shutdown)).await?;
                assert!(ended.is_err());
                wiring.assert_cleared().await
            }

            #[tokio::test]
            async fn a_panicking_job_clears_every_service_and_the_next_job_starts_at_zero()
            -> TestResult {
                let wiring = wiring()?;
                wiring.spend().await?;
                let dir = TempDir::new()?;
                let runner = Arc::new(DaemonRunner::new(
                    slow_prepare(dir.path())?,
                    wiring.agent(fast(), Panicking),
                    "",
                ));
                let (_trigger, shutdown) = crate::poller::Shutdown::channel();
                let task = tokio::spawn(async move { runner.run(job("job1"), shutdown).await });
                let joined = timeout(Duration::from_secs(20), task).await?;
                assert!(joined.is_err_and(|err| err.is_panic()));
                wiring.assert_cleared().await
            }

            fn git(dir: &Path, args: &[&str]) -> TestResult {
                let status = Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                    .args(args)
                    .status()?;
                assert!(status.success(), "git {args:?}");
                Ok(())
            }

            #[tokio::test]
            async fn a_job_that_succeeds_clears_every_service_and_the_next_job_starts_at_zero()
            -> TestResult {
                let wiring = wiring()?;
                wiring.spend().await?;
                let dir = TempDir::new()?;
                let origin = dir.path().join("origin.git");
                let seed = dir.path().join("seed");
                std::fs::create_dir_all(&origin)?;
                git(&origin, &["init", "--bare", "-b", "main"])?;
                git(
                    dir.path(),
                    &["clone", origin.to_str().unwrap_or(""), "seed"],
                )?;
                git(&seed, &["commit", "--allow-empty", "-m", "init"])?;
                git(&seed, &["push", "origin", "HEAD:main"])?;
                let claude = dir.path().join("claude");
                std::fs::write(
                    &claude,
                    "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '2.1.289 (Claude Code)'; fi\nexit 0\n",
                )?;
                std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
                let (tx, mut rx) = mpsc::unbounded_channel();
                let policy = RepoPolicy::new(Vec::<String>::new()).with_file_repos();
                let workspace = Workspace::new(dir.path().join("jobs")).with_policy(policy.clone());
                let mut cfg = RunConfig::new(&claude, false);
                cfg.repo_policy = policy;
                let runner =
                    DaemonRunner::new(workspace, wiring.agent(cfg, super::super::Recorder(tx)), "");
                let mut job = job("job1");
                job.repo = format!("file://{}", origin.display());
                let (_trigger, shutdown) = crate::poller::Shutdown::channel();
                let ended = timeout(Duration::from_secs(60), runner.run(job, shutdown)).await?;
                assert!(ended.is_ok(), "{ended:?}");
                let mut succeeded = false;
                while let Ok(report) = rx.try_recv() {
                    succeeded |= report.terminal_state == Some(JobState::Succeeded as i32);
                }
                assert!(succeeded, "the job reached its SUCCEEDED report");
                wiring.assert_cleared().await
            }

            #[tokio::test]
            async fn ending_a_job_twice_and_ending_an_unknown_job_are_harmless() -> TestResult {
                let wiring = wiring()?;
                wiring.spend().await?;
                let (tx, _rx) = mpsc::unbounded_channel();
                let agent = wiring.agent(fast(), super::super::Recorder(tx));
                agent.end_job(&job("job2"));
                agent.end_job(&job("never"));
                assert!(wiring.registry.contains("job1"), "other ids leave job1");
                assert_eq!(wiring.services.proxy.stats("job1").refusals, 1);
                let capped = wiring.rig.fetch(FETCH).await?;
                assert!(capped.contains(Refusal::CapReached.message()), "{capped}");
                agent.end_job(&job("job1"));
                agent.end_job(&job("job1"));
                wiring.assert_cleared().await
            }

            #[tokio::test]
            async fn ending_a_job_while_its_fetch_is_in_flight_does_not_hang_or_revive_it()
            -> TestResult {
                let wiring = wiring()?;
                register(&wiring.feeds, "job1");
                let (tx, _rx) = mpsc::unbounded_channel();
                let agent = wiring.agent(fast(), super::super::Recorder(tx));
                let ender = async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    agent.end_job(&job("job1"));
                };
                let (reply, ()) = tokio::join!(wiring.rig.fetch(FETCH), ender);
                let reply = reply?;
                assert!(reply.starts_with(r#"{"status":"error""#), "{reply}");
                wiring.assert_cleared().await
            }
        }
    }
}

#[cfg(test)]
mod token_wiring_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;

    use fleet_core::Redactor;
    use fleet_proto::v1::fleet_worker_server::{FleetWorker, FleetWorkerServer};
    use fleet_proto::v1::{
        ClaimJobReply, ClaimJobRequest, GetJobCredentialsReply, GetJobCredentialsRequest,
        GetJobTranscriptReply, GetJobTranscriptRequest, GetProfileBlobReply, GetProfileBlobRequest,
        GitIdentity, Job, JobCredential, ReportJobReply, ReportJobRequest,
    };
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::{Request, Response, Status};

    use super::*;
    use crate::broker::{GhExecutor, PushTarget};
    use crate::cred::{Clock, CredentialClient};

    const OLD: &str = "ghs_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
    const NEW: &str = "ghs_ZyXwVuTsRqPoNmLkJiHgFeDcBa9876543210";
    const EXPIRES_MS: u64 = 4_000_000_000_000;
    const MINUTE_MS: u64 = 60 * 1000;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[derive(Debug)]
    struct TestClock(AtomicU64);

    impl Clock for TestClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    struct Quiet;

    impl Reporter for Quiet {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            _: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            std::future::ready(Ok(ReportJobReply::default()))
        }
    }

    struct Minting(AtomicUsize, Option<(&'static str, &'static str)>);

    #[tonic::async_trait]
    impl FleetWorker for Minting {
        async fn claim_job(
            &self,
            _: Request<ClaimJobRequest>,
        ) -> Result<Response<ClaimJobReply>, Status> {
            Err(Status::unimplemented("unused"))
        }

        async fn get_profile_blob(
            &self,
            _: Request<GetProfileBlobRequest>,
        ) -> Result<Response<GetProfileBlobReply>, Status> {
            Err(Status::unimplemented("unused"))
        }

        async fn get_job_layers(
            &self,
            _: Request<fleet_proto::v1::GetJobLayersRequest>,
        ) -> Result<Response<fleet_proto::v1::GetJobLayersReply>, Status> {
            Ok(Response::new(fleet_proto::v1::GetJobLayersReply::default()))
        }

        async fn get_job_transcript(
            &self,
            _: Request<GetJobTranscriptRequest>,
        ) -> Result<Response<GetJobTranscriptReply>, Status> {
            Err(Status::unimplemented("unused"))
        }

        async fn get_job_environment(
            &self,
            _: Request<fleet_proto::v1::GetJobEnvironmentRequest>,
        ) -> Result<Response<fleet_proto::v1::GetJobEnvironmentReply>, Status> {
            Ok(Response::new(fleet_proto::v1::GetJobEnvironmentReply {
                secrets: vec![fleet_proto::v1::JobEnvironmentSecret {
                    name: "KEY".into(),
                    value: ENV_VALUE.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }))
        }

        async fn get_job_credentials(
            &self,
            _: Request<GetJobCredentialsRequest>,
        ) -> Result<Response<GetJobCredentialsReply>, Status> {
            let call = self.0.fetch_add(1, Ordering::SeqCst);
            let wire = |kind: &str, value: &str| JobCredential {
                kind: kind.into(),
                shape: "static_secret".into(),
                value: value.into(),
                expires_at_ms: None,
                git_identity: None,
            };
            let github = JobCredential {
                expires_at_ms: Some(EXPIRES_MS),
                git_identity: Some(GitIdentity {
                    name: "fleet-bot[bot]".into(),
                    email: "123456+fleet-bot[bot]@users.noreply.github.com".into(),
                }),
                ..wire(
                    "github_installation_token",
                    if call == 0 { OLD } else { NEW },
                )
            };
            let (credentials, hosts) = match self.1 {
                None => (vec![github], Vec::new()),
                Some((host, kind)) => {
                    let credential = if kind == "forgejo" {
                        wire("forgejo_pat", FORGEJO_PAT)
                    } else {
                        github.clone()
                    };
                    let entry = fleet_proto::v1::JobHostCredential {
                        host: host.into(),
                        host_kind: kind.into(),
                        allow_private: false,
                        approved_ips: Vec::new(),
                        credential: Some(credential),
                    };
                    let credentials = if kind == "forgejo" {
                        Vec::new()
                    } else {
                        vec![github]
                    };
                    (credentials, vec![entry])
                }
            };
            Ok(Response::new(GetJobCredentialsReply { credentials, hosts }))
        }

        async fn report_job(
            &self,
            _: Request<ReportJobRequest>,
        ) -> Result<Response<ReportJobReply>, Status> {
            Err(Status::unimplemented("unused"))
        }

        async fn report_shell_log(
            &self,
            _: Request<fleet_proto::v1::ReportShellLogRequest>,
        ) -> Result<Response<fleet_proto::v1::ReportShellLogReply>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn report_timing(
            &self,
            _: Request<fleet_proto::v1::ReportTimingRequest>,
        ) -> Result<Response<fleet_proto::v1::ReportTimingReply>, Status> {
            Err(Status::unimplemented("not used"))
        }
    }

    fn script(dir: &Path, name: &str, body: &str) -> Result<PathBuf, std::io::Error> {
        let path = dir.join(name);
        std::fs::write(&path, body)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    async fn runner_holding(
        dir: &Path,
        git: &Path,
    ) -> Result<(DaemonRunner<Quiet>, Arc<TestClock>), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetWorkerServer::new(Minting(AtomicUsize::new(0), None)))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let clock = Arc::new(TestClock((EXPIRES_MS - 20 * MINUTE_MS).into()));
        let book = Arc::new(
            CredentialBook::new(CredentialClient::new(channel(&url)?, "tok-0123456789")?)
                .with_clock(clock.clone()),
        );
        book.fetch("job1", 1, "box").await?;
        let workspace = Workspace::new(dir.join("jobs"))
            .with_policy(RepoPolicy::new(["github.com"]))
            .with_git(git, Duration::from_secs(30));
        let agent = AgentRunner::new(login_config(), Quiet, Redactor::default());
        Ok((
            DaemonRunner::new(workspace, agent, "box").with_credentials(book),
            clock,
        ))
    }

    fn login_config() -> RunConfig {
        let mut config = RunConfig::new("claude", false);
        config.logins_dir = Some(PathBuf::from("/logins"));
        config
    }

    fn job() -> Job {
        Job {
            job_id: "job1".into(),
            attempt: 1,
            claude_login: "work".into(),
            repo: "https://github.com/o/r.git".into(),
            ..Job::default()
        }
    }

    const ENV_VALUE: &str = "env-value-0123456789abcdef";
    const FORGEJO_PAT: &str = "0123456789abcdef0123456789abcdef01234567";
    const FORGEJO_HOST: &str = "git.example.org";
    const FORGEJO_REPO: &str = "https://git.example.org/o/r.git";

    async fn hosted<Rep: Reporter + Send + Sync + 'static>(
        entry: Option<(&'static str, &'static str)>,
        capture: Rep,
        admitted: Arc<crate::netguard::RepoHostBook>,
    ) -> Result<(DaemonRunner<Rep>, Arc<CredentialBook>), Box<dyn std::error::Error>> {
        hosted_with(entry, capture, admitted, None, None).await
    }

    async fn hosted_with<Rep: Reporter + Send + Sync + 'static>(
        entry: Option<(&'static str, &'static str)>,
        capture: Rep,
        admitted: Arc<crate::netguard::RepoHostBook>,
        git: Option<&Path>,
        policy: Option<RepoPolicy>,
    ) -> Result<(DaemonRunner<Rep>, Arc<CredentialBook>), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetWorkerServer::new(Minting(AtomicUsize::new(0), entry)))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let book = Arc::new(CredentialBook::new(CredentialClient::new(
            channel(&url)?,
            "tok-0123456789",
        )?));
        let agent = AgentRunner::new(login_config(), capture, Redactor::default())
            .with_job_end(JobEnd::new().on_end(book.end_hook()));
        let dir = tempfile::TempDir::new()?;
        let mut workspace = Workspace::new(dir.path().join("jobs"));
        if let Some(policy) = policy {
            workspace = workspace.with_policy(policy);
        }
        if let Some(git) = git {
            workspace = workspace.with_git(git, Duration::from_secs(30));
        }
        let runner = DaemonRunner::new(workspace, agent, "box")
            .with_credentials(Arc::clone(&book))
            .with_repo_hosts(Arc::new(move |id, admission| {
                vec![admitted.admit(id, admission)]
            }));
        Ok((runner, book))
    }

    fn captured(seen: &Arc<std::sync::Mutex<Vec<ReportJobRequest>>>) -> Vec<Option<String>> {
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|report| report.error.clone())
            .collect()
    }

    #[tokio::test]
    async fn a_forgejo_job_admits_its_host_for_as_long_as_the_guards_live() -> TestResult {
        let admitted = Arc::<crate::netguard::RepoHostBook>::default();
        let (runner, book) = hosted(
            Some((FORGEJO_HOST, "forgejo")),
            Capturing(Arc::default()),
            Arc::clone(&admitted),
        )
        .await?;
        let job = Job {
            claude_login: "work".into(),
            repo: FORGEJO_REPO.into(),
            ..job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        let guards = runner
            .fetch_credentials(&job, shutdown)
            .await
            .map_err(|_| "fetch refused")?;
        assert_eq!(guards.len(), 1);
        assert_eq!(
            admitted.get("job1").map(|a| a.host().to_owned()).as_deref(),
            Some(FORGEJO_HOST)
        );
        assert!(book.get("job1").is_some());
        drop(guards);
        assert!(admitted.get("job1").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_forgejo_job_never_refreshes_so_its_admission_stays() -> TestResult {
        let admitted = Arc::<crate::netguard::RepoHostBook>::default();
        let (runner, book) = hosted(
            Some((FORGEJO_HOST, "forgejo")),
            Capturing(Arc::default()),
            Arc::clone(&admitted),
        )
        .await?;
        let job = Job {
            claude_login: "work".into(),
            repo: FORGEJO_REPO.into(),
            ..job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        let _guards = runner
            .fetch_credentials(&job, shutdown)
            .await
            .map_err(|_| "fetch refused")?;
        let held = book.get("job1").ok_or("held")?;
        let admission = admitted.get("job1").ok_or("admitted")?;
        assert_eq!(held.app_expires_at_ms(), None);
        assert!(book.refresh_if_due("job1").await?.is_none());
        assert!(Arc::ptr_eq(&held, &book.get("job1").ok_or("held")?));
        assert!(Arc::ptr_eq(
            &admission,
            &admitted.get("job1").ok_or("admitted")?
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_reply_for_another_host_than_the_repo_fails_the_job_and_revokes_the_token()
    -> TestResult {
        for repo in [
            "https://github.com/o/r.git",
            "https://git.example.org.evil.example/o/r.git",
            "https://other.example.org/o/r.git",
            "/tmp/r.git",
        ] {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let admitted = Arc::<crate::netguard::RepoHostBook>::default();
            let (runner, book) = hosted(
                Some((FORGEJO_HOST, "forgejo")),
                Capturing(Arc::clone(&seen)),
                Arc::clone(&admitted),
            )
            .await?;
            let job = Job {
                claude_login: "work".into(),
                repo: repo.into(),
                ..job()
            };
            let (_trigger, shutdown) = Shutdown::channel();
            assert!(
                runner.fetch_credentials(&job, shutdown).await.is_err(),
                "{repo}"
            );
            assert!(book.get("job1").is_none(), "{repo}");
            assert!(admitted.get("job1").is_none(), "{repo}");
            assert_eq!(
                captured(&seen).last().cloned().flatten().as_deref(),
                Some(crate::cred::CredentialFailure::Malformed.reason()),
                "{repo}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_github_entry_and_an_empty_host_set_admit_nothing_and_keep_the_credentials()
    -> TestResult {
        for entry in [Some(("github.com", "github")), None] {
            let admitted = Arc::<crate::netguard::RepoHostBook>::default();
            let (runner, book) =
                hosted(entry, Capturing(Arc::default()), Arc::clone(&admitted)).await?;
            let (_trigger, shutdown) = Shutdown::channel();
            let guards = runner
                .fetch_credentials(&job(), shutdown)
                .await
                .map_err(|_| "fetch refused")?;
            assert!(guards.is_empty(), "{entry:?}");
            assert!(admitted.get("job1").is_none(), "{entry:?}");
            assert!(book.get("job1").is_some(), "{entry:?}");
        }
        Ok(())
    }

    struct Watching(
        Arc<crate::netguard::RepoHostBook>,
        Arc<std::sync::Mutex<Vec<bool>>>,
    );

    impl Reporter for Watching {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            _: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            self.1
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(self.0.get("job1").is_some());
            std::future::ready(Ok(ReportJobReply::default()))
        }
    }

    #[tokio::test]
    async fn the_admission_outlives_the_credential_step_and_ends_with_a_failed_run() -> TestResult {
        let admitted = Arc::<crate::netguard::RepoHostBook>::default();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (runner, book) = hosted(
            Some((FORGEJO_HOST, "forgejo")),
            Watching(Arc::clone(&admitted), Arc::clone(&seen)),
            Arc::clone(&admitted),
        )
        .await?;
        let job = Job {
            claude_login: "work".into(),
            repo: FORGEJO_REPO.into(),
            has_environment: true,
            ..job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(runner.run(job, shutdown).await.is_err());
        let during = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(during.last(), Some(&true), "{during:?}");
        assert!(admitted.get("job1").is_none());
        assert!(book.get("job1").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn the_admission_outlives_the_environment_step_when_the_workspace_fails_later()
    -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let git = script(dir.path(), "git", "#!/bin/sh\nexit 1\n")?;
        let admitted = Arc::<crate::netguard::RepoHostBook>::default();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (runner, book) = hosted_with(
            Some((FORGEJO_HOST, "forgejo")),
            Watching(Arc::clone(&admitted), Arc::clone(&seen)),
            Arc::clone(&admitted),
            Some(&git),
            None,
        )
        .await?;
        let job = Job {
            claude_login: "work".into(),
            repo: FORGEJO_REPO.into(),
            has_environment: false,
            ..job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        assert!(runner.run(job, shutdown).await.is_err());
        let during = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(during.last(), Some(&true), "{during:?}");
        assert!(admitted.get("job1").is_none());
        assert!(book.get("job1").is_none());
        Ok(())
    }

    fn recorder(dir: &Path) -> Result<(PathBuf, PathBuf), std::io::Error> {
        let log = dir.join("calls");
        let body = format!(
            "#!/bin/sh\n{{ echo \"ARGS $*\"; env | sort; echo END; }} >> {}\nexit 0\n",
            log.display()
        );
        Ok((script(dir, "git", &body)?, log))
    }

    fn fetch_env(
        log: &Path,
    ) -> Result<std::collections::BTreeMap<String, String>, Box<dyn std::error::Error>> {
        let text = std::fs::read_to_string(log)?;
        let mut current: Option<(String, std::collections::BTreeMap<String, String>)> = None;
        for line in text.lines() {
            if let Some(args) = line.strip_prefix("ARGS ") {
                current = Some((args.to_owned(), std::collections::BTreeMap::new()));
            } else if line == "END" {
                if let Some((args, env)) = current.take()
                    && args.contains(" fetch ")
                    && args.contains("--prune")
                {
                    return Ok(env);
                }
            } else if let (Some((_, env)), Some((name, value))) =
                (current.as_mut(), line.split_once('='))
            {
                env.insert(name.to_owned(), value.to_owned());
            }
        }
        Err("no fetch call".into())
    }

    #[tokio::test]
    async fn a_forgejo_entry_builds_a_workspace_that_clones_with_that_hosts_token() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let (git, log) = recorder(dir.path())?;
        let admitted = Arc::<crate::netguard::RepoHostBook>::default();
        let (runner, _book) = hosted_with(
            Some((FORGEJO_HOST, "forgejo")),
            Capturing(Arc::default()),
            Arc::clone(&admitted),
            Some(&git),
            None,
        )
        .await?;
        let job = Job {
            claude_login: "work".into(),
            repo: FORGEJO_REPO.into(),
            ..job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        let _guards = runner
            .fetch_credentials(&job, shutdown)
            .await
            .map_err(|_| "fetch refused")?;
        runner
            .workspace_for(&job)
            .fetch_mirror(FORGEJO_REPO)
            .await?;
        let env = fetch_env(&log)?;
        assert_eq!(env["FLEETD_ASKPASS_HOST"], FORGEJO_HOST);
        assert_eq!(env["GH_TOKEN"], FORGEJO_PAT);
        Ok(())
    }

    #[tokio::test]
    async fn a_github_entry_never_sets_a_token_host_when_the_policy_has_none() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let (git, log) = recorder(dir.path())?;
        let admitted = Arc::<crate::netguard::RepoHostBook>::default();
        let (runner, _book) = hosted_with(
            Some(("github.com", "github")),
            Capturing(Arc::default()),
            Arc::clone(&admitted),
            Some(&git),
            Some(RepoPolicy::new(["github.com"]).with_token_host(None)),
        )
        .await?;
        let (_trigger, shutdown) = Shutdown::channel();
        let _guards = runner
            .fetch_credentials(&job(), shutdown)
            .await
            .map_err(|_| "fetch refused")?;
        runner
            .workspace_for(&job())
            .fetch_mirror("https://github.com/o/r.git")
            .await?;
        let env = fetch_env(&log)?;
        assert!(!env.contains_key("GH_TOKEN"), "{env:?}");
        assert!(!env.contains_key("FLEETD_ASKPASS_HOST"), "{env:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_github_entry_never_admits_a_repo_host_the_policy_does_not_list() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let (git, log) = recorder(dir.path())?;
        let admitted = Arc::<crate::netguard::RepoHostBook>::default();
        let (runner, _book) = hosted_with(
            Some(("github.com", "github")),
            Capturing(Arc::default()),
            Arc::clone(&admitted),
            Some(&git),
            Some(RepoPolicy::new(["other.example.org"]).with_token_host(None)),
        )
        .await?;
        let (_trigger, shutdown) = Shutdown::channel();
        let _guards = runner
            .fetch_credentials(&job(), shutdown)
            .await
            .map_err(|_| "fetch refused")?;
        assert!(
            runner
                .workspace_for(&job())
                .fetch_mirror("https://github.com/o/r.git")
                .await
                .is_err()
        );
        assert!(!log.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_forgejo_entry_with_no_admit_hook_admits_nothing() -> TestResult {
        let admitted = Arc::<crate::netguard::RepoHostBook>::default();
        let (runner, _book) = hosted(
            Some((FORGEJO_HOST, "forgejo")),
            Capturing(Arc::default()),
            Arc::clone(&admitted),
        )
        .await?;
        let runner = DaemonRunner {
            repo_hosts: None,
            ..runner
        };
        let job = Job {
            claude_login: "work".into(),
            repo: FORGEJO_REPO.into(),
            ..job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        let guards = runner
            .fetch_credentials(&job, shutdown)
            .await
            .map_err(|_| "fetch refused")?;
        assert!(guards.is_empty());
        assert!(admitted.get("job1").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_fetched_environment_is_held_and_masked_for_the_rest_of_the_job() -> TestResult {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetWorkerServer::new(Minting(AtomicUsize::new(0), None)))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let dir = tempfile::TempDir::new()?;
        let agent = AgentRunner::new(login_config(), Quiet, Redactor::default());
        let client = EnvironmentClient::new(channel(&url)?, "tok-0123456789")?;
        let runner = DaemonRunner::new(Workspace::new(dir.path().join("jobs")), agent, "box")
            .with_environment(Arc::new(client));
        let job = Job {
            has_environment: true,
            ..job()
        };
        let (_trigger, shutdown) = Shutdown::channel();
        let held = runner
            .fetch_environment(&job, shutdown)
            .await
            .map_err(|_| "fetch refused")?
            .ok_or("nothing held")?;
        assert_eq!(held.get("KEY"), Some(ENV_VALUE));
        assert_eq!(
            runner
                .agent
                .job_redactor("job1")
                .redact_str(&format!("x {ENV_VALUE} y")),
            "x [REDACTED] y"
        );
        Ok(())
    }

    struct Capturing(Arc<std::sync::Mutex<Vec<ReportJobRequest>>>);

    impl Reporter for Capturing {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request);
            std::future::ready(Ok(ReportJobReply::default()))
        }
    }

    fn scripted() -> ReleasedEnvironment {
        ReleasedEnvironment::from_reply(fleet_proto::v1::GetJobEnvironmentReply {
            scripts: vec![fleet_proto::v1::EnvironmentScriptSpec {
                name: "deps".into(),
                body: "#!/bin/sh\ntrue\n".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn scripts_without_a_configured_setup_runner_fail_the_job_in_the_setup_phase()
    -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = AgentRunner::new(
            login_config(),
            Capturing(Arc::clone(&seen)),
            Redactor::default(),
        );
        let runner = DaemonRunner::new(Workspace::new(dir.path().join("jobs")), agent, "box");
        let job = job();
        let held = scripted();
        assert!(runner.require_setup(&job, Some(&held)).await.is_err());
        let last = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last()
            .cloned()
            .ok_or("no report")?;
        assert_eq!(last.phase, "SETUP");
        assert_eq!(last.error.as_deref(), Some(ERR_SETUP_UNAVAILABLE));
        Ok(())
    }

    #[tokio::test]
    async fn no_scripts_need_no_setup_runner() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let agent = AgentRunner::new(login_config(), Quiet, Redactor::default());
        let runner = DaemonRunner::new(Workspace::new(dir.path().join("jobs")), agent, "box");
        let empty =
            ReleasedEnvironment::from_reply(fleet_proto::v1::GetJobEnvironmentReply::default());
        assert!(runner.require_setup(&job(), Some(&empty)).await.is_ok());
        assert!(runner.require_setup(&job(), None).await.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn the_mirror_fetch_of_one_workspace_resolves_the_token_again_after_a_refresh()
    -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let log = dir.path().join("tokens");
        let git = script(
            dir.path(),
            "git",
            &format!(
                "#!/bin/sh\ncase \" $* \" in *\" fetch \"*) printf '%s\\n' \"$GH_TOKEN\" >> \"{}\"; exit 0;; esac\nexec /usr/bin/git \"$@\"\n",
                log.display()
            ),
        )?;
        let (runner, clock) = runner_holding(dir.path(), &git).await?;
        let job = job();
        let workspace = runner.workspace_for(&job);
        workspace.fetch_mirror(&job.repo).await?;
        clock.0.store(EXPIRES_MS - 5 * MINUTE_MS, Ordering::SeqCst);
        workspace.fetch_mirror(&job.repo).await?;
        let tokens = std::fs::read_to_string(&log)?;
        assert_eq!(tokens.lines().collect::<Vec<_>>(), [OLD, NEW]);
        Ok(())
    }

    #[tokio::test]
    async fn the_broker_gh_executor_resolves_the_token_again_after_a_refresh() -> TestResult {
        let dir = tempfile::TempDir::new()?;
        let (runner, clock) = runner_holding(dir.path(), Path::new("/usr/bin/git")).await?;
        let job = Job {
            base_ref: "main".into(),
            ..job()
        };
        let registry = PerJob::new();
        let wiring = BrokerWiring::new(
            registry,
            AgentLauncher::Direct,
            "github.com".to_owned(),
            "box-token".to_owned(),
            Redactor::default(),
        );
        let forge = crate::forge::testing::StubForge::new(Ok(Vec::new()));
        let repo = repo_ref(&job.repo).ok_or("repo")?;
        let gh = runner.checks_over(forge.clone(), repo, &wiring, &job);
        let target = PushTarget::Own("job1".to_owned());
        let url = "https://github.com/o/r/pull/1";
        gh.pr_checks(&target, url).await?;
        clock.0.store(EXPIRES_MS - 5 * MINUTE_MS, Ordering::SeqCst);
        gh.pr_checks(&target, url).await?;
        let tokens: Vec<String> = forge.calls().into_iter().map(|c| c.token).collect();
        assert_eq!(tokens, [OLD, NEW]);
        Ok(())
    }

    mod setup_wiring_tests {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Mutex;

        use tempfile::TempDir;

        use fleet_proto::v1::{EnvironmentOnFail, EnvironmentScriptSpec, GetJobEnvironmentReply};

        use super::*;
        use crate::envd::{MountCheck, Owner, ReleasedEnvironment};

        const JOB: &str = "job1";

        #[derive(Debug)]
        struct Tmpfs;

        impl MountCheck for Tmpfs {
            fn is_tmpfs(&self, _: std::os::fd::BorrowedFd<'_>) -> std::io::Result<bool> {
                Ok(true)
            }
        }

        type Seen = Arc<Mutex<Vec<(String, Vec<String>)>>>;

        struct Rig {
            dir: TempDir,
            seen: Seen,
            delivery: Arc<EnvDelivery>,
        }

        impl Rig {
            fn new() -> Self {
                let dir = TempDir::new().unwrap();
                let ctl = dir.path().join("systemctl");
                std::fs::write(
                    &ctl,
                    "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/log\"\nexit 1\n",
                )
                .unwrap();
                std::fs::set_permissions(&ctl, std::fs::Permissions::from_mode(0o755)).unwrap();
                let root = dir.path().join("run");
                std::fs::create_dir_all(&root).unwrap();
                let delivery = Arc::new(
                    EnvDelivery::new(
                        &root,
                        Owner {
                            uid: None,
                            gid: None,
                        },
                        Arc::new(Tmpfs),
                    )
                    .unwrap(),
                );
                delivery.hold(
                    JOB,
                    ReleasedEnvironment::from_reply(GetJobEnvironmentReply {
                        scripts: vec![EnvironmentScriptSpec {
                            name: "one".to_owned(),
                            body: "#!/bin/sh\ntrue\n".to_owned(),
                            on_fail: EnvironmentOnFail::Abort.into(),
                            timeout_s: Some(5),
                        }],
                        egress_hosts: vec!["example.test".to_owned()],
                        ..GetJobEnvironmentReply::default()
                    }),
                );
                Self {
                    dir,
                    seen: Arc::default(),
                    delivery,
                }
            }

            fn wire(&self, launcher: AgentLauncher) -> Arc<EnvSetup> {
                let seen = Arc::clone(&self.seen);
                let hosts: HostsHook = Arc::new(move |job, declared| {
                    seen.lock().unwrap().push((
                        job.to_owned(),
                        declared.iter().map(|host| (*host).to_owned()).collect(),
                    ));
                });
                let ctl = self.dir.path().join("systemctl");
                let run_root = self.dir.path().join("env");
                std::fs::create_dir_all(&run_root).unwrap();
                let services = Services::new();
                let seams = SetupSeams {
                    launcher,
                    systemctl: &ctl,
                    run_root: &run_root,
                    services: &services,
                    hosts,
                };
                let (_, setup) =
                    setup_wiring(JobEnd::default(), Some(&self.delivery), None, &seams);
                setup.unwrap()
            }

            fn log(&self) -> String {
                std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
            }
        }

        #[tokio::test]
        async fn systemd_wires_the_real_launcher_and_a_unit_that_cannot_start_fails_the_job() {
            let rig = Rig::new();
            let setup = rig.wire(AgentLauncher::Systemd);
            let report = setup.run(JOB, &Redactor::default()).await;
            assert_eq!(report.failed.as_deref(), Some("one"), "{:?}", report.notes);
            assert!(
                rig.log()
                    .contains("start --no-block fleet-env@job1.service"),
                "{}",
                rig.log()
            );
        }

        #[tokio::test]
        async fn direct_keeps_the_unavailable_launcher() {
            let rig = Rig::new();
            let setup = rig.wire(AgentLauncher::Direct);
            let report = setup.run(JOB, &Redactor::default()).await;
            assert_eq!(report.failed.as_deref(), Some("one"), "{:?}", report.notes);
            assert_eq!(rig.log(), "");
        }

        #[tokio::test]
        async fn the_declared_egress_hosts_reach_the_hosts_hook_before_the_first_step() {
            let rig = Rig::new();
            let setup = rig.wire(AgentLauncher::Systemd);
            let _ = setup.run(JOB, &Redactor::default()).await;
            let seen = rig.seen.lock().unwrap().clone();
            assert_eq!(
                seen,
                vec![(JOB.to_owned(), vec!["example.test".to_owned()])]
            );
        }

        #[tokio::test]
        async fn the_whole_run_budget_is_the_adr_total() {
            let rig = Rig::new();
            let setup = rig.wire(AgentLauncher::Systemd);
            assert_eq!(setup.budget(), Some(Duration::from_mins(20)));
        }
    }
}
