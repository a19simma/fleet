//! Runs `claude -p` for a claimed job and streams its output through `ReportJob`.
//!
//! The agent runs as a child in its own process group with a scrubbed environment. Every
//! stdout line is redacted, then sent as a transcript chunk. A report goes out when 64 KiB
//! of chunks are pending, every flush interval while chunks wait, and at least every
//! report interval even when the agent is silent, so the server lease cannot lapse on a
//! quiet agent. A reply with `cancel_requested` sends `SIGTERM` to the group, and after the
//! cancel grace `SIGKILL`, then reports `CANCELLED`. A `FAILED_PRECONDITION` reply means the
//! lease is gone: the group is killed, pending chunks are dropped and nothing more is sent.
//!
//! A report runs as an in-flight future inside the read loop, so a slow or hung server never
//! stops stdout reads, cancel or the child's exit from being seen. At most one report is in
//! flight. After a failure only the flush tick retries, so a dead server costs one timeout
//! per tick, not one per line. Chunks that no report delivered stay queued and travel with
//! the carry into [`AgentRunner::finish`], and the terminal report retries until they are
//! delivered or [`RunConfig::terminal_report_timeout`] passes. After the agent exits,
//! stdout is drained for at most [`STDOUT_DRAIN`], so a descendant that left the process
//! group cannot hold the run open. A chunk cut to [`MAX_CHUNK_BYTES`] has `truncated` set.
//!
//! Each redacted line also feeds a per-job parser ([`crate::telemetry`], wrapped in a private
//! `feed` module). Its events ride the same reports in batches of at most 256, keep their
//! `seq`, and stay queued until a report succeeds, so a retry resends the same events. At
//! most 4096 events wait: the oldest drop first and are counted. A parser fault only bumps a
//! counter and never touches the transcript. The terminal report carries the summary. A lost
//! lease sends no terminal report, so it sends no summary.
//! Chunk numbers and progress carry from [`AgentRunner::run`] into [`AgentRunner::finish`]
//! and [`AgentRunner::fail_job`] for the same job, so the server keeps their chunks.
//! [`AgentRunner::keep_alive`] and `finish` renew the lease while git steps run, and stop the
//! work when a renewal shows the lease gone or the job cancelled.
//!
//! After a successful run, [`AgentRunner::finish`] fetches `swarm/<job_id>` from the worktree
//! into a throwaway bare repo, counts the commits, pushes the branch and opens the pull
//! request with `gh` from that repo, then sends the terminal report. Every helper runs in
//! its own process group with an allowlisted environment and a scratch `HOME` and config
//! dirs, so no agent-writable config is read. The push carries only `GIT_ASKPASS`, which
//! names the fleetd binary, the `FLEETD_ASKPASS` marker that makes it answer as the helper,
//! `FLEETD_ASKPASS_HOST` and the `GH_TOKEN` the helper prints, and `gh` only its own token.
//! Push is limited to `https` remotes on the [`RepoPolicy`] hosts.
//!
//! The agent runs with `HOME` and `CLAUDE_CONFIG_DIR` in a per-job directory
//! ([`crate::agent_config`]) and an allowlisted environment, never the operator's home. Before
//! the fetch, [`AgentRunner::finish`] commits whatever the agent left uncommitted in the
//! worktree, unless the staged diff holds a value the redactor knows.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use fleet_core::{LoginName, Redactor};
use fleet_proto::limit::{ErrorClass, wire_error_class};
use fleet_proto::v1 as pb;
use fleet_proto::v1::{
    AckCheckpointReply, AckCheckpointRequest, GetJobLayersReply, GetJobLayersRequest,
    GetJobTranscriptReply, GetJobTranscriptRequest, GetProfileBlobReply, GetProfileBlobRequest,
    Job, JobCi, JobKind, JobState, JobVerdict, ReportJobReply, ReportJobRequest, TranscriptChunk,
};
use fleet_proto::{
    MAX_CHUNKS_PER_REPORT, MAX_MODEL_BYTES, MAX_TRANSCRIPT_BYTES, MAX_VERDICT_REASON_BYTES,
    MAX_VERDICT_SCORE, is_plain_text,
};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, Sleep};
use tonic::{Code, Status};

use crate::agent_config::{Bundle, JUDGE_PROTOCOL, JobDir, protocol_for};
use crate::ask::{
    ASK_PROTOCOL, AskGate, AskGates, MCP_ALLOWED_TOOLS, init_reports_failure, mcp_config,
};
use crate::askpass;
use crate::auth_signal::{
    AuthWatch, Capped, ERR_LOGIN_EXPIRED, ERR_NO_SESSION, ERR_REFRESH_LIMIT,
    ERR_REFRESH_UNAVAILABLE, ERR_TOKEN_EXPIRED, LoginRefresh, MAX_LOGIN_REFRESHES, Refresh,
    is_token_login, resume_spec,
};
use crate::cred::{CredentialBook, JobCredentials};
use crate::env_setup::{ERR_SETUP, EnvSetup, PHASE_SETUP};
use crate::feed::Feed;
use crate::fetch_service::FeedBook;
use crate::floor::{BoxCeilings, PERMISSION_MODE};
use crate::group::GroupGuard;
use crate::jobsock::{PerJob, ServiceName};
use crate::layers::{self, Instructions, LayerRefusal};
use crate::limit::LimitSink;
use crate::now_ms;
use crate::phase::{Clock, Phases, SystemClock, elapsed_ms};
use crate::poller::{RunError, Shutdown};
use crate::proc::{CAPTURE_BYTES, CaptureError, Captured, Keep, capture, capture_keeping};
use crate::profile_apply::{self, Applied, LoadError};
use crate::publish::{GH_CONFIG_DIR, HOME_DIR, JobPublish, Published};
use crate::telemetry::Terminal as Ending;
use crate::toolhook::HookHub;
use fleet_core::catalog::RunnerKind;
use fleet_core::host::HostKind;
use fleet_core::model_allowlist::ModelAllowlist;
use fleet_core::profile::pull::{Fetched, ProfileSource, SnapshotPolicy, SourceError, pull};
#[cfg(test)]
mod auth_refresh_tests;
mod ci;
#[cfg(test)]
mod claude_limit_tests;
mod preflight;
pub mod timing;
mod token;
pub(crate) use token::is_legacy_github_host;

pub use preflight::{
    InstallFuture, PreflightError, TOOL_PREFLIGHT_FAILED, ToolInstaller, ToolPreflight,
};
pub use timing::{
    BgFactory, BgRun, Capture, Collector, Gathered, Note, PueueBg, ReporterSink, TimingSink,
    TimingWiring, observed_id,
};

use crate::workspace::{RepoPolicy, validate_job_id};

/// Variables that never reach the agent's environment block, however it is configured.
///
/// The agent environment is an allowlist, so this list is the test oracle and the check for
/// `agent_env_passthrough`. It limits the block only. An agent under fleetd's uid can still
/// read the fleetd environment through `/proc` (ADR-0024 Known limit); with the job uid
/// split in place that read fails. The push child gets `GH_TOKEN`, `GIT_ASKPASS`,
/// `FLEETD_ASKPASS` and `FLEETD_ASKPASS_HOST` from the runner, never from the base env.
pub const STRIPPED_ENV: [&str; 11] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_PAT",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SSH_AUTH_SOCK",
    "FLEET_TOKEN",
    "FLEET_CLIENT_TOKEN",
    "FLEETD_ASKPASS",
    "FLEETD_ASKPASS_HOST",
];

/// Names the agent environment keeps from [`RunConfig::base_env`].
///
/// `CLAUDE_CODE_OAUTH_TOKEN` is on the list, so every run that starts from a base env holding
/// it passes it on, whatever the run kind.
const AGENT_ENV: [&str; 13] = [
    "PATH",
    "LANG",
    "TERM",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "NODE_USE_ENV_PROXY",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
    "DISABLE_TELEMETRY",
];
const AGENT_ENV_PREFIX: &str = "LC_";

/// The hosts cargo reaches in a Job whose Profile carries the `rust` tool.
const RUST_AGENT_HOSTS: &[&str] = &["crates.io", "index.crates.io", "static.crates.io"];
pub(crate) const DENIED_TOOLS: [&str; 6] = [
    "Bash(git push *)",
    "Bash(gh *)",
    "Edit",
    "Write",
    "NotebookEdit",
    "MultiEdit",
];

const CLEAN_ENV: [&str; 1] = ["PATH"];
const PUSH_ENV: [&str; 2] = ["PATH", "GH_TOKEN"];
const GH_ENV: [&str; 3] = ["PATH", "GH_TOKEN", "GH_ENTERPRISE_TOKEN"];

/// Default longest time for the whole finish step, and for each helper in it.
pub const DEFAULT_FINISH_TIMEOUT: Duration = Duration::from_secs(300);

/// Default longest time for preparing the workspace.
pub const DEFAULT_PREPARE_TIMEOUT: Duration = Duration::from_secs(300);

/// Default longest time to wait for the checks of the pull request, counted from the start of
/// the check watch, which begins once the pull request url is known.
pub const DEFAULT_CI_DEADLINE: Duration = Duration::from_mins(15);

/// Default wait before the second check poll. The wait doubles up to
/// [`DEFAULT_CI_POLL_CAP`].
pub const DEFAULT_CI_POLL_INITIAL: Duration = Duration::from_secs(5);

/// Default longest wait between check polls.
pub const DEFAULT_CI_POLL_CAP: Duration = Duration::from_secs(30);

/// Default longest time to fetch the log of a failed check.
pub const DEFAULT_CI_LOG_BUDGET: Duration = Duration::from_secs(30);

const TAIL_BYTES: usize = 2048;

/// Default for `max_turns`, passed to every job as `--max-turns`.
///
/// Read from `claude --help` and the option table of the installed binary, Claude Code
/// 2.1.289: `--max-turns <turns>` is "Maximum number of agentic turns in non-interactive mode.
/// This will early exit the conversation after the specified number of turns. (only works with
/// --print)". At that version `claude --help` does not list it, but the binary registers it.
/// `--max-budget-usd <amount>` is "Maximum dollar amount to spend on API calls (only works
/// with --print)". When a limit hits, the binary ends the run with a stream-json `result` line
/// whose `subtype` is `error_max_turns` or `error_max_budget_usd` (both strings are in the
/// binary and its text-mode handler prints "Reached max turns" and "Exceeded USD budget").
/// Not observed, so unverified: the process exit code on a cap hit and the `is_error` value
/// of those lines, and whether the budget is checked before or after the call that crosses it.
pub const DEFAULT_MAX_TURNS: u32 = 100;
/// Default for `max_budget_usd`, passed to every job as `--max-budget-usd`. See
/// [`DEFAULT_MAX_TURNS`] for what the flag does.
pub const DEFAULT_MAX_BUDGET_USD: f64 = 5.0;

/// Default hard limit on one agent run.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(30);

/// Default time between report attempts while chunks are pending.
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(2);

/// Default longest gap between reports, silent agent or not.
pub const DEFAULT_REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// Default longest wait for the terminal report after a run ends.
pub const DEFAULT_TERMINAL_REPORT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default time a cancelled agent gets after `SIGTERM` before `SIGKILL`.
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(10);

/// Longest wait for stdout to close after the agent exits. A descendant that escaped the
/// process group and holds the pipe cannot stretch the run past it.
pub const STDOUT_DRAIN: Duration = Duration::from_secs(1);

/// Pending chunk bytes that trigger an immediate report.
pub const FLUSH_BYTES: usize = 64 * 1024;

/// Most chunk bytes held while the server is unreachable. The oldest chunks go first and keep
/// their `seq`, so the numbers the server receives have a gap where they were dropped.
pub const MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Most chunk bytes in one report, kept under the 1 MiB server decode limit.
pub const MAX_REQUEST_BYTES: usize = 512 * 1024;

/// Longest chunk text. A longer stdout line is cut at a character boundary.
pub const MAX_CHUNK_BYTES: usize = 256 * 1024;

/// Longest progress text, in characters.
pub const MAX_PROGRESS_CHARS: usize = 200;

const RETRY_PAUSE: Duration = Duration::from_millis(200);

const PHASE: &str = "agent";

/// The phase a job reports while an Ask is open.
pub const PHASE_AWAITING_INPUT: &str = "AWAITING_INPUT";

/// The phase a job reports while its login is refreshed after a 401 (ADR-0123).
pub const PHASE_AWAITING_REFRESH: &str = "AWAITING_REFRESH";

const MCP_IDLE_ENV: &str = "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT";
const ERR_START: &str = "agent could not start";
pub(crate) const ERR_LOGIN: &str = "login directory is not available";
const ANTHROPIC_AUTH_TOKEN_ENV: &str = "ANTHROPIC_AUTH_TOKEN";
const ERR_EXIT: &str = "agent exited with a failure status";
const ERR_SIGNAL: &str = "agent was killed by a signal";
const ERR_TIMEOUT: &str = "agent timed out";
const ERR_SHUTDOWN: &str = "agent stopped by daemon shutdown";
const ERR_WAIT: &str = "agent could not be awaited";
const ERR_MAX_TURNS: &str = "max turns reached";
const ERR_BUDGET: &str = "budget exceeded";
const ERR_CREDENTIAL_LIMIT: &str = "agent stopped on a credential limit";
const SUBTYPE_MAX_TURNS: &str = "error_max_turns";
const SUBTYPE_BUDGET: &str = "error_max_budget_usd";
const ERR_JUDGE_FETCH: &str = "judge transcript could not be fetched";
const ERR_JUDGE_EMPTY: &str = "judge target has no transcript";
const ERR_JUDGE_LIMIT: &str = "judge transcript passes the size limit";
const ERR_JUDGE_DIR: &str = "judge workspace could not be prepared";
const ERR_JUDGE_VERDICT: &str = "judge ended without a verdict";
const JUDGE_TRANSCRIPT_FILE: &str = "transcript.jsonl";
const VERDICT_PREFIX: &str = "VERDICT:";
const JUDGE_CUT_NOTICE: &str =
    "{\"type\":\"fleet_notice\",\"notice\":\"a transcript line was cut at the line size limit\"}\n";
const JUDGE_TRUNCATED_NOTICE: &str = "{\"type\":\"fleet_notice\",\"notice\":\"transcript truncated at the server size limit, later output is missing\"}\n";
const JUDGE_ALLOWED_TOOLS: [&str; 3] = ["Read(./transcript.jsonl)", "Grep(./**)", "Glob(./**)"];
const JUDGE_DENIED_PATHS: [&str; 4] = ["../**", "~/**", "//proc/**", "//etc/**"];
const JUDGE_PATH_TOOLS: [&str; 3] = ["Read", "Grep", "Glob"];
const JUDGE_DENIED_TOOLS: [&str; 8] = [
    "Bash",
    "Edit",
    "Write",
    "NotebookEdit",
    "MultiEdit",
    "WebFetch",
    "WebSearch",
    "Task",
];
const ERR_FINISH_TIMEOUT: &str = "finish step timed out";
const LOG_TAIL_BYTES: usize = 512;
const NO_CHANGES_NOTE: &str = "fleet: no_changes";

/// True when `name` may not reach the agent from the base env or passthrough list.
///
/// That is a [`STRIPPED_ENV`] name, a `FLEETD_` one, or a reserved telemetry name
/// ([`crate::jobenv::reserved_telemetry_name`]). fleetd sets its own telemetry values after
/// this filter.
#[must_use]
pub fn env_forbidden(name: &str) -> bool {
    STRIPPED_ENV.contains(&name)
        || name.starts_with("FLEETD_")
        || crate::jobenv::reserved_telemetry_name(name)
}

/// A [`ProfileSource`] over one `GetProfileBlob` call of a [`Reporter`].
///
/// It keeps the blob it read, so a refusal can tell a bad `tools` entry from other malformed
/// bytes.
struct BlobSource<'a, R> {
    reporter: &'a R,
    request: GetProfileBlobRequest,
    content: OnceLock<Vec<u8>>,
}

impl<R: Reporter> ProfileSource for BlobSource<'_, R> {
    type Body = io::Cursor<Vec<u8>>;

    async fn fetch(&self) -> Result<Fetched<Self::Body>, SourceError> {
        let reply = self
            .reporter
            .profile_blob(self.request.clone())
            .await
            .map_err(|status| {
                tracing::warn!(code = ?status.code(), "profile blob fetch failed");
                profile_apply::source_error(&status)
            })?;
        self.content.get_or_init(|| reply.content.clone());
        profile_apply::fetched(reply)
    }
}

/// Sends one `ReportJob` call. The seam lets tests run without a server.
pub trait Reporter: Send + Sync {
    /// Delivers `request`.
    ///
    /// # Errors
    ///
    /// Returns the gRPC status when the call fails.
    fn report(
        &self,
        request: ReportJobRequest,
    ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send;

    /// Fetches the Profile blob of the job in `request` over `GetProfileBlob`.
    ///
    /// The default refuses, so a reporter that cannot reach the server never yields a blob and
    /// a Job that names a Profile fails closed.
    ///
    /// # Errors
    ///
    /// Returns the gRPC status when the call fails.
    fn profile_blob(
        &self,
        _request: GetProfileBlobRequest,
    ) -> impl Future<Output = Result<GetProfileBlobReply, Status>> + Send {
        std::future::ready(Err(Status::unimplemented("profile blobs are not served")))
    }

    /// Fetches the instruction layers the job in `request` pins over `GetJobLayers`.
    ///
    /// The default refuses, so a reporter that cannot reach the server never yields layers and
    /// every Job fails closed.
    ///
    /// # Errors
    ///
    /// Returns the gRPC status when the call fails.
    fn job_layers(
        &self,
        _request: GetJobLayersRequest,
    ) -> impl Future<Output = Result<GetJobLayersReply, Status>> + Send {
        std::future::ready(Err(Status::unimplemented("job layers are not served")))
    }

    /// Fetches the stored transcript a judge job grades over `GetJobTranscript`.
    ///
    /// The default refuses, so a judge job fails closed on a reporter that cannot reach the
    /// server.
    ///
    /// # Errors
    ///
    /// Returns the gRPC status when the call fails.
    fn job_transcript(
        &self,
        _request: GetJobTranscriptRequest,
    ) -> impl Future<Output = Result<GetJobTranscriptReply, Status>> + Send {
        std::future::ready(Err(Status::unimplemented("transcripts are not served")))
    }

    /// Acks the pushed checkpoint of the job in `request` over `FleetBoxLifecycle.AckCheckpoint`.
    ///
    /// The default refuses, so a reporter that cannot reach the server never acks.
    ///
    /// # Errors
    ///
    /// Returns the gRPC status when the call fails.
    fn ack_checkpoint(
        &self,
        _request: AckCheckpointRequest,
    ) -> impl Future<Output = Result<AckCheckpointReply, Status>> + Send {
        std::future::ready(Err(Status::unimplemented("checkpoints are not acked")))
    }
}

/// How the agent is started and paced.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RunConfig {
    /// Agent binary, `claude` by default.
    pub claude_bin: PathBuf,
    /// GitHub CLI binary that opens the pull request, `gh` by default.
    pub gh_bin: PathBuf,
    /// The fleetd executable the push runs as `<path> askpass`, the current executable by
    /// default.
    pub askpass_bin: PathBuf,
    /// Repos a job may push to. The push runs with only these hosts, and the askpass helper
    /// answers only for the token host.
    pub repo_policy: RepoPolicy,
    /// Git binary used to fetch, count, log and push commits, `git` by default.
    pub git_bin: PathBuf,
    /// Longest time for the finish step and for each helper command in it.
    pub finish_timeout: Duration,
    /// Longest time to wait for the pull request checks to settle. Lease renewals continue
    /// through [`RunConfig::report_interval`] the whole wait, so this may exceed the lease.
    pub ci_deadline: Duration,
    /// Longest time to fetch the log of a failed check once the failure is seen, counted from
    /// the failure and apart from [`RunConfig::ci_deadline`].
    pub ci_log_budget: Duration,
    /// Wait before the second check poll, doubled after each poll.
    pub ci_poll_initial: Duration,
    /// Longest wait between check polls.
    pub ci_poll_cap: Duration,
    /// True when the box is disposable. Only then a Job without a Profile runs with permission
    /// checks off.
    pub disposable: bool,
    /// Hard limit on the run. The process group is killed when it passes.
    pub timeout: Duration,
    /// Agentic turns one job may take, always passed as `--max-turns`.
    pub max_turns: u32,
    /// Dollars one job may spend, always passed as `--max-budget-usd`.
    pub max_budget_usd: f64,
    /// Time between report attempts while chunks wait.
    pub flush_interval: Duration,
    /// Longest gap between reports.
    pub report_interval: Duration,
    /// Time between `SIGTERM` and `SIGKILL` when the server asks to cancel.
    pub cancel_grace: Duration,
    /// Longest time for preparing the workspace, lease renewals included.
    pub prepare_timeout: Duration,
    /// Longest wait for the terminal report. Past it the report is dropped, so a hung
    /// server cannot hold the runner after the process group is dead. The server then gets no
    /// terminal report and shows the job `LOST`. The report is sent once, resent only without
    /// the CI status after an `InvalidArgument` reply; any other failed send is logged and the
    /// summary is lost.
    pub terminal_report_timeout: Duration,
    /// Environment the agent inherits from, filtered by the allowlist and
    /// [`RunConfig::env_passthrough`].
    pub base_env: Vec<(OsString, OsString)>,
    /// Extra names the agent inherits from [`RunConfig::base_env`]. A [`STRIPPED_ENV`] or
    /// `FLEETD_` name is ignored here.
    pub env_passthrough: Vec<String>,
    /// Files for the per-job `home/.claude`, the embedded bundle by default.
    pub bundle: Bundle,
    /// Directory that holds `.agent/<job id>`, the parent of the worktree when absent.
    pub jobs_dir: Option<PathBuf>,
    /// The toolchain directory baked into the box image, set when it exists. A job with no
    /// tools then gets the Rust environment of [`crate::tools::rust_env`] (ADR-0124).
    pub baked_rust: Option<PathBuf>,
    /// Group that owns the per-job agent directory, group-writable. Unset keeps the 0700 modes.
    pub job_gid: Option<u32>,
    /// Models a profile may name, from the box config. `None` trusts the server. A profile whose
    /// model is outside the list ends the job before anything spawns.
    pub model_allowlist: Option<ModelAllowlist>,
    /// Absolute root of the Claude logins, `FLEETD_LOGINS_DIR`. A Job that names a login runs with
    /// `CLAUDE_CONFIG_DIR` set to `<root>/<name>`. Unset, or not absolute, refuses every Login Job.
    pub logins_dir: Option<PathBuf>,
    /// Owner and group a login directory must carry, from `login_user` and `login_group`. Unset
    /// refuses every Login Job.
    pub login_access: Option<crate::login::LoginAccess>,
    /// The logins Jobs run on now, shared with the login reporter so it checks idle logins only.
    pub busy_logins: crate::login::BusyLogins,
    /// The box lifecycle (ADR-0111), `None` while it is off: no checkpoint on an open Ask and no
    /// resume of a Job that carries [`fleet_proto::v1::ResumeInfo`].
    pub lifecycle: Option<Lifecycle>,
}

/// What a box needs to take part in the lifecycle of ADR-0111.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lifecycle {
    /// The box name the checkpoint ack carries.
    pub box_name: String,
    /// Whether a resumed Job may run `claude --resume`. Off, every resume starts a fresh agent
    /// with the continue prompt.
    pub resume_session: bool,
    /// The bound and the retries of the checkpoint push and ack.
    pub checkpoint: crate::checkpoint::Policy,
}

impl RunConfig {
    /// A config for `claude_bin` that inherits the current process environment.
    pub fn new(claude_bin: impl Into<PathBuf>, disposable: bool) -> Self {
        Self {
            claude_bin: claude_bin.into(),
            gh_bin: PathBuf::from("gh"),
            git_bin: PathBuf::from("git"),
            askpass_bin: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fleetd")),
            repo_policy: RepoPolicy::default(),
            finish_timeout: DEFAULT_FINISH_TIMEOUT,
            prepare_timeout: DEFAULT_PREPARE_TIMEOUT,
            ci_deadline: DEFAULT_CI_DEADLINE,
            ci_poll_initial: DEFAULT_CI_POLL_INITIAL,
            ci_poll_cap: DEFAULT_CI_POLL_CAP,
            ci_log_budget: DEFAULT_CI_LOG_BUDGET,
            disposable,
            timeout: DEFAULT_TIMEOUT,
            max_turns: DEFAULT_MAX_TURNS,
            max_budget_usd: DEFAULT_MAX_BUDGET_USD,
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            report_interval: DEFAULT_REPORT_INTERVAL,
            cancel_grace: DEFAULT_CANCEL_GRACE,
            terminal_report_timeout: DEFAULT_TERMINAL_REPORT_TIMEOUT,
            base_env: std::env::vars_os().collect(),
            env_passthrough: Vec::new(),
            bundle: Bundle::default(),
            jobs_dir: None,
            baked_rust: None,
            job_gid: None,
            model_allowlist: None,
            logins_dir: None,
            login_access: None,
            busy_logins: crate::login::BusyLogins::default(),
            lifecycle: None,
        }
    }
}

/// How an agent run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentOutcome {
    /// The agent exited with status 0. The caller then runs [`AgentRunner::finish`].
    Succeeded,
    /// The server asked to cancel. The group was terminated and a `CANCELLED` report attempted.
    Cancelled,
    /// The server rejected a report as stale, so the lease is gone. The group was killed and
    /// nothing more was sent.
    Lost,
    /// The run failed and a terminal `FAILED` report was attempted.
    Failed {
        /// The exit status, absent when the agent was killed or never started.
        exit_code: Option<i32>,
        /// A fixed description of the failure.
        error: &'static str,
    },
}

/// How the finish step ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FinishOutcome {
    /// A terminal `SUCCEEDED` report was attempted.
    Succeeded {
        /// The pushed branch, absent when the agent made no commits.
        branch: Option<String>,
        /// The pull request url, absent when there is no branch or the job opts out of a PR.
        pr_url: Option<String>,
    },
    /// The push or the pull request failed and a terminal `FAILED` report was attempted.
    Failed {
        /// A fixed description of the failure.
        error: &'static str,
    },
    /// A lease renewal showed the lease gone. The work was dropped and nothing more was sent.
    Lost,
    /// A lease renewal asked to cancel. The work was dropped and a `CANCELLED` report attempted.
    Cancelled,
}

/// Why guarded work stopped before it finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Interrupt {
    /// A renewal was rejected as stale, so the lease is gone.
    Lost,
    /// A renewal carried `cancel_requested`.
    Cancelled,
}

/// Awaits the exit of a spawned agent process.
///
/// Production uses the [`Child`] itself, whose impl delegates to [`Child::wait`]. Tests inject
/// a stand-in to force a wait error.
pub trait ChildWait: Send {
    /// Resolves with the exit status once the process has ended.
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send;
}

impl ChildWait for Child {
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send {
        Self::wait(self)
    }
}

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_BYTES: u64 = 1024;
const VERSION_CHARS: usize = fleet_proto::MAX_CLAUDE_VERSION_CHARS;

pub use fleet_proto::UNKNOWN_STAMP;

/// What produced a job: the config bundle, the `claude` build and the model.
///
/// A field that is not known holds [`UNKNOWN_STAMP`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionStamp {
    /// Hex SHA-256 of the agent config bundle, see [`Bundle::sha256`].
    pub bundle_sha: String,
    /// The `claude` version string.
    pub claude_version: String,
    /// The model name.
    pub model: String,
}

impl VersionStamp {
    /// This stamp with the model the agent reported, or [`UNKNOWN_STAMP`] when it reported none.
    #[must_use]
    pub fn with_model(mut self, model: Option<&str>) -> Self {
        if let Some(model) = model {
            model.clone_into(&mut self.model);
        }
        self
    }
}

impl Default for VersionStamp {
    fn default() -> Self {
        Self {
            bundle_sha: UNKNOWN_STAMP.to_owned(),
            claude_version: UNKNOWN_STAMP.to_owned(),
            model: UNKNOWN_STAMP.to_owned(),
        }
    }
}

/// Everything a launcher needs to start the agent: the command line, the full environment
/// block and the working directory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentSpec {
    /// The program followed by its arguments.
    pub argv: Vec<OsString>,
    /// The complete environment. Nothing else is inherited.
    pub env: BTreeMap<OsString, OsString>,
    /// The agent's working directory.
    pub cwd: PathBuf,
    /// The version stamp every job carries.
    pub stamp: VersionStamp,
    /// Whether a launcher with telemetry set up may start capture and add the exporter
    /// variables. True for a Claude job that is not a judge, false for every other agent.
    pub otel: bool,
}

/// A running agent process behind a [`Launcher`].
///
/// The runner awaits [`AgentProc::wait`] and sends [`AgentProc::terminate`] on a cancel and
/// [`AgentProc::kill`] to end the run. Both are synchronous so the read loop never awaits
/// them. Dropping the value must kill everything the agent started.
pub trait AgentProc: Send {
    /// Resolves with the exit status once the process has ended.
    fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>>;

    /// Asks the agent and its descendants to stop, as `SIGTERM` to the process group does.
    fn terminate(&mut self);

    /// Ends the agent and its descendants at once. Safe to call more than once.
    fn kill(&mut self);

    /// Whether the process ended by a signal after the run deadline the launcher was given.
    /// A launcher whose sandbox enforces its own timeout reports it here; the default is no.
    fn timed_out(&self) -> bool {
        false
    }

    /// Fires the cancel signal of the services behind the job socket, so each stops
    /// mid-request. The runner calls it before it ends a run early for any reason: a cancel,
    /// a lost lease, shutdown, the run deadline or a failed wait on the child. A launcher with no job socket keeps the default, which does nothing.
    fn cancel_services(&self) {}
}

/// A started agent: its stdout and the handle that ends it.
pub struct Launched {
    /// The agent's stdout, read line by line.
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    /// The process handle.
    pub proc: Box<dyn AgentProc>,
    /// The telemetry capture of this launch, when the launcher set one up.
    pub telemetry: Option<TelemetryCapture>,
}

/// What a launcher hands over for the agent's OTLP export.
///
/// The receiver itself lives as long as the process handle. `token` is a secret: it goes to
/// the agent's exporter header and nowhere else, and `Debug` hides it.
pub struct TelemetryCapture {
    /// The port the agent posts to, inside the unit's network namespace.
    pub port: NonZeroU16,
    /// The bearer token the receiver requires.
    pub token: String,
    /// The bodies the receiver accepted.
    pub bodies: tokio::sync::mpsc::Receiver<Vec<u8>>,
}

impl std::fmt::Debug for TelemetryCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryCapture")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// Starts the agent for [`AgentRunner`]. The seam lets a different sandbox replace the
/// direct spawn.
///
/// [`DirectLauncher`] puts the agent in its own process group, so a signal reaches every
/// descendant. Another launcher must give `terminate` and `kill` the same reach, for example
/// the whole cgroup of a unit.
pub trait Launcher: Send + Sync + std::fmt::Debug {
    /// Starts the agent described by `spec`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when the agent cannot be started.
    fn launch(&self, spec: AgentSpec) -> io::Result<Launched>;

    /// The services the agent can reach through the job socket of a launch, empty when the
    /// launcher makes no socket. The system prompt names them (see [`protocol_for`]).
    fn job_services(&self) -> Vec<ServiceName> {
        Vec::new()
    }
}

/// Spawns the agent as a child in its own process group, killed with the group on drop.
#[derive(Debug, Clone, Copy, Default)]
pub struct DirectLauncher;

impl Launcher for DirectLauncher {
    fn launch(&self, spec: AgentSpec) -> io::Result<Launched> {
        spawn_direct(&spec, |child| child)
    }
}

struct Grouped<W> {
    inner: W,
    guard: GroupGuard,
}

impl<W: ChildWait> AgentProc for Grouped<W> {
    fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
        Box::pin(self.inner.wait())
    }

    fn terminate(&mut self) {
        self.guard.terminate();
    }

    fn kill(&mut self) {
        self.guard.kill();
    }
}

fn spawn_direct<W: ChildWait + 'static>(
    spec: &AgentSpec,
    wrap: impl FnOnce(Child) -> W,
) -> io::Result<Launched> {
    let (program, args) = spec
        .argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty agent argv"))?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let guard = GroupGuard::new(child.id());
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("agent stdout missing"))?;
    Ok(Launched {
        stdout: Box::new(stdout),
        proc: Box::new(Grouped {
            inner: wrap(child),
            guard,
        }),
        telemetry: None,
    })
}

/// The hooks that clear per-job service state when a job ends.
///
/// Every hook takes the job id and must be idempotent: the runner fires them once per job end
/// path, and a job that passes two paths (a panic after a cancel report) fires them twice. A
/// hook for an id that never started does nothing. A hook that panics does not stop the hooks
/// after it. Clones share the hooks.
#[derive(Clone, Default)]
pub struct JobEnd {
    hooks: Vec<EndHook>,
    host_hooks: Vec<HostsHook>,
}

type EndHook = Arc<dyn Fn(&str) + Send + Sync>;

type HostsHook = Arc<dyn Fn(&str, &[&str]) + Send + Sync>;

impl std::fmt::Debug for JobEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobEnd")
            .field("hooks", &self.hooks.len())
            .field("host_hooks", &self.host_hooks.len())
            .finish()
    }
}

impl JobEnd {
    /// No hooks.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a hook that runs with the job id when the job ends.
    #[must_use]
    pub fn on_end(mut self, hook: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.hooks.push(Arc::new(hook));
        self
    }

    /// Adds a hook that receives the job id and the model hosts of its runner just before the
    /// agent starts. The hook must replace what an earlier call for the same id set. The
    /// matching [`JobEnd::on_end`] hook clears it.
    #[must_use]
    pub fn on_hosts(mut self, hook: impl Fn(&str, &[&str]) + Send + Sync + 'static) -> Self {
        self.host_hooks.push(Arc::new(hook));
        self
    }

    /// Adds a hook that unregisters the job id from `registry`, the registry of
    /// [`PerJob`] services the runner registers a broker in. Unregistering an id that is not
    /// there does nothing.
    #[must_use]
    pub fn unregistering<S: Send + Sync + 'static>(self, registry: PerJob<S>) -> Self {
        self.on_end(move |job_id| {
            registry.unregister(job_id);
        })
    }

    /// Runs every [`JobEnd::on_hosts`] hook for `job_id`.
    pub fn set_hosts(&self, job_id: &str, hosts: &[&str]) {
        for hook in &self.host_hooks {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(job_id, hosts)));
        }
    }

    /// Runs every hook for `job_id`.
    pub fn fire(&self, job_id: &str) {
        for hook in &self.hooks {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(job_id)));
        }
    }
}

/// Runs [`AgentRunner::end_job`] when dropped, on return, on a panic unwind and when the
/// future that owns it is dropped.
#[must_use = "the job end hook runs when the guard drops"]
pub struct JobEndGuard<'a, R: Reporter> {
    runner: &'a AgentRunner<R>,
    job: &'a Job,
}

impl<R: Reporter> Drop for JobEndGuard<'_, R> {
    fn drop(&mut self) {
        self.runner.end_job(self.job);
    }
}

/// What [`AgentRunner::load_profile`] kept for one job: the [`Applied`] bundle and whether a
/// Profile produced it. A job without a Profile, and every judge job, keeps the box bundle laid
/// out by [`profile_apply::apply_layered`] under [`fleet_core::Profile::default`].
#[derive(Debug, Clone)]
struct Loaded {
    applied: Arc<Applied>,
    from_profile: bool,
}

/// Runs the agent for claimed jobs.
#[derive(Debug)]
pub struct AgentRunner<R> {
    pub(crate) config: RunConfig,
    launcher: Arc<dyn Launcher>,
    reporter: R,
    pub(crate) redactor: Redactor,
    pub(crate) credentials: Option<Arc<CredentialBook>>,
    pub(crate) job_redactors: Mutex<HashMap<String, Arc<Redactor>>>,
    carries: Mutex<HashMap<String, Carry>>,
    phases: Mutex<HashMap<String, Phases>>,
    profiles: Mutex<HashMap<String, Loaded>>,
    notes: Mutex<HashMap<String, Vec<pb::JobEvent>>>,
    tool_paths: Mutex<HashMap<String, String>>,
    tool_preflight: Option<ToolPreflight>,
    setup: Option<Arc<EnvSetup>>,
    pub(crate) clock: Arc<dyn Clock>,
    hub: Option<Arc<HookHub>>,
    feeds: Option<Arc<FeedBook>>,
    end: JobEnd,
    claude_version: Mutex<Option<String>>,
    timing: Option<TimingWiring>,
    gathered: Mutex<HashMap<String, Gathered>>,
    pub(crate) publishing: Mutex<HashMap<String, Arc<JobPublish>>>,
    asks: Option<AskGates>,
    refresher: Option<Arc<dyn LoginRefresh>>,
    failure_tail: Option<Arc<crate::box_log::BoxLogBuffer>>,
}

#[derive(Debug, Default)]
struct Carry {
    next_seq: u64,
    progress: String,
    pending: VecDeque<TranscriptChunk>,
    pending_bytes: usize,
    feed: Option<Arc<Mutex<Feed>>>,
    result_text: Option<String>,
    model: Option<String>,
    limits: Option<LimitSink>,
}

impl<R: Reporter> AgentRunner<R> {
    /// The git host `held` was issued for and the kind of its entry, the one host whose
    /// credential prompts get a token.
    ///
    /// A reply that names hosts carries exactly one, the Job repository host: a Forgejo host
    /// is the host itself, a `github.com` entry is the policy token host when it is that host.
    /// A reply that names none, or no held credential, takes the policy token host as a GitHub
    /// host. A file repository entry has no host and gets none.
    pub(crate) fn job_token_host<'a>(
        &'a self,
        held: Option<&'a JobCredentials>,
    ) -> Option<(&'a str, HostKind)> {
        let policy = self.config.repo_policy.token_host();
        let Some(held) = held.filter(|h| !h.hosts().is_empty()) else {
            return policy.map(|host| (host, HostKind::Github));
        };
        let entry = held.hosts().first()?;
        let name = entry.host()?;
        match entry.kind() {
            HostKind::Github => policy
                .filter(|host| host.eq_ignore_ascii_case(name))
                .map(|host| (host, HostKind::Github)),
            HostKind::Forgejo => Some((name, HostKind::Forgejo)),
        }
    }

    /// The Job repository host and the token `held` carries for it. A Forgejo token goes to a git
    /// child only, so a `gh` child gets none.
    pub(crate) fn job_token<'a>(
        &'a self,
        held: Option<&'a JobCredentials>,
        gh: bool,
    ) -> Option<(&'a str, Option<&'a str>)> {
        let (host, kind) = self.job_token_host(held)?;
        let token = match (kind, held) {
            (HostKind::Github, Some(held)) => held.github_str(),
            (HostKind::Forgejo, Some(held)) if !gh => held.token_str_for(host),
            _ => None,
        };
        Some((host, token))
    }

    pub(crate) const fn reporter(&self) -> &R {
        &self.reporter
    }

    /// A runner that reports through `reporter` and redacts with `redactor`.
    pub fn new(config: RunConfig, reporter: R, redactor: Redactor) -> Self {
        Self {
            config,
            launcher: Arc::new(DirectLauncher),
            reporter,
            redactor,
            credentials: None,
            job_redactors: Mutex::new(HashMap::new()),
            failure_tail: None,
            carries: Mutex::new(HashMap::new()),
            phases: Mutex::new(HashMap::new()),
            asks: None,
            profiles: Mutex::new(HashMap::new()),
            notes: Mutex::new(HashMap::new()),
            tool_paths: Mutex::new(HashMap::new()),
            tool_preflight: None,
            setup: None,
            clock: Arc::new(SystemClock::new()),
            hub: None,
            feeds: None,
            end: JobEnd::default(),
            claude_version: Mutex::new(None),
            timing: None,
            gathered: Mutex::new(HashMap::new()),
            publishing: Mutex::new(HashMap::new()),
            refresher: None,
        }
    }

    /// Refreshes the login of a job whose run ended on a 401 and relaunches the agent with
    /// `--resume` (ADR-0123). Without it a 401 ends the job as any other failed run.
    #[must_use]
    pub fn with_login_refresh_opt(mut self, refresher: Option<Arc<dyn LoginRefresh>>) -> Self {
        self.refresher = refresher;
        self
    }

    /// Attaches the last lines of the unit that ran a failed job, from `buffer`, to its terminal
    /// `FAILED` report. A job whose unit never started gets the daemon's own last lines.
    #[must_use]
    pub fn with_failure_tail(mut self, buffer: Option<Arc<crate::box_log::BoxLogBuffer>>) -> Self {
        self.failure_tail = buffer;
        self
    }

    fn failure_source(&self, job: &Job) -> Option<FailureSource> {
        let buffer = Arc::clone(self.failure_tail.as_ref()?);
        let own = self
            .job_redactors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&job.job_id)
            .cloned();
        let redactor = own.map_or_else(|| self.redactor.clone(), |own| self.redactor.merged(&own));
        Some(FailureSource { buffer, redactor })
    }

    /// Captures a timing breakdown of each job and reports it through `wiring` just before the
    /// terminal report of a job that ends `SUCCEEDED`. Without it no timing is captured.
    #[must_use]
    pub fn with_timing(mut self, wiring: TimingWiring) -> Self {
        self.timing = Some(wiring);
        self
    }

    /// Whether [`AgentRunner::with_timing`] was applied.
    #[must_use]
    pub const fn timing_enabled(&self) -> bool {
        self.timing.is_some()
    }

    /// Resolves the tools of each Profile through `preflight` before the agent starts. Without
    /// it a job whose Profile carries tools fails with [`TOOL_PREFLIGHT_FAILED`].
    #[must_use]
    pub fn with_tool_preflight(mut self, preflight: ToolPreflight) -> Self {
        self.tool_preflight = Some(preflight);
        self
    }

    /// Runs the Environment scripts of a job through `setup` after its workspace exists and
    /// before its agent starts. The time they take lands in Overhead, since the job clock starts
    /// before them and the agent window opens after.
    #[must_use]
    pub fn with_setup(self, setup: Arc<EnvSetup>) -> Self {
        self.with_setup_opt(Some(setup))
    }

    /// [`AgentRunner::with_setup`] where the runner may be absent.
    #[must_use]
    pub fn with_setup_opt(mut self, setup: Option<Arc<EnvSetup>>) -> Self {
        self.setup = setup;
        self
    }

    /// Whether [`AgentRunner::with_setup`] was applied.
    #[must_use]
    pub const fn has_setup(&self) -> bool {
        self.setup.is_some()
    }

    /// Starts agents through `launcher` instead of [`DirectLauncher`].
    #[must_use]
    pub fn with_launcher(mut self, launcher: Arc<dyn Launcher>) -> Self {
        self.launcher = launcher;
        self
    }

    /// Times the clone, push and pull request phases with `clock` instead of [`SystemClock`].
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Runs the workspace step `work` and keeps its duration for the job's summary as
    /// `clone_ms`. A `work` dropped before it completes records nothing.
    pub async fn timed_clone<T>(&self, job: &Job, work: impl Future<Output = T>) -> T {
        let start = self.clock.now();
        let out = work.await;
        let phases = Phases {
            checkout: Some(elapsed_ms(&*self.clock, start)),
            ..Phases::default()
        };
        self.phases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(Self::carry_key(job))
            .or_default()
            .merge(phases);
        out
    }

    fn ceilings(&self) -> BoxCeilings {
        let cents = (self.config.max_budget_usd * 100.0).round().clamp(0.0, 1e9);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0 to 1e9 and rounded, and NaN saturates to 0"
        )]
        let cents = cents as u64;
        BoxCeilings {
            default_max_turns: self.config.max_turns,
            max_turns: self.config.max_turns,
            default_max_budget_cents: cents,
            max_budget_cents: cents,
        }
    }

    fn loaded_for(&self, job: &Job) -> Option<Loaded> {
        self.profiles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&Self::carry_key(job))
            .cloned()
    }

    /// Hands the proxy the hosts of [`Self::agent_hosts`] for `job`. A job whose agent no runner
    /// claims declares nothing.
    fn declare_agent_hosts(&self, job: &Job) {
        if let Some(runner) = crate::agent::resolve(&job.agent) {
            self.end
                .set_hosts(&job.job_id, &self.agent_hosts(job, runner.model_hosts()));
        }
    }

    /// The hosts the proxy admits to the agent of `job`: its runner's `model_hosts` and, for a
    /// Job whose Profile carries the `rust` tool, [`RUST_AGENT_HOSTS`] for cargo.
    ///
    /// The proxy keeps only the hosts inside the Box `egress_allow` ceiling, so a Box that does
    /// not list the crates hosts still refuses them. No other tool and no Profile field adds a
    /// host (ADR-0038, ADR-0124).
    fn agent_hosts(&self, job: &Job, model_hosts: &[&'static str]) -> Vec<&'static str> {
        let mut hosts = model_hosts.to_vec();
        let rust = self.profile_for(job).is_some_and(|applied| {
            applied
                .tools
                .iter()
                .any(|tool| tool.name() == fleet_core::tools::ToolName::Rust)
        });
        if rust {
            hosts.extend_from_slice(RUST_AGENT_HOSTS);
        }
        hosts
    }

    fn profile_for(&self, job: &Job) -> Option<Arc<Applied>> {
        self.loaded_for(job)
            .filter(|loaded| loaded.from_profile)
            .map(|loaded| loaded.applied)
    }

    fn keep_loaded(&self, job: &Job, applied: Applied, from_profile: bool) {
        self.profiles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                Self::carry_key(job),
                Loaded {
                    applied: Arc::new(applied),
                    from_profile,
                },
            );
    }

    /// Calls `f` with the bundle `job` runs with: the bundle [`AgentRunner::load_profile`]
    /// kept, else the box bundle.
    fn with_bundle<T>(&self, job: &Job, f: impl FnOnce(&Bundle) -> T) -> T {
        match self.loaded_for(job) {
            Some(loaded) => f(&loaded.applied.bundle),
            None => f(&self.config.bundle),
        }
    }

    /// The [`Bundle::sha256`] of the bundle `job` runs with.
    pub(crate) fn bundle_sha(&self, job: &Job) -> String {
        self.with_bundle(job, Bundle::sha256)
    }

    async fn load_layers(&self, job: &Job, box_name: &str) -> Result<Instructions, LayerRefusal> {
        let request = GetJobLayersRequest {
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            r#box: box_name.to_owned(),
        };
        let pins = layers::job_pins(job)?;
        let outcome = self.reporter.job_layers(request).await;
        if let Err(status) = &outcome {
            tracing::warn!(code = ?status.code(), "job layers fetch failed");
        }
        Ok(Instructions {
            layers: layers::fetched(outcome, &pins)?,
            runner: RunnerKind::Claude,
        })
    }

    /// Fetches the instruction layers of `job` and its Profile blob as box `box_name`, checks
    /// them against the job's pins, applies the Floor and the box ceilings and keeps one
    /// [`Applied`] per job for [`AgentRunner::run`].
    ///
    /// The layers must match `Job.layer_pins` through [`layers::fetched`]. Every job fetches
    /// its layers, a judge job included, and a judge job that carries a Profile is refused
    /// with [`LayerRefusal::JudgeProfile`] before any fetch. A job without a Profile, and every
    /// judge job, keeps the box bundle laid out by [`profile_apply::apply_layered`] under
    /// [`fleet_core::Profile::default`]: its `CLAUDE.md` composed with the layers, and an
    /// `AGENTS.md` of the Composed text with the context inline under a runner other than
    /// claude. Only a Profile bundle
    /// changes the agent argv and prompt.
    ///
    /// The ceilings are [`RunConfig::max_turns`] and [`RunConfig::max_budget_usd`]. Call
    /// [`AgentRunner::clear_profile`] when the job ends.
    ///
    /// # Errors
    ///
    /// Returns the [`LoadError`] of a failed fetch or check. The caller must end the job with
    /// [`LoadError::reason`] and must not run the agent: nothing falls back to the box bundle.
    pub async fn load_profile(&self, job: &Job, box_name: &str) -> Result<(), LoadError> {
        if job.kind() == JobKind::Judge && job.profile.is_some() {
            return Err(LoadError::Layers(LayerRefusal::JudgeProfile));
        }
        let instructions = self
            .load_layers(job, box_name)
            .await
            .map_err(LoadError::Layers)?;
        let Some(reference) = job.profile.as_ref() else {
            let applied = profile_apply::apply_layered(
                &fleet_core::Profile::default(),
                &[],
                &self.config.bundle,
                &self.ceilings(),
                &job.prompt,
                &instructions,
            )
            .map_err(|_| LoadError::Layers(LayerRefusal::Compose))?;
            self.keep_loaded(job, applied, false);
            return Ok(());
        };
        let request = GetProfileBlobRequest {
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            r#box: box_name.to_owned(),
        };
        let source = BlobSource {
            reporter: &self.reporter,
            request,
            content: OnceLock::new(),
        };
        let pin = profile_apply::job_pin(reference);
        let pulled = pull(&source, Some(&pin), SnapshotPolicy::Verify)
            .await
            .map_err(|err| {
                LoadError::from_pull(err, source.content.get().map_or(&[], Vec::as_slice))
            })?;
        let applied = profile_apply::apply_pulled(
            &pulled,
            &self.config.bundle,
            &self.ceilings(),
            self.config.model_allowlist.as_ref(),
            job.profile_tools_granted,
            &job.prompt,
            &instructions,
        )?;
        if !applied.dropped_allows.is_empty() {
            tracing::info!(
                dropped = applied.dropped_allows.len(),
                "profile allow rules dropped by the floor"
            );
        }
        self.queue_dropped_notes(job, &pulled.profile, &pulled.snapshot);
        self.keep_loaded(job, applied, true);
        Ok(())
    }

    /// Keeps a note for each subagent the job's runner drops, for the first stream of the job.
    ///
    /// `catalog` is the legacy `GetProfileBlobReply.catalog` snapshot the core pull verified,
    /// and the selection comes from the pulled Profile. A Job submitted after the ADR-0078
    /// conversion has an empty snapshot and gets no note. At most `MAX_DROPPED_NOTES` items are
    /// named and the rest collapse into one summary note. A runner that drops no subagent keeps
    /// nothing, and a selection that does not resolve logs a warning and keeps nothing.
    fn queue_dropped_notes(
        &self,
        job: &Job,
        profile: &fleet_core::Profile,
        catalog: &[fleet_core::catalog::CatalogEntry],
    ) {
        let notes = crate::agent::notes::dropped_subagent_events(
            &job.agent,
            &profile.selection,
            catalog,
            &self.job_redactor(&job.job_id),
            0,
            0,
        );
        match notes {
            Ok(notes) if !notes.is_empty() => {
                self.notes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(Self::carry_key(job), notes);
            }
            Ok(_) => {}
            Err(_) => tracing::warn!("profile selection did not resolve against the catalog"),
        }
    }

    fn take_notes(&self, job: &Job) -> Vec<pb::JobEvent> {
        self.notes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&Self::carry_key(job))
            .unwrap_or_default()
    }

    fn feed_notes(&self, job: &Job, stream: &Stream<'_, R>) {
        let notes = self.take_notes(job);
        if !notes.is_empty() {
            stream
                .feed()
                .queue_notes(&self.job_redactor(&job.job_id), notes);
        }
    }

    /// Fetches the stored transcript `job` grades, over `GetJobTranscript`, and writes it to
    /// `transcript.jsonl` in a fresh directory `<jobs_dir>/<job_id>`, which it returns.
    ///
    /// The text is redacted again before it is written. The judge agent runs in the returned
    /// directory and reads that one file. Call [`AgentRunner::clear_judge`] when the job ends.
    ///
    /// # Errors
    ///
    /// Returns the [`JudgeError`] of a failed fetch, an empty or oversize transcript or a
    /// directory that cannot be written. The caller must end the job with
    /// [`JudgeError::reason`] and must not run the agent.
    pub async fn load_judge(&self, job: &Job, box_name: &str) -> Result<PathBuf, JudgeError> {
        let root = self.config.jobs_dir.as_deref().ok_or(JudgeError::Dir)?;
        validate_job_id(&job.job_id).map_err(|_| JudgeError::Dir)?;
        let request = GetJobTranscriptRequest {
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            r#box: box_name.to_owned(),
        };
        let reply = self
            .reporter
            .job_transcript(request)
            .await
            .map_err(|status| {
                tracing::warn!(code = ?status.code(), "judge transcript fetch failed");
                JudgeError::Fetch
            })?;
        let bytes: usize = reply.chunks.iter().map(|chunk| chunk.text.len()).sum();
        if bytes > MAX_TRANSCRIPT_BYTES {
            return Err(JudgeError::Limit);
        }
        if bytes == 0 {
            return Err(JudgeError::Empty);
        }
        let mut text = String::with_capacity(bytes);
        for chunk in &reply.chunks {
            text.push_str(&chunk.text);
            if !chunk.text.is_empty() && !chunk.text.ends_with('\n') {
                text.push('\n');
            }
        }
        let mut text = self.redactor.redact_str(&text).into_owned();
        if reply
            .chunks
            .iter()
            .any(|chunk| chunk.truncated && !chunk.text.is_empty())
        {
            text.push_str(JUDGE_CUT_NOTICE);
        }
        if reply
            .chunks
            .iter()
            .any(|chunk| chunk.truncated && chunk.text.is_empty())
        {
            text.push_str(JUDGE_TRUNCATED_NOTICE);
        }
        let dir = root.join(&job.job_id);
        let written = std::fs::remove_dir_all(&dir)
            .or_else(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(err)
                }
            })
            .and_then(|()| std::fs::create_dir_all(&dir))
            .and_then(|()| std::fs::write(dir.join(JUDGE_TRANSCRIPT_FILE), text.as_bytes()));
        if let Err(err) = written {
            tracing::warn!(kind = ?err.kind(), "judge workspace could not be written");
            return Err(JudgeError::Dir);
        }
        Ok(dir)
    }

    /// Removes the directory [`AgentRunner::load_judge`] made for `job`.
    pub fn clear_judge(&self, job: &Job) {
        if let Some(root) = self.config.jobs_dir.as_deref()
            && validate_job_id(&job.job_id).is_ok()
        {
            let _ = std::fs::remove_dir_all(root.join(&job.job_id));
        }
    }

    /// Ends a judge job whose agent exited cleanly.
    ///
    /// The last non-empty line of the agent's final result must be `VERDICT: <score>
    /// <reason>`, with a score from 0 to [`MAX_VERDICT_SCORE`]. The reason is redacted and cut
    /// to [`MAX_VERDICT_REASON_BYTES`]. The terminal report is `SUCCEEDED` with the verdict. A
    /// job with no parseable verdict, or no model name in the stream, is `FAILED` with a fixed
    /// error and sends no verdict. Returns true when a verdict was sent.
    pub async fn finish_judge(&self, job: &Job) -> bool {
        let mut stream = self.resume(job);
        let verdict = stream.result_text.as_deref().and_then(|text| {
            parse_verdict(
                text,
                stream.model.as_deref().unwrap_or_default(),
                &self.job_redactor(&job.job_id),
            )
        });
        let sent = verdict.is_some();
        match verdict {
            Some(verdict) => {
                stream
                    .terminal(Terminal {
                        state: JobState::Succeeded,
                        exit_code: Some(0),
                        error: None,
                        branch: None,
                        pr_url: None,
                        verdict: Some(verdict),
                        ci: None,
                        class: None,
                    })
                    .await;
            }
            None => {
                stream.fail(None, ERR_JUDGE_VERDICT).await;
            }
        }
        sent
    }

    #[cfg(test)]
    pub(crate) fn has_notes(&self, job: &Job) -> bool {
        self.notes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&Self::carry_key(job))
    }

    #[cfg(test)]
    pub(crate) fn has_profile(&self, job: &Job) -> bool {
        self.profile_for(job).is_some()
    }

    /// Forgets the [`Applied`] bundle [`AgentRunner::load_profile`] kept for `job`.
    pub fn clear_profile(&self, job: &Job) {
        self.profiles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&Self::carry_key(job));
        self.take_notes(job);
        self.clear_tool_path(job);
    }

    fn take_phases(&self, job: &Job) -> Phases {
        self.phases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&Self::carry_key(job))
            .unwrap_or_default()
    }

    /// Takes tool hook reports for running jobs from `hub`.
    ///
    /// A job registers its id in the hub while its agent runs. Each report fills the exit code
    /// and duration of the matching tool event, and the summary counts it once per tool use id.
    #[must_use]
    pub fn with_hook_hub(mut self, hub: Arc<HookHub>) -> Self {
        self.hub = Some(hub);
        self
    }

    /// Registers the feed of each job with `feeds` while its agent runs, so the fetch service
    /// can record the job's fetch events. The stream forgets the feed when the agent run ends and
    /// [`AgentRunner::end_job`] forgets it again when the whole job ends.
    #[must_use]
    pub fn with_feed_book(mut self, feeds: Arc<FeedBook>) -> Self {
        self.feeds = Some(feeds);
        self
    }

    /// Injects the ask MCP server into each Claude job that has a gate in `gates`, and pauses
    /// the job's wall-clock timeout while one of its Asks is open.
    #[must_use]
    pub fn with_ask_gates(mut self, gates: AskGates) -> Self {
        self.asks = Some(gates);
        self
    }

    fn ask_gate(&self, job: &Job) -> Option<Arc<AskGate>> {
        if job.kind() == JobKind::Judge {
            return None;
        }
        self.asks.as_ref()?.get(&job.job_id)
    }

    /// Runs `end` when a job ends, see [`AgentRunner::end_job`].
    #[must_use]
    pub fn with_job_end(mut self, end: JobEnd) -> Self {
        self.end = end;
        self
    }

    /// A guard that calls [`AgentRunner::end_job`] for `job` when it drops. The caller holds
    /// it for the whole job so every end path passes it.
    pub fn end_guard<'a>(&'a self, job: &'a Job) -> JobEndGuard<'a, R> {
        JobEndGuard { runner: self, job }
    }

    /// Clears what the runner and its services keep for `job` once the whole job is over.
    ///
    /// The stream forgets the feed when the agent run ends, and `finish` resumes it from a
    /// carry, so the job is over only after both. This drops a carry that nothing resumed,
    /// the phases and publish state kept for the job, forgets the feed, and fires the
    /// [`JobEnd`] hooks (fetch and proxy counters, registry entries). The carry, phases,
    /// and notes are keyed by job id and attempt, so a late call for an
    /// old attempt leaves a retry's home in place; the rest is keyed by job id, and a retry
    /// attempt of the same id starts from nothing, because each attempt ends here. Safe to call twice and for an unknown job.
    pub fn end_job(&self, job: &Job) {
        let key = Self::carry_key(job);
        self.carries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        self.phases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        self.notes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        self.gathered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&job.job_id);
        self.forget_publish(&job.job_id);
        self.forget_job_redactor(&job.job_id);
        if let Some(feeds) = &self.feeds {
            feeds.forget(&job.job_id);
        }
        self.end.fire(&job.job_id);
    }

    fn feed_book(&self, job_id: &str) -> Option<(Arc<FeedBook>, Redactor)> {
        self.feeds
            .clone()
            .map(|feeds| (feeds, Redactor::clone(&self.job_redactor(job_id))))
    }

    fn bind_limits(job: &Job, limits: &LimitSink) {
        if job.kind() != JobKind::Judge {
            limits.bind();
        }
    }

    fn carry_key(job: &Job) -> String {
        format!("{}#{}", job.job_id, job.attempt)
    }

    fn stash(&self, job: &Job, carry: Carry) {
        self.carries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(Self::carry_key(job), carry);
    }

    fn resume<'a>(&'a self, job: &'a Job) -> Stream<'a, R> {
        let carry = self
            .carries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&Self::carry_key(job))
            .unwrap_or_default();
        let mut stream = Stream::new(
            &self.reporter,
            job,
            self.config.terminal_report_timeout,
            carry,
            self.hub.clone(),
            self.feed_book(&job.job_id),
        );
        stream.feed().record(self.take_phases(job));
        self.feed_notes(job, &stream);
        stream.failure = self.failure_source(job);
        stream
    }

    /// The longest time the caller should let the workspace step run.
    #[must_use]
    pub const fn prepare_timeout(&self) -> Duration {
        self.config.prepare_timeout
    }

    /// Runs `work` and renews the job lease while it runs.
    ///
    /// An empty `ReportJob` goes out every [`RunConfig::report_interval`] until `work`
    /// completes. A `FAILED_PRECONDITION` reply drops `work` and gives
    /// [`Interrupt::Lost`], a reply with `cancel_requested` gives [`Interrupt::Cancelled`].
    /// Other report errors are ignored: the terminal report decides the outcome.
    ///
    /// # Errors
    ///
    /// Returns the [`Interrupt`] that stopped `work`.
    pub async fn keep_alive<T>(
        &self,
        job: &Job,
        work: impl Future<Output = T>,
    ) -> Result<T, Interrupt> {
        self.alive(job, "", work).await
    }

    async fn alive<T>(
        &self,
        job: &Job,
        progress: &str,
        work: impl Future<Output = T>,
    ) -> Result<T, Interrupt> {
        tokio::select! {
            out = work => Ok(out),
            stop = self.renew(job, progress) => Err(stop),
        }
    }

    async fn renew(&self, job: &Job, progress: &str) -> Interrupt {
        loop {
            tokio::time::sleep(self.config.report_interval).await;
            match self
                .reporter
                .report(report_request(job, progress, Vec::new()))
                .await
            {
                Err(status) if status.code() == Code::FailedPrecondition => {
                    tracing::warn!("job lease lost");
                    return Interrupt::Lost;
                }
                Ok(reply) if reply.cancel_requested => return Interrupt::Cancelled,
                _ => {}
            }
        }
    }

    /// Sends a terminal `CANCELLED` report, for a job cancelled before the agent started.
    /// The report waits at most [`RunConfig::terminal_report_timeout`].
    pub async fn cancel_job(&self, job: &Job) {
        let mut stream = self.resume(job);
        stream.cancelled().await;
    }

    /// Runs `claude -p <prompt> --output-format stream-json --verbose` in `cwd`.
    ///
    /// The child gets no stdin, its own process group, `FLEET_JOB_ID` and `SWARM_BOX=1`.
    /// It gets `--dangerously-skip-permissions` only when the config marks the box
    /// disposable and the Job has no Profile. Exit 0 is [`AgentOutcome::Succeeded`]. A nonzero
    /// exit, a signal, a start failure or the timeout sends a terminal `FAILED` report and returns
    /// [`AgentOutcome::Failed`]. A report reply with `cancel_requested` gives
    /// [`AgentOutcome::Cancelled`] after `SIGTERM`, the cancel grace and `SIGKILL`. A
    /// `FAILED_PRECONDITION` reply gives [`AgentOutcome::Lost`]. The whole process group is
    /// killed on every exit path, so no background descendant outlives the run. Every report
    /// is raced against the deadline and shutdown, and the terminal report waits at most
    /// [`RunConfig::terminal_report_timeout`], so a hung server never delays the kill.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] when `shutdown` fires or the child cannot be awaited. The
    /// process group is killed and a best-effort terminal `FAILED` report is sent first.
    pub async fn run(
        &self,
        job: &Job,
        cwd: &Path,
        shutdown: Shutdown,
    ) -> Result<AgentOutcome, RunError> {
        self.run_launched(job, cwd, shutdown, |spec| self.launcher.launch(spec))
            .await
    }

    /// Like [`Self::run`], but `wrap` turns the spawned child into the value the runner
    /// awaits for its exit.
    ///
    /// # Errors
    ///
    /// Same as [`Self::run`].
    pub async fn run_with<W: ChildWait + 'static>(
        &self,
        job: &Job,
        cwd: &Path,
        shutdown: Shutdown,
        wrap: impl FnOnce(Child) -> W + Send,
    ) -> Result<AgentOutcome, RunError> {
        let mut wrap = Some(wrap);
        self.run_launched(job, cwd, shutdown, move |spec| {
            wrap.take().map_or_else(
                || Err(io::Error::other("the child wrapper is single-use")),
                |wrap| spawn_direct(&spec, wrap),
            )
        })
        .await
    }

    async fn run_launched(
        &self,
        job: &Job,
        cwd: &Path,
        shutdown: Shutdown,
        launch: impl FnMut(AgentSpec) -> io::Result<Launched> + Send,
    ) -> Result<AgentOutcome, RunError> {
        let mut stream = Stream::new(
            &self.reporter,
            job,
            self.config.terminal_report_timeout,
            Carry::default(),
            self.hub.clone(),
            self.feed_book(&job.job_id),
        );
        stream.feed().record(self.take_phases(job));
        self.feed_notes(job, &stream);
        stream.failure = self.failure_source(job);
        let result = self
            .run_stream(job, cwd, shutdown, &mut stream, launch)
            .await;
        if matches!(result, Ok(AgentOutcome::Succeeded)) {
            self.stash(job, stream.carry());
        }
        result
    }

    async fn run_stream(
        &self,
        job: &Job,
        cwd: &Path,
        shutdown: Shutdown,
        stream: &mut Stream<'_, R>,
        mut launch: impl FnMut(AgentSpec) -> io::Result<Launched> + Send,
    ) -> Result<AgentOutcome, RunError> {
        if let Some(refusal) = self.agent_refusal(job) {
            return Ok(stream.fail(None, refusal).await);
        }
        let _busy = match self.hold_login(job, stream, &shutdown).await {
            Ok(busy) => busy,
            Err(end) => return end,
        };
        let root = self.jobs_root(cwd);
        let created = self.with_bundle(job, |bundle| {
            JobDir::create_shared(root, &job.job_id, bundle, self.config.job_gid, Some(cwd))
        });
        let job_dir = match created {
            Ok(dir) => dir,
            Err(err) => {
                tracing::warn!(kind = ?err.kind(), "agent config dir could not be created");
                return Ok(stream.fail(None, ERR_START).await);
            }
        };
        let mut spec = self.agent_spec(job, cwd, &job_dir.home());
        self.stamp_claude_version(cwd, &job_dir.home(), &mut spec)
            .await;
        stream.feed().set_stamp(spec.stamp.clone());
        self.declare_agent_hosts(job);
        let program = spec.argv.first().cloned().unwrap_or_default();
        let t0 = Instant::now();
        if let Some(stop) = self.run_setup(job, shutdown.clone(), stream).await {
            return stop;
        }
        let gate = self.ask_gate(job);
        let mut ctl = Ctl {
            cwd: cwd.to_path_buf(),
            deadline: Box::pin(tokio::time::sleep(self.config.timeout)),
            shutdown,
            asks: gate
                .as_ref()
                .map(|gate| (Arc::clone(gate), gate.subscribe())),
        };
        let first = spec;
        let mut spec = first.clone();
        let mut refreshes = 0;
        loop {
            Self::bind_limits(job, &stream.limits);
            stream.limits.reopen();
            let Launched {
                stdout,
                mut proc,
                telemetry,
            } = match launch(spec) {
                Ok(launched) => launched,
                Err(err) => {
                    tracing::warn!(
                        program = %Path::new(&program).display(),
                        kind = ?err.kind(),
                        "agent could not be spawned"
                    );
                    return Ok(stream.fail(None, ERR_START).await);
                }
            };
            let capture = self.start_capture(job, t0, telemetry).await;
            let end = self.drive(proc.as_mut(), stdout, stream, &mut ctl).await;
            self.reap(job, proc.as_mut(), &end, capture).await;
            stream.limits.mark_exit();
            let status = match end {
                Ok(status) => status,
                Err(End::Timeout) => return Ok(stream.fail(None, ERR_TIMEOUT).await),
                Err(End::Cancel) => {
                    stream.cancelled().await;
                    return Ok(AgentOutcome::Cancelled);
                }
                Err(End::Lost) => return Ok(AgentOutcome::Lost),
                Err(End::Shutdown) => {
                    stream.fail(None, ERR_SHUTDOWN).await;
                    return Err(RunError);
                }
                Err(End::Wait) => {
                    stream.fail(None, ERR_WAIT).await;
                    return Err(RunError);
                }
            };
            match self
                .after_auth(job, stream, &first, status, refreshes, &mut ctl.shutdown)
                .await
            {
                AuthStep::Resume(next) => {
                    refreshes += 1;
                    spec = *next;
                    stream.set_phase(PHASE);
                }
                AuthStep::Stop(error) => return Ok(stream.fail(status.code(), error).await),
                AuthStep::End(outcome) => return outcome,
                AuthStep::Ignore => {
                    return Ok(stream.exited(status.code(), proc.timed_out()).await);
                }
            }
        }
    }

    async fn reap(
        &self,
        job: &Job,
        proc: &mut dyn AgentProc,
        end: &Result<ExitStatus, End>,
        capture: Option<Capture>,
    ) {
        if end.is_err() {
            proc.cancel_services();
        }
        if matches!(end, Err(End::Cancel)) {
            proc.terminate();
            let _ = tokio::time::timeout(self.config.cancel_grace, proc.wait()).await;
        }
        proc.kill();
        let _ = proc.wait().await;
        self.stop_capture(job, capture).await;
    }

    /// Verifies the login of `job`, holds it busy and refreshes it before the agent starts.
    ///
    /// `Ok(None)` is a job with no login. `Err` is the end of the run.
    async fn hold_login(
        &self,
        job: &Job,
        stream: &mut Stream<'_, R>,
        shutdown: &Shutdown,
    ) -> Result<Option<crate::login::BusyGuard>, Result<AgentOutcome, RunError>> {
        let Ok(verified) = self.verify_login(job) else {
            tracing::warn!("login directory is not available");
            return Err(Ok(stream.fail(None, ERR_LOGIN).await));
        };
        let Some(name) = verified else {
            return Ok(None);
        };
        let busy = self.config.busy_logins.hold(name.clone());
        self.ensure_login(job, &name, stream, &mut shutdown.clone())
            .await
            .map_or(Ok(Some(busy)), Err)
    }

    /// Refreshes the login of `job` before the agent starts (ADR-0133).
    ///
    /// The agent has no route to the OAuth endpoint, so an expired access token ends its run on a
    /// 401. The refresh runs here, on the box as the login user, and is skipped while the last one
    /// has time left. A login the auth server rejects fails the job with [`ERR_LOGIN_EXPIRED`]
    /// before the launch. Any other failed refresh does not stop the job: the token may still be
    /// valid, and a 401 takes the path of [`Self::after_auth`]. Returns the end of the run when the
    /// lease is lost, the job is cancelled or the box shuts down meanwhile.
    async fn ensure_login(
        &self,
        job: &Job,
        name: &LoginName,
        stream: &mut Stream<'_, R>,
        shutdown: &mut Shutdown,
    ) -> Option<Result<AgentOutcome, RunError>> {
        let (Some(login_refresh), Ok(Some(dir))) = (self.refresher.as_ref(), self.login_dir(job))
        else {
            return None;
        };
        if is_token_login(&dir) {
            return None;
        }
        let work = self.keep_alive(job, login_refresh.ensure(name, &dir));
        let guarded = tokio::select! {
            guarded = work => guarded,
            () = shutdown.requested() => {
                stream.fail(None, ERR_SHUTDOWN).await;
                return Some(Err(RunError));
            }
        };
        match guarded {
            Err(Interrupt::Lost) => Some(Ok(AgentOutcome::Lost)),
            Err(Interrupt::Cancelled) => {
                stream.cancelled().await;
                Some(Ok(AgentOutcome::Cancelled))
            }
            Ok(Refresh::Dead) => {
                tracing::warn!(
                    login = name.as_str(),
                    "login is rejected, the job fails closed"
                );
                Some(Ok(stream.fail(None, ERR_LOGIN_EXPIRED).await))
            }
            Ok(Refresh::Transient) => {
                tracing::warn!(
                    login = name.as_str(),
                    "login refresh before the start failed"
                );
                None
            }
            Ok(Refresh::Refreshed) => None,
        }
    }

    /// Decides what a run that ended with `status` means for the login (ADR-0123).
    ///
    /// Only a failed run whose stdout carried a 401 result acts. A setup-token login and a job
    /// past [`MAX_LOGIN_REFRESHES`] stop with a fixed error. Otherwise the phase becomes
    /// [`PHASE_AWAITING_REFRESH`], the lease is kept alive while the refresher runs, and a
    /// refreshed login gives the spec that resumes the latest session. Without a refresher or a
    /// login directory the run ends as any failed run.
    async fn after_auth(
        &self,
        job: &Job,
        stream: &mut Stream<'_, R>,
        first: &AgentSpec,
        status: ExitStatus,
        refreshes: u32,
        shutdown: &mut Shutdown,
    ) -> AuthStep {
        if status.success() || !stream.auth.take_unauthorized() {
            return AuthStep::Ignore;
        }
        let (Ok(Some(dir)), Ok(name)) = (self.login_dir(job), LoginName::new(&job.claude_login))
        else {
            return AuthStep::Ignore;
        };
        if is_token_login(&dir) {
            return AuthStep::Stop(ERR_TOKEN_EXPIRED);
        }
        let Some(login_refresh) = self.refresher.as_ref() else {
            return AuthStep::Ignore;
        };
        if refreshes >= MAX_LOGIN_REFRESHES {
            return AuthStep::Stop(ERR_REFRESH_LIMIT);
        }
        stream.set_phase(PHASE_AWAITING_REFRESH);
        stream.announce().await;
        let mut retried = false;
        let guarded = loop {
            let work = self.keep_alive(job, login_refresh.refresh(&name, &dir));
            let guarded = tokio::select! {
                guarded = work => guarded,
                () = shutdown.requested() => {
                    stream.fail(None, ERR_SHUTDOWN).await;
                    return AuthStep::End(Err(RunError));
                }
            };
            if matches!(guarded, Ok(Refresh::Transient)) && !retried {
                retried = true;
                continue;
            }
            break guarded;
        };
        match guarded {
            Err(Interrupt::Lost) => AuthStep::End(Ok(AgentOutcome::Lost)),
            Err(Interrupt::Cancelled) => {
                stream.cancelled().await;
                AuthStep::End(Ok(AgentOutcome::Cancelled))
            }
            Ok(Refresh::Dead) => AuthStep::Stop(ERR_LOGIN_EXPIRED),
            Ok(Refresh::Transient) => AuthStep::Stop(ERR_REFRESH_UNAVAILABLE),
            Ok(Refresh::Refreshed) => {
                stream.limits.forget_auth_failed();
                let session = stream
                    .auth
                    .session()
                    .or(stream.session.as_deref())
                    .map(str::to_owned);
                let Some(session) = session else {
                    return AuthStep::Stop(ERR_NO_SESSION);
                };
                match resume_spec(first, &session, stream.auth.spent()) {
                    Ok(next) => AuthStep::Resume(Box::new(next)),
                    Err(Capped::Turns) => AuthStep::Stop(ERR_MAX_TURNS),
                    Err(Capped::Budget) => AuthStep::Stop(ERR_BUDGET),
                }
            }
        }
    }

    async fn stamp_claude_version(&self, cwd: &Path, home: &Path, spec: &mut AgentSpec) {
        if let Some(version) = self.claude_version(cwd, home).await {
            spec.stamp.claude_version = version;
        }
    }

    async fn run_setup(
        &self,
        job: &Job,
        shutdown: Shutdown,
        stream: &mut Stream<'_, R>,
    ) -> Option<Result<AgentOutcome, RunError>> {
        let stop = self.run_setup_steps(job, shutdown, stream).await;
        let ran = self
            .setup
            .as_ref()
            .is_some_and(|setup| setup.has_scripts(&job.job_id));
        if ran {
            self.declare_agent_hosts(job);
        }
        stop
    }

    async fn run_setup_steps(
        &self,
        job: &Job,
        mut shutdown: Shutdown,
        stream: &mut Stream<'_, R>,
    ) -> Option<Result<AgentOutcome, RunError>> {
        let setup = self.setup.as_ref()?;
        let redactor = self.job_redactor(&job.job_id);
        let work = setup.run(&job.job_id, &redactor);
        let guarded = tokio::select! {
            guarded = self.keep_alive(job, work) => guarded,
            () = shutdown.requested() => {
                stream.fail(None, ERR_SHUTDOWN).await;
                return Some(Err(RunError));
            }
        };
        let report = match guarded {
            Ok(report) => report,
            Err(Interrupt::Lost) => return Some(Ok(AgentOutcome::Lost)),
            Err(Interrupt::Cancelled) => {
                stream.cancelled().await;
                return Some(Ok(AgentOutcome::Cancelled));
            }
        };
        let notes = report
            .notes
            .into_iter()
            .map(|detail| pb::JobEvent {
                kind: pb::JobEventKind::Phase.into(),
                detail: Some(detail),
                ..pb::JobEvent::default()
            })
            .collect::<Vec<_>>();
        if !notes.is_empty() {
            stream.feed().queue_notes(&redactor, notes);
        }
        if report.failed.is_some() {
            stream.set_phase(PHASE_SETUP);
            return Some(Ok(stream.fail(None, ERR_SETUP).await));
        }
        None
    }

    /// Publishes the agent's work and sends the terminal report.
    ///
    /// Commits on `swarm/<job_id>` beyond `origin/<base_ref>` are pushed to the job's repo
    /// url. None gives a `SUCCEEDED` report with no branch and no pull request. Otherwise,
    /// unless the job has `open_pr` off, `gh pr create` runs and the last stdout line that
    /// is an `https` url becomes `pr_url`.
    ///
    /// A fix Job (`parent_job_id` set, ADR-0028) pushes `swarm/<job_id>` to the existing branch
    /// named by its `base_ref`, which must pass [`fleet_proto::is_swarm_branch`] or the job
    /// fails with the push error before any process starts. The refspec has no `+`, so a
    /// branch that moved ahead of the job is refused, never rewritten. No pull request is
    /// created: the `pr_url` the server stored with the Job is the one the CI watch follows,
    /// when it passes [`fleet_proto::is_ci_url`].
    ///
    /// No credentialed command runs in the agent's repo. A throwaway bare repo under the
    /// jobs directory fetches the branch from the worktree with no tokens in the
    /// environment. The push (`--no-verify`, no hooks path, no stored credential helper, no
    /// global or system git config) and `gh` run from that repo with an allowlisted
    /// environment, a scratch `HOME` and scratch config dirs. The push holds only
    /// `GIT_ASKPASS` (the fleetd binary), the `FLEETD_ASKPASS` marker, `FLEETD_ASKPASS_HOST` and
    /// the `GH_TOKEN` it prints, and `gh` only its own token, so config the agent planted
    /// cannot capture a token. The push allows `https`
    /// remotes on the policy hosts only, and the helper answers only for those hosts. A
    /// failure sends a `FAILED` report with a fixed error and the redacted, bounded tail of
    /// the helper's stderr as one transcript chunk. The raw output goes nowhere else.
    ///
    /// The publish state is shared with the credential broker ([`crate::publish::JobPublish`]).
    /// A head the broker already pushed is not pushed again, a commit made after it is, and a
    /// pull request the broker opened is reused. The step never depends on the broker having
    /// succeeded: with no broker call it pushes and opens the pull request itself. Broker and
    /// finish publish operations of one Job run one at a time.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] when `shutdown` fires. A best-effort `FAILED` report is sent
    /// first and the helper's process group is killed. A lost lease returns
    /// [`FinishOutcome::Lost`] and a cancel returns [`FinishOutcome::Cancelled`], both as `Ok`.
    pub async fn finish(
        &self,
        job: &Job,
        cwd: &Path,
        shutdown: Shutdown,
    ) -> Result<FinishOutcome, RunError> {
        let outcome = self.finish_inner(job, cwd, shutdown).await;
        self.forget_publish(&job.job_id);
        outcome
    }

    async fn finish_inner(
        &self,
        job: &Job,
        cwd: &Path,
        shutdown: Shutdown,
    ) -> Result<FinishOutcome, RunError> {
        let mut stream = self.resume(job);
        let redactor = self.job_redactor(&job.job_id);
        let mut ctl = Ctl {
            cwd: PathBuf::new(),
            deadline: Box::pin(tokio::time::sleep(self.config.finish_timeout)),
            shutdown,
            asks: None,
        };
        let progress = stream.progress.clone();
        let mut phases = Phases::default();
        let raced = ctl
            .race(self.alive(
                job,
                &progress,
                Box::pin(self.publish(job, cwd, &mut phases)),
            ))
            .await;
        stream.feed().record(phases);
        match raced {
            Ok(Err(Interrupt::Lost)) => Ok(FinishOutcome::Lost),
            Ok(Err(Interrupt::Cancelled)) => {
                stream.cancelled().await;
                Ok(FinishOutcome::Cancelled)
            }
            Ok(Ok(Ok(published))) => {
                let ci = match published.pr_url.as_deref() {
                    Some(url) => {
                        match Box::pin(self.watch_ci(job, cwd, url, &progress, &mut ctl)).await {
                            ci::Watched::Done(ci) => Some(ci),
                            ci::Watched::Lost => return Ok(FinishOutcome::Lost),
                            ci::Watched::Failed(error) => {
                                stream
                                    .end_published(JobState::Failed, Some(error), &published)
                                    .await;
                                return Ok(FinishOutcome::Failed { error });
                            }
                            stopped => {
                                let cancelled = matches!(stopped, ci::Watched::Cancelled);
                                let (state, error) = if cancelled {
                                    (JobState::Cancelled, None)
                                } else {
                                    (JobState::Failed, Some(ERR_SHUTDOWN))
                                };
                                stream.end_published(state, error, &published).await;
                                return if cancelled {
                                    Ok(FinishOutcome::Cancelled)
                                } else {
                                    Err(RunError)
                                };
                            }
                        }
                    }
                    None => None,
                };
                if published.branch.is_none() {
                    tracing::info!("job ended with no changes");
                    stream.push(&redactor, NO_CHANGES_NOTE);
                }
                self.report_timing(job, &redactor, &mut stream).await;
                stream
                    .terminal(Terminal::succeeded(
                        published.branch.clone(),
                        published.pr_url.clone(),
                        ci,
                    ))
                    .await;
                Ok(FinishOutcome::Succeeded {
                    branch: published.branch,
                    pr_url: published.pr_url,
                })
            }
            Ok(Ok(Err(failure))) => {
                tracing::warn!(
                    error = failure.error,
                    stderr_tail = %Self::log_tail(&redactor, &failure.tail),
                    "job publish step failed"
                );
                for line in failure.tail.lines() {
                    stream.push(&redactor, line);
                }
                stream.fail(None, failure.error).await;
                Ok(FinishOutcome::Failed {
                    error: failure.error,
                })
            }
            Err(Stop::Timeout) => {
                stream.fail(None, ERR_FINISH_TIMEOUT).await;
                Ok(FinishOutcome::Failed {
                    error: ERR_FINISH_TIMEOUT,
                })
            }
            Err(Stop::Shutdown) => {
                stream.fail(None, ERR_SHUTDOWN).await;
                Err(RunError)
            }
        }
    }

    async fn start_capture(
        &self,
        job: &Job,
        t0: Instant,
        telemetry: Option<TelemetryCapture>,
    ) -> Option<Capture> {
        let wiring = self.timing.as_ref()?;
        let redactor = self.job_redactor(&job.job_id);
        Some(Capture::start(wiring, t0, &redactor, telemetry).await)
    }

    async fn stop_capture(&self, job: &Job, capture: Option<Capture>) {
        let Some(capture) = capture else { return };
        let gathered = capture.stop().await;
        self.gathered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(job.job_id.clone(), gathered);
    }

    async fn report_timing(&self, job: &Job, redactor: &Redactor, stream: &mut Stream<'_, R>) {
        let Some(wiring) = &self.timing else { return };
        let gathered = self
            .gathered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&job.job_id);
        let Some(gathered) = gathered else { return };
        let built = gathered.request(&job.job_id, job.attempt, &job.r#box, gathered.wall_ms());
        for note in &built.notes {
            stream.push(redactor, note.text());
        }
        let sent = tokio::time::timeout(wiring.send_timeout, wiring.sink.send(built.request)).await;
        match sent {
            Ok(Ok(outcome)) => tracing::info!(?outcome, "timing report ended"),
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "timing report not sent");
                stream.push(redactor, Note::ReportLost.text());
            }
            Err(_) => {
                tracing::warn!("timing report timed out");
                stream.push(redactor, Note::ReportLost.text());
            }
        }
    }

    /// Sends a terminal `FAILED` report with a fixed `error`, for a job that failed before
    /// the agent started. The report waits at most [`RunConfig::terminal_report_timeout`].
    pub async fn fail_job(&self, job: &Job, error: &'static str) {
        let mut stream = self.resume(job);
        stream.fail(None, error).await;
    }

    /// [`AgentRunner::fail_job`] reported under `phase`.
    pub async fn fail_job_in(&self, job: &Job, phase: &'static str, error: &'static str) {
        let mut stream = self.resume(job);
        stream.set_phase(phase);
        stream.fail(None, error).await;
    }

    fn log_tail(redactor: &Redactor, stderr: &str) -> String {
        let redacted = redactor.redact_str(stderr);
        let mut start = redacted.len().saturating_sub(LOG_TAIL_BYTES);
        while !redacted.is_char_boundary(start) {
            start += 1;
        }
        redacted.get(start..).unwrap_or_default().to_owned()
    }

    /// Runs `bin` in `dir` with a scrubbed environment and captures up to [`CAPTURE_BYTES`] of
    /// each stream, keeping the head.
    ///
    /// A [`Scope::Push`] or [`Scope::Gh`] child first refreshes the installation token of its
    /// job and holds a lease on that token until the child exits, so a later refresh cannot
    /// revoke it mid-run. The other scopes take no lease.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::Start`] when the child cannot start, [`CaptureError::Timeout`]
    /// when it outlives the finish timeout, and [`CaptureError::Credentials`] when the token
    /// refresh before a Push or Gh child fails for good.
    pub(crate) async fn helper(
        &self,
        bin: &Path,
        dir: &Path,
        args: &[&str],
        scope: Scope<'_>,
    ) -> Result<Captured, CaptureError> {
        self.helper_limited(bin, dir, args, scope, CAPTURE_BYTES)
            .await
    }

    /// [`Self::helper`] with a capture `limit` in bytes per stream.
    ///
    /// A [`Scope::Push`] or [`Scope::Gh`] child first refreshes the installation token of its
    /// job and holds a lease on that token until the child exits, so a later refresh cannot
    /// revoke it mid-run. The other scopes take no lease.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::Start`] when the child cannot start, [`CaptureError::Timeout`]
    /// when it outlives the finish timeout, and [`CaptureError::Credentials`] when the token
    /// refresh before a Push or Gh child fails for good.
    pub(crate) async fn helper_limited(
        &self,
        bin: &Path,
        dir: &Path,
        args: &[&str],
        scope: Scope<'_>,
        limit: u64,
    ) -> Result<Captured, CaptureError> {
        self.helper_keeping(bin, dir, args, scope, limit, false)
            .await
    }

    async fn helper_tail(
        &self,
        bin: &Path,
        dir: &Path,
        args: &[&str],
        scope: Scope<'_>,
    ) -> Result<Captured, CaptureError> {
        self.helper_keeping(bin, dir, args, scope, CAPTURE_BYTES, true)
            .await
    }

    /// [`Self::helper_limited`] that keeps the tail of each stream when `tail` is set, else the
    /// head.
    ///
    /// A [`Scope::Push`] or [`Scope::Gh`] child first refreshes the installation token of its
    /// job and holds a lease on that token until the child exits, so a later refresh cannot
    /// revoke it mid-run. The other scopes take no lease.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::Start`] when the child cannot start, [`CaptureError::Timeout`]
    /// when it outlives the finish timeout, and [`CaptureError::Credentials`] when the token
    /// refresh before a Push or Gh child fails for good.
    async fn helper_keeping(
        &self,
        bin: &Path,
        dir: &Path,
        args: &[&str],
        scope: Scope<'_>,
        limit: u64,
        tail: bool,
    ) -> Result<Captured, CaptureError> {
        let leased = if let Scope::Push(id) | Scope::Gh(id) = scope {
            self.refresh_token(id)
                .await
                .map_err(CaptureError::Credentials)?;
            self.credentials
                .as_ref()
                .and_then(|book| book.lease_held(id))
        } else {
            None
        };
        let home = dir.join(HOME_DIR);
        let mut command = Command::new(bin);
        command
            .current_dir(dir)
            .args(args)
            .env_clear()
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_DATA_HOME", home.join(".local"))
            .env("XDG_STATE_HOME", home.join(".state"))
            .env("GIT_DIR", dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GH_PROMPT_DISABLED", "1");
        let allowed: &[&str] = match scope {
            Scope::Clean | Scope::Tree(..) => &CLEAN_ENV,
            Scope::Push(_) => &PUSH_ENV,
            Scope::Gh(_) => &GH_ENV,
        };
        let token_host = self.config.repo_policy.token_host();
        let holder = self.credentials.is_some();
        let kept = |name: &OsString| {
            allowed.iter().any(|keep| name == keep)
                && match name.to_str() {
                    Some("GH_TOKEN" | "GH_ENTERPRISE_TOKEN") if holder => false,
                    Some("GH_TOKEN") => token_host.is_some(),
                    Some("GH_ENTERPRISE_TOKEN") => {
                        token_host.is_some_and(|host| !host.eq_ignore_ascii_case("github.com"))
                    }
                    _ => true,
                }
        };
        command.envs(
            self.config
                .base_env
                .iter()
                .filter(|(name, _)| kept(name))
                .map(|(name, value)| (name, value)),
        );
        match scope {
            Scope::Clean | Scope::Tree(..) => command.env("GIT_ALLOW_PROTOCOL", "file"),
            Scope::Push(_) => command
                .env("GIT_ALLOW_PROTOCOL", self.config.repo_policy.protocols())
                .envs(askpass::env(&self.config.askpass_bin))
                .env(
                    askpass::HOST_ENV,
                    self.job_token_host(leased.as_ref().map(|(held, _)| held.as_ref()))
                        .map(|(host, _)| host)
                        .unwrap_or_default(),
                ),
            Scope::Gh(_) => command
                .envs(token_host.map(|host| ("GH_HOST", host)))
                .env("GH_CONFIG_DIR", dir.join(GH_CONFIG_DIR))
                .env("GH_NO_UPDATE_NOTIFIER", "1")
                .env("GH_BROWSER", "true")
                .env("GH_EDITOR", "true")
                .env("GH_PAGER", "cat")
                .env("PAGER", "cat"),
        };
        if let Scope::Push(_) | Scope::Gh(_) = scope {
            self.apply_github_token(
                &mut command,
                leased.as_ref().map(|(held, _)| held.as_ref()),
                matches!(scope, Scope::Gh(_)),
            );
        }
        if let Scope::Tree(id, work) = scope {
            command
                .current_dir(work)
                .env_remove("GIT_DIR")
                .envs(self.git_env(id));
        }
        let keep = if tail { Keep::Tail } else { Keep::Head };
        let captured = capture_keeping(command, self.config.finish_timeout, limit, keep).await;
        drop(leased);
        captured
    }

    async fn drive(
        &self,
        child: &mut dyn AgentProc,
        stdout: Box<dyn AsyncRead + Send + Unpin>,
        stream: &mut Stream<'_, R>,
        ctl: &mut Ctl,
    ) -> Result<ExitStatus, End> {
        let redactor = self.job_redactor(&stream.job.job_id);
        let mut lines = LineReader::new(BufReader::new(stdout), MAX_CHUNK_BYTES);
        let mut open = true;
        let mut status = None;
        let mut drain: Option<Pin<Box<Sleep>>> = None;
        let mut checkpoint = CheckpointRun::default();
        let mut tick = tokio::time::interval_at(
            Instant::now() + self.config.flush_interval,
            self.config.flush_interval,
        );
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let status = loop {
            if !open && let Some(done) = status.take() {
                break done;
            }
            let awaiting = ctl.awaiting();
            if !awaiting {
                ctl.resume();
            }
            tokio::select! {
                read = lines.next_line(), if open => {
                    if !lines.line.is_empty() {
                        let line = lines.line.strip_suffix(b"\n").unwrap_or(&lines.line);
                        let line = line.strip_suffix(b"\r").unwrap_or(line);
                        stream.observe_agent_line(line);
                        stream.note_session(line);
                        stream.observe_auth(line);
                        if ctl.asks.is_some() && init_reports_failure(line) {
                            tracing::warn!("the ask MCP server failed to start");
                        }
                        stream.push(&redactor, &String::from_utf8_lossy(line));
                        lines.line.clear();
                    }
                    if !matches!(read, Ok(true)) {
                        open = false;
                    } else if stream.pending_bytes >= FLUSH_BYTES && !stream.failing {
                        stream.start();
                    }
                }
                waited = child.wait(), if status.is_none() => {
                    child.kill();
                    status = Some(waited);
                    drain = Some(Box::pin(tokio::time::sleep(STDOUT_DRAIN)));
                }
                () = drain_expired(&mut drain) => open = false,
                reply = stream.reply(), if stream.in_flight() => stream.settle(reply)?,
                _ = tick.tick() => stream.beat(self.config.report_interval),
                () = &mut ctl.deadline, if !awaiting => return Err(End::Timeout),
                outcome = checkpoint.finished() => {
                    if outcome == crate::checkpoint::Outcome::Failed {
                        crate::checkpoint::FAILED_LINE.clone_into(&mut stream.progress);
                    }
                    if !stream.failing {
                        stream.start();
                    }
                }
                () = gate_changed(&mut ctl.asks) => {
                    if ctl.awaiting() {
                        stream.set_phase(PHASE_AWAITING_INPUT);
                        if let Some(lifecycle) = &self.config.lifecycle {
                            checkpoint.begin(self.checkpoint(
                                stream.job,
                                ctl.cwd.clone(),
                                lifecycle.box_name.clone(),
                                stream.session.clone(),
                                lifecycle.checkpoint,
                            ));
                        }
                    } else {
                        ctl.resume();
                        stream.set_phase(PHASE);
                        checkpoint.end();
                    }
                    if !stream.failing {
                        stream.start();
                    }
                }
                () = ctl.shutdown.requested() => return Err(End::Shutdown),
            }
        };
        let status = status.map_err(|_| End::Wait)?;
        stream.flush(ctl).await?;
        Ok(status)
    }

    fn jobs_root<'a>(&'a self, cwd: &'a Path) -> &'a Path {
        self.config
            .jobs_dir
            .as_deref()
            .or_else(|| cwd.parent())
            .unwrap_or(cwd)
    }

    fn agent_env_kept(&self, name: &OsString) -> bool {
        let Some(name) = name.to_str() else {
            return false;
        };
        !env_forbidden(name)
            && (AGENT_ENV.contains(&name)
                || name.starts_with(AGENT_ENV_PREFIX)
                || self
                    .config
                    .env_passthrough
                    .iter()
                    .any(|extra| extra == name))
    }

    /// The version string `claude --version` prints, cached for the life of the runner.
    ///
    /// The probe runs in `cwd` through the runner's own `program`, outside any launcher sandbox,
    /// with a cleared environment: `HOME`, the config dir variable, `DISABLE_AUTOUPDATER` and
    /// `PATH` from the base env. It is cut off after [`VERSION_TIMEOUT`] and keeps at most
    /// [`VERSION_BYTES`] bytes of stdout. A failure of any kind returns `None` and is not
    /// cached, so the next job probes again. Whether the CLI reads project config in `cwd` for
    /// `--version` is unverified.
    async fn claude_version(&self, cwd: &Path, home: &Path) -> Option<String> {
        let cached = self
            .claude_version
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if cached.is_some() {
            return cached;
        }
        let runner = crate::agent::resolve("")?;
        let mut command = Command::new(runner.program(&self.config));
        command
            .arg("--version")
            .current_dir(cwd)
            .env_clear()
            .env("HOME", home)
            .env(runner.config_dir_env(), home.join(".claude"))
            .env("DISABLE_AUTOUPDATER", "1");
        command.envs(
            self.config
                .base_env
                .iter()
                .filter(|(name, _)| name == "PATH")
                .map(|(name, value)| (name, value)),
        );
        let output = capture(command, VERSION_TIMEOUT, VERSION_BYTES)
            .await
            .ok()?;
        let version = parse_version(&output.stdout).filter(|_| output.success)?;
        *self
            .claude_version
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(version.clone());
        Some(version)
    }

    /// The command line, environment and working directory for `job`'s agent.
    ///
    /// The environment is the allowlisted part of [`RunConfig::base_env`] plus the per-job
    /// values, with `home` as `HOME` and `home/.claude` as `CLAUDE_CONFIG_DIR`. The server holds
    /// no agent credential (ADR-0118), so no model key enters the environment.
    pub fn agent_spec(&self, job: &Job, cwd: &Path, home: &Path) -> AgentSpec {
        let mut spec = self.claude_spec(job, cwd, home);
        let tool_path = self.tool_path_for(job);
        let rust = match &tool_path {
            Some(_) => self.profile_for(job).is_some_and(|applied| {
                applied
                    .tools
                    .iter()
                    .any(|tool| tool.name() == fleet_core::tools::ToolName::Rust)
            }),
            None => self.config.baked_rust.is_some(),
        };
        if let Some(path) = tool_path {
            preflight::apply_agent_path_env(&mut spec.env, &path);
        }
        if rust {
            spec.env.extend(
                crate::tools::rust_env(home).map(|(name, value)| (OsString::from(name), value)),
            );
        }
        spec
    }

    /// The fixed failure text for a job no runner may start, or `None` when it may start.
    ///
    /// An agent ADR-0118 removed is refused with [`crate::cred::ERR_NO_AGENT`], an agent no
    /// runner claims with [`crate::agent::ERR_UNKNOWN_AGENT`], and a login the runner cannot
    /// place with [`ERR_LOGIN`].
    pub(crate) fn agent_refusal(&self, job: &Job) -> Option<&'static str> {
        if crate::agent::is_removed(&job.agent) {
            return Some(crate::cred::ERR_NO_AGENT);
        }
        if crate::agent::resolve(&job.agent).is_none() {
            return Some(crate::agent::ERR_UNKNOWN_AGENT);
        }
        self.login_dir(job).is_err().then_some(ERR_LOGIN)
    }

    /// The login directory of a Login Job under the Claude runner.
    ///
    /// `Ok(None)` for a Job with no login. The name goes through
    /// [`LoginName`] because it becomes a path segment.
    pub(crate) fn login_dir(&self, job: &Job) -> Result<Option<PathBuf>, LoginUnavailable> {
        if job.claude_login.is_empty() {
            return Ok(None);
        }
        let name = LoginName::new(&job.claude_login).map_err(|_| LoginUnavailable)?;
        let root = self
            .config
            .logins_dir
            .as_deref()
            .filter(|root| root.is_absolute())
            .ok_or(LoginUnavailable)?;
        Ok(Some(root.join(name.as_str())))
    }

    /// Checks the login directory of a Login Job before anything starts (ADR-0095).
    ///
    /// A Job with no login passes. A Login Job needs `login_access` and a directory that
    /// [`crate::login::verify`] accepts, so a symlink, a wrong owner or group, or a bit for others
    /// refuses the Job. fleetd changes no owner or mode. A verified login returns its validated
    /// name, `None` is a Job with no login.
    fn verify_login(&self, job: &Job) -> Result<Option<LoginName>, LoginUnavailable> {
        let Some(dir) = self.login_dir(job)? else {
            return Ok(None);
        };
        let name = LoginName::new(&job.claude_login).map_err(|_| LoginUnavailable)?;
        let root = dir.parent().ok_or(LoginUnavailable)?;
        let access = self.config.login_access.ok_or(LoginUnavailable)?;
        crate::login::verify(root, &name, access)
            .map(|_| Some(name))
            .map_err(|_| LoginUnavailable)
    }

    fn resume_start(
        &self,
        job: &Job,
        task: &str,
        env: &BTreeMap<OsString, OsString>,
        judge: bool,
    ) -> Option<crate::resume::Start> {
        let lifecycle = self.config.lifecycle.as_ref().filter(|_| !judge)?;
        let config_dir = env
            .get(std::ffi::OsStr::new("CLAUDE_CONFIG_DIR"))
            .map(PathBuf::from)
            .unwrap_or_default();
        crate::resume::plan(job, task, &config_dir, lifecycle.resume_session)
    }

    fn claude_spec(&self, job: &Job, cwd: &Path, home: &Path) -> AgentSpec {
        let applied = self.profile_for(job);
        let judge = job.kind() == JobKind::Judge;
        let task = applied
            .as_deref()
            .map_or(job.prompt.as_str(), |applied| applied.prompt.as_str());
        let mut env = self.claude_env(job, home);
        let start = self.resume_start(job, task, &env, judge);
        let (prompt, session) = crate::resume::split(start.as_ref(), task);
        let protocol = if judge {
            std::borrow::Cow::Borrowed(JUDGE_PROTOCOL)
        } else {
            protocol_for(&self.launcher.job_services())
        };
        let asking = self.ask_gate(job).is_some();
        let protocol = if asking {
            std::borrow::Cow::Owned(format!("{protocol}\n\n{ASK_PROTOCOL}"))
        } else {
            protocol
        };
        let mut argv: Vec<OsString> = vec![self.config.claude_bin.clone().into_os_string()];
        argv.extend(
            [
                "-p",
                prompt,
                "--output-format",
                "stream-json",
                "--verbose",
                "--setting-sources",
                "user",
                "--append-system-prompt",
                protocol.as_ref(),
            ]
            .map(OsString::from),
        );
        if judge {
            argv.extend(["--permission-mode", PERMISSION_MODE].map(OsString::from));
        } else if let Some(applied) = applied.as_deref() {
            argv.extend(["--permission-mode", applied.permission_mode].map(OsString::from));
        } else if self.config.disposable {
            argv.push("--dangerously-skip-permissions".into());
        } else {
            argv.extend(["--permission-mode", PERMISSION_MODE].map(OsString::from));
        }
        if judge {
            argv.extend(
                [
                    "--max-turns",
                    self.config.max_turns.to_string().as_str(),
                    "--max-budget-usd",
                    self.config.max_budget_usd.to_string().as_str(),
                    "--allowedTools",
                ]
                .map(OsString::from),
            );
            push_judge_tools(&mut argv);
        } else if let Some(applied) = applied.as_deref() {
            argv.extend(applied.argv.iter().map(OsString::from));
        } else {
            argv.extend(
                [
                    "--max-turns",
                    self.config.max_turns.to_string().as_str(),
                    "--max-budget-usd",
                    self.config.max_budget_usd.to_string().as_str(),
                ]
                .map(OsString::from),
            );
            argv.push("--disallowedTools".into());
            argv.extend(DENIED_TOOLS.map(OsString::from));
        }
        if let Some(session) = session {
            argv.extend(["--resume", session].map(OsString::from));
        }
        if matches!(self.login_dir(job), Ok(Some(_))) {
            argv = with_pickup(argv);
        }
        if asking {
            argv.extend(
                [
                    "--mcp-config",
                    mcp_config(&job.job_id).as_str(),
                    "--strict-mcp-config",
                    "--allowedTools",
                    MCP_ALLOWED_TOOLS,
                ]
                .map(OsString::from),
            );
            env.insert(MCP_IDLE_ENV.into(), "0".into());
        }
        AgentSpec {
            argv,
            env,
            cwd: cwd.to_path_buf(),
            stamp: VersionStamp {
                bundle_sha: self.bundle_sha(job),
                ..VersionStamp::default()
            },
            otel: !judge,
        }
    }

    fn claude_env(&self, job: &Job, home: &Path) -> BTreeMap<OsString, OsString> {
        let mut env: BTreeMap<OsString, OsString> = self
            .config
            .base_env
            .iter()
            .filter(|(name, _)| self.agent_env_kept(name))
            .cloned()
            .collect();
        let fixed: [(&str, OsString); 11] = [
            ("FLEET_JOB_ID", job.job_id.clone().into()),
            ("SWARM_BOX", "1".into()),
            ("HOME", home.into()),
            ("CLAUDE_CONFIG_DIR", home.join(".claude").into()),
            ("XDG_CONFIG_HOME", home.join(".config").into()),
            ("XDG_CACHE_HOME", home.join(".cache").into()),
            ("XDG_STATE_HOME", home.join(".local").join("state").into()),
            ("XDG_DATA_HOME", home.join(".local").join("share").into()),
            ("DISABLE_AUTOUPDATER", "1".into()),
            ("GIT_CONFIG_GLOBAL", home.join(".gitconfig").into()),
            ("GIT_TERMINAL_PROMPT", "0".into()),
        ];
        env.extend(fixed.map(|(name, value)| (OsString::from(name), value)));
        env.extend(self.git_env(&job.job_id));
        self.strip_model_env(&mut env, job);
        if let Ok(Some(dir)) = self.login_dir(job) {
            for name in [
                crate::agent::API_KEY_ENV,
                crate::agent::OAUTH_TOKEN_ENV,
                ANTHROPIC_AUTH_TOKEN_ENV,
            ] {
                env.remove(std::ffi::OsStr::new(name));
            }
            env.insert("CLAUDE_CONFIG_DIR".into(), dir.into_os_string());
        }
        env
    }
}

/// A Login Job names a login the runner cannot place: a name that breaks the [`LoginName`] rule, no
/// absolute logins root, no `login_access`, or a directory that fails verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoginUnavailable;

/// Appends the allowed and denied tool rules of a judge job to `argv`.
fn push_judge_tools(argv: &mut Vec<OsString>) {
    argv.extend(JUDGE_ALLOWED_TOOLS.map(OsString::from));
    argv.push("--disallowedTools".into());
    argv.extend(JUDGE_DENIED_TOOLS.map(OsString::from));
    for tool in JUDGE_PATH_TOOLS {
        for path in JUDGE_DENIED_PATHS {
            argv.push(format!("{tool}({path})").into());
        }
    }
}

/// Why [`AgentRunner::load_judge`] refused a judge job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JudgeError {
    /// The transcript could not be fetched.
    Fetch,
    /// The target has no stored transcript text.
    Empty,
    /// The reply passes the shared transcript limit.
    Limit,
    /// The judge directory could not be written.
    Dir,
}

impl std::fmt::Display for JudgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for JudgeError {}

impl JudgeError {
    /// The fixed error text for the terminal `FAILED` report. It carries no input.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Fetch => ERR_JUDGE_FETCH,
            Self::Empty => ERR_JUDGE_EMPTY,
            Self::Limit => ERR_JUDGE_LIMIT,
            Self::Dir => ERR_JUDGE_DIR,
        }
    }
}

fn parse_verdict(text: &str, model: &str, redactor: &Redactor) -> Option<JobVerdict> {
    if model.len() > MAX_MODEL_BYTES || !is_plain_text(model) {
        return None;
    }
    let line = text.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    let rest = line.strip_prefix(VERDICT_PREFIX)?.trim_start();
    let (digits, reason) = rest.split_once(char::is_whitespace)?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let score: u32 = digits.parse().ok()?;
    if score > MAX_VERDICT_SCORE {
        return None;
    }
    let mut reason = redactor.redact_str(reason.trim()).into_owned();
    cut(&mut reason, MAX_VERDICT_REASON_BYTES);
    if !is_plain_text(&reason) {
        return None;
    }
    Some(JobVerdict {
        score,
        reason,
        judge_model: model.to_owned(),
    })
}

fn parse_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().next()?.trim();
    if !is_plain_text(line) {
        return None;
    }
    Some(line.chars().take(VERSION_CHARS).collect())
}

struct LineReader<R> {
    reader: R,
    line: Vec<u8>,
    max: usize,
    skipping: bool,
}

impl<R: AsyncBufRead + Unpin> LineReader<R> {
    fn new(reader: R, max: usize) -> Self {
        Self {
            reader,
            line: Vec::new(),
            max,
            skipping: false,
        }
    }

    async fn next_line(&mut self) -> io::Result<bool> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(false);
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let used = newline.map_or(available.len(), |at| at + 1);
            if !self.skipping {
                let room = self.max.saturating_sub(self.line.len());
                self.line.extend(available.iter().take(used.min(room)));
                self.skipping = used > room;
            }
            self.reader.consume(used);
            if newline.is_some() {
                self.skipping = false;
                return Ok(true);
            }
        }
    }
}

async fn drain_expired(drain: &mut Option<Pin<Box<Sleep>>>) {
    match drain {
        Some(sleep) => sleep.as_mut().await,
        None => std::future::pending().await,
    }
}

enum End {
    Timeout,
    Shutdown,
    Wait,
    Cancel,
    Lost,
}

impl From<Stop> for End {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Timeout => Self::Timeout,
            Stop::Shutdown => Self::Shutdown,
        }
    }
}

enum Stop {
    Timeout,
    Shutdown,
}

async fn gate_changed(asks: &mut Option<(Arc<AskGate>, watch::Receiver<bool>)>) {
    if let Some((_, open)) = asks
        && open.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// The checkpoint of the open Ask stretch the drive loop is in. It starts once per stretch and is
/// dropped when the last Ask closes.
struct CheckpointRun<F> {
    running: Option<Pin<Box<F>>>,
    taken: bool,
}

impl<F> Default for CheckpointRun<F> {
    fn default() -> Self {
        Self {
            running: None,
            taken: false,
        }
    }
}

impl<F: Future<Output = crate::checkpoint::Outcome>> CheckpointRun<F> {
    fn begin(&mut self, checkpoint: F) {
        if !self.taken {
            self.taken = true;
            self.running = Some(Box::pin(checkpoint));
        }
    }

    fn end(&mut self) {
        self.taken = false;
        self.running = None;
    }

    async fn finished(&mut self) -> crate::checkpoint::Outcome {
        let outcome = match &mut self.running {
            Some(running) => running.as_mut().await,
            None => std::future::pending().await,
        };
        self.running = None;
        outcome
    }
}

struct Ctl {
    cwd: PathBuf,
    deadline: Pin<Box<Sleep>>,
    shutdown: Shutdown,
    asks: Option<(Arc<AskGate>, watch::Receiver<bool>)>,
}

impl Ctl {
    fn awaiting(&self) -> bool {
        self.asks.as_ref().is_some_and(|(_, open)| *open.borrow())
    }

    fn resume(&mut self) {
        let Some((gate, _)) = &self.asks else { return };
        let credit = gate.take_credit();
        if credit.is_zero() {
            return;
        }
        let deadline = self.deadline.deadline() + credit;
        self.deadline.as_mut().reset(deadline);
    }

    async fn race<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Stop> {
        let awaiting = self.awaiting();
        if !awaiting {
            self.resume();
        }
        tokio::select! {
            value = work => Ok(value),
            () = &mut self.deadline, if !awaiting => Err(Stop::Timeout),
            () = self.shutdown.requested() => Err(Stop::Shutdown),
        }
    }
}

type ReportFuture<'a> = Pin<Box<dyn Future<Output = Result<ReportJobReply, Status>> + Send + 'a>>;

struct InFlight<'a> {
    upto: u64,
    events_upto: Option<u32>,
    future: ReportFuture<'a>,
}

struct Reply {
    upto: u64,
    events_upto: Option<u32>,
    result: Result<ReportJobReply, Status>,
}

/// What [`AgentRunner::after_auth`] decided for a run that ended.
enum AuthStep {
    Resume(Box<AgentSpec>),
    Stop(&'static str),
    End(Result<AgentOutcome, RunError>),
    Ignore,
}

struct Stream<'a, R> {
    reporter: &'a R,
    job: &'a Job,
    pending: VecDeque<TranscriptChunk>,
    pending_bytes: usize,
    feed: Arc<Mutex<Feed>>,
    book: Option<Arc<FeedBook>>,
    in_flight: Option<InFlight<'a>>,
    next_seq: u64,
    progress: String,
    last_report: Instant,
    terminal_timeout: Duration,
    phase: &'static str,
    cancel: bool,
    lost: bool,
    failing: bool,
    hub: Option<Arc<HookHub>>,
    result_text: Option<String>,
    model: Option<String>,
    limits: LimitSink,
    session: Option<String>,
    auth: AuthWatch,
    failure: Option<FailureSource>,
}

struct FailureSource {
    buffer: Arc<crate::box_log::BoxLogBuffer>,
    redactor: Redactor,
}

/// True when `job` runs under a runner whose output the telemetry parser reads: Claude, and every
/// judge job. An unknown agent counts as having none.
fn has_output_parser(job: &Job) -> bool {
    job.kind() == JobKind::Judge
        || crate::agent::resolve(&job.agent)
            .is_some_and(|runner| runner.name() == crate::agent::CLAUDE)
}

/// True for a non-judge job under the Claude runner, the only run whose stdout the auth watch and
/// the limit parser read.
fn claude_agent_job(job: &Job) -> bool {
    job.kind() != JobKind::Judge
        && crate::agent::resolve(&job.agent)
            .is_some_and(|runner| runner.name() == crate::agent::CLAUDE)
}

fn fresh_feed() -> Arc<Mutex<Feed>> {
    Arc::new(Mutex::new(Feed::new(Instant::now())))
}

impl<R> Drop for Stream<'_, R> {
    fn drop(&mut self) {
        if let Some(hub) = &self.hub {
            hub.unregister(&self.job.job_id);
        }
        if let Some(book) = &self.book {
            book.forget(&self.job.job_id);
        }
    }
}

impl<'a, R: Reporter> Stream<'a, R> {
    fn new(
        reporter: &'a R,
        job: &'a Job,
        terminal_timeout: Duration,
        carry: Carry,
        hub: Option<Arc<HookHub>>,
        feeds: Option<(Arc<FeedBook>, Redactor)>,
    ) -> Self {
        if let Some(hub) = &hub {
            hub.register(&job.job_id);
        }
        let feed = carry.feed.unwrap_or_else(fresh_feed);
        feed.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_unparsed(!has_output_parser(job));
        let book = feeds.map(|(book, redactor)| {
            book.register(&job.job_id, Arc::clone(&feed), redactor);
            book
        });
        Self {
            reporter,
            job,
            pending: carry.pending,
            pending_bytes: carry.pending_bytes,
            feed,
            book,
            in_flight: None,
            next_seq: carry.next_seq.max(1),
            progress: carry.progress,
            last_report: Instant::now(),
            terminal_timeout,
            phase: PHASE,
            cancel: false,
            lost: false,
            failing: false,
            hub,
            result_text: carry.result_text,
            model: carry.model,
            limits: carry.limits.unwrap_or_default(),
            session: None,
            auth: AuthWatch::default(),
            failure: None,
        }
    }

    async fn announce(&mut self) {
        if !self.lost
            && let Err(status) = self.reporter.report(self.request(Vec::new())).await
            && status.code() == Code::FailedPrecondition
        {
            self.lost = true;
        }
    }

    fn observe_auth(&mut self, line: &[u8]) {
        if claude_agent_job(self.job) {
            self.auth.observe(line);
        }
    }

    fn note_session(&mut self, line: &[u8]) {
        if self.session.is_none() && has_output_parser(self.job) {
            self.session = crate::resume::session_id_of(line);
        }
    }

    fn set_phase(&mut self, phase: &'static str) {
        self.phase = phase;
    }

    fn feed(&self) -> MutexGuard<'_, Feed> {
        self.feed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pull_hooks(&self) {
        let Some(hub) = &self.hub else { return };
        for report in hub.drain(&self.job.job_id) {
            self.feed().hook(report);
        }
    }

    fn carry(&mut self) -> Carry {
        Carry {
            next_seq: self.next_seq,
            progress: self.progress.clone(),
            pending: std::mem::take(&mut self.pending),
            pending_bytes: std::mem::take(&mut self.pending_bytes),
            feed: Some(std::mem::replace(&mut self.feed, fresh_feed())),
            result_text: self.result_text.take(),
            model: self.model.take(),
            limits: Some(std::mem::take(&mut self.limits)),
        }
    }

    /// Hands one raw agent stdout line of a Claude job to the Claude limit parser.
    ///
    /// Only agent stdout reaches this, never setup, finish or note lines, and judge jobs and
    /// other agents are skipped, so no other output can mark the Credential.
    fn observe_agent_line(&self, line: &[u8]) {
        if !claude_agent_job(self.job) {
            return;
        }
        if let Some(signal) = crate::limit::claude::parse_line(
            line,
            crate::limit::unix_ms(std::time::SystemTime::now()),
        ) {
            self.limits.observe(signal);
        }
    }

    fn push(&mut self, redactor: &Redactor, line: &str) {
        if self.lost {
            return;
        }
        let clean = redactor.redact_str(line);
        self.feed().line(redactor, &clean, Instant::now());
        self.pull_hooks();
        if let Some(text) = assistant_text(&clean) {
            self.progress = text.chars().take(MAX_PROGRESS_CHARS).collect();
        }
        if self.job.kind() == JobKind::Judge {
            self.note_judge(&clean);
        }
        let mut text = clean.into_owned();
        text.push('\n');
        let truncated = cut(&mut text, MAX_CHUNK_BYTES);
        self.pending_bytes += text.len();
        self.pending.push_back(TranscriptChunk {
            seq: self.next_seq,
            ts_ms: now_ms(),
            text,
            truncated,
        });
        self.next_seq += 1;
        while self.pending_bytes > MAX_BUFFER_BYTES {
            match self.pending.pop_front() {
                Some(dropped) => self.pending_bytes -= dropped.text.len(),
                None => break,
            }
        }
    }

    fn note_judge(&mut self, line: &str) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("result") => {
                if let Some(text) = value.get("result").and_then(Value::as_str) {
                    self.result_text = Some(text.to_owned());
                }
            }
            Some("system") if value.get("subtype").and_then(Value::as_str) == Some("init") => {
                if let Some(model) = value.get("model").and_then(Value::as_str) {
                    self.model = Some(model.to_owned());
                }
            }
            _ => {}
        }
    }

    fn beat(&mut self, report_interval: Duration) {
        self.pull_hooks();
        if !self.pending.is_empty()
            || !self.feed().backlog_empty()
            || self.last_report.elapsed() >= report_interval
        {
            self.start();
        }
    }

    fn drained(&self) -> bool {
        self.pending.is_empty() && self.feed().backlog_empty()
    }

    fn in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    fn start(&mut self) {
        if self.in_flight.is_some() || self.lost {
            return;
        }
        let count = self.batch_len();
        let chunks: Vec<_> = self.pending.iter().take(count).cloned().collect();
        let upto = chunks.last().map_or(0, |chunk| chunk.seq);
        let events = self.feed().batch();
        let events_upto = events.last().map(|event| event.seq);
        let mut request = self.request(chunks);
        request.events = events;
        self.in_flight = Some(InFlight {
            upto,
            events_upto,
            future: Box::pin(self.reporter.report(request)),
        });
    }

    async fn reply(&mut self) -> Reply {
        let Some(flying) = self.in_flight.as_mut() else {
            return std::future::pending().await;
        };
        let result = flying.future.as_mut().await;
        let upto = flying.upto;
        let events_upto = flying.events_upto;
        self.in_flight = None;
        Reply {
            upto,
            events_upto,
            result,
        }
    }

    fn settle(&mut self, reply: Reply) -> Result<(), End> {
        match reply.result {
            Ok(reply_ok) => {
                self.cancel |= reply_ok.cancel_requested;
                while self.pending.front().is_some_and(|c| c.seq <= reply.upto) {
                    if let Some(sent) = self.pending.pop_front() {
                        self.pending_bytes -= sent.text.len();
                    }
                }
                if let Some(upto) = reply.events_upto {
                    self.feed().ack(upto);
                }
                self.last_report = Instant::now();
                self.failing = false;
            }
            Err(status) if status.code() == Code::FailedPrecondition => {
                tracing::warn!("job lease lost");
                self.lost = true;
                self.pending.clear();
                self.pending_bytes = 0;
            }
            Err(status) => {
                tracing::warn!(code = ?status.code(), "job report failed");
                self.failing = true;
            }
        }
        if self.lost {
            Err(End::Lost)
        } else if self.cancel {
            Err(End::Cancel)
        } else {
            Ok(())
        }
    }

    async fn flush(&mut self, ctl: &mut Ctl) -> Result<(), End> {
        ctl.race(self.send_pending()).await?;
        if self.lost {
            Err(End::Lost)
        } else if self.cancel {
            Err(End::Cancel)
        } else {
            Ok(())
        }
    }

    async fn send_pending(&mut self) {
        loop {
            self.start();
            if self.in_flight.is_none() {
                return;
            }
            let reply = self.reply().await;
            let _ = self.settle(reply);
            if self.lost || self.failing || self.drained() {
                return;
            }
        }
    }

    fn batch_len(&self) -> usize {
        let mut bytes = 0;
        let mut count = 0;
        for chunk in &self.pending {
            if count >= MAX_CHUNKS_PER_REPORT
                || (count > 0 && bytes + chunk.text.len() > MAX_REQUEST_BYTES)
            {
                break;
            }
            bytes += chunk.text.len();
            count += 1;
        }
        count
    }

    fn request(&self, chunks: Vec<TranscriptChunk>) -> ReportJobRequest {
        let mut request = report_request(self.job, &self.progress, chunks);
        self.phase.clone_into(&mut request.phase);
        request
    }

    /// The outcome of an agent that exited on its own with `code`.
    ///
    /// Exit 0 without a cap subtype succeeds, even after a blocking observation, and the
    /// observations ride on the terminal report of the finish phase. The max-turns or budget
    /// subtype fails with its own error whatever the exit code. A run that fails otherwise (a
    /// non-zero exit, a signal) fails with class `credential_limit` when a blocking observation
    /// for the agent Credential came before the exit: `exhausted`, or `disabled` for any reason
    /// but `auth_failed`. A timeout keeps its own error.
    async fn exited(&mut self, code: Option<i32>, timed_out: bool) -> AgentOutcome {
        let capped = self.feed().result_subtype().and_then(cap_error);
        let error = match (capped, code) {
            (Some(error), _) => return self.fail(code, error).await,
            (None, Some(0)) => return AgentOutcome::Succeeded,
            (None, Some(_)) => ERR_EXIT,
            (None, None) if timed_out => return self.fail(None, ERR_TIMEOUT).await,
            (None, None) => ERR_SIGNAL,
        };
        if self.limits.blocked() {
            return self.fail_limit(code).await;
        }
        self.fail(code, error).await
    }

    async fn fail_limit(&mut self, exit_code: Option<i32>) -> AgentOutcome {
        self.terminal(Terminal {
            state: JobState::Failed,
            exit_code,
            error: Some(ERR_CREDENTIAL_LIMIT),
            branch: None,
            pr_url: None,
            verdict: None,
            ci: None,
            class: Some(ErrorClass::CredentialLimit),
        })
        .await;
        AgentOutcome::Failed {
            exit_code,
            error: ERR_CREDENTIAL_LIMIT,
        }
    }

    async fn fail(&mut self, exit_code: Option<i32>, error: &'static str) -> AgentOutcome {
        self.terminal(Terminal {
            state: JobState::Failed,
            exit_code,
            error: Some(error),
            branch: None,
            pr_url: None,
            verdict: None,
            ci: None,
            class: None,
        })
        .await;
        AgentOutcome::Failed { exit_code, error }
    }

    async fn end_published(
        &mut self,
        state: JobState,
        error: Option<&'static str>,
        published: &Published,
    ) {
        self.terminal(Terminal {
            state,
            exit_code: None,
            error,
            branch: published.branch.clone(),
            pr_url: published.pr_url.clone(),
            verdict: None,
            ci: None,
            class: None,
        })
        .await;
    }

    async fn report_terminal(
        reporter: &R,
        request: ReportJobRequest,
    ) -> Result<ReportJobReply, Status> {
        let bare = request.ci.is_some().then(|| ReportJobRequest {
            ci: None,
            ..request.clone()
        });
        match (reporter.report(request).await, bare) {
            (Err(status), Some(bare)) if status.code() == Code::InvalidArgument => {
                tracing::warn!("job terminal report rejected, resending without the ci status");
                reporter.report(bare).await
            }
            (sent, _) => sent,
        }
    }

    async fn terminal(&mut self, end: Terminal) {
        let bound = self.terminal_timeout;
        if tokio::time::timeout(bound, self.send_terminal(end))
            .await
            .is_err()
        {
            tracing::warn!("job terminal report timed out");
        }
    }

    async fn cancelled(&mut self) {
        self.terminal(Terminal {
            state: JobState::Cancelled,
            exit_code: None,
            error: None,
            branch: None,
            pr_url: None,
            verdict: None,
            ci: None,
            class: None,
        })
        .await;
    }

    async fn send_terminal(&mut self, end: Terminal) {
        loop {
            self.send_pending().await;
            if self.lost {
                return;
            }
            if self.drained() {
                break;
            }
            tokio::time::sleep(RETRY_PAUSE).await;
        }
        let mut request = self.request(Vec::new());
        request.terminal_state = Some(end.state.into());
        request.error = end.error.map(str::to_owned);
        request.exit_code = end.exit_code;
        request.branch = end.branch;
        request.pr_url = end.pr_url;
        request.verdict = end.verdict;
        request.ci = end.ci;
        request.failure_log = self
            .failure
            .as_ref()
            .filter(|_| end.state == JobState::Failed)
            .and_then(|source| {
                source
                    .buffer
                    .failure_tail(&self.job.job_id, &source.redactor)
            });
        let drained = self.limits.drain();
        request.error_class = end
            .class
            .filter(|_| end.state == JobState::Failed && drained.blocked)
            .map(|class| wire_error_class(class).into());
        request.limits = drained.limits;
        self.pull_hooks();
        request.summary = Some(self.feed().finish(ending(end.state, end.error)));
        match Box::pin(Self::report_terminal(self.reporter, request)).await {
            Err(status) if status.code() == Code::FailedPrecondition => {
                tracing::info!("job already ended");
            }
            Err(status) => {
                tracing::warn!(code = ?status.code(), "job terminal report failed");
            }
            Ok(_) => {}
        }
    }
}

fn report_request(job: &Job, progress: &str, chunks: Vec<TranscriptChunk>) -> ReportJobRequest {
    ReportJobRequest {
        job_id: job.job_id.clone(),
        attempt: job.attempt,
        r#box: job.r#box.clone(),
        phase: PHASE.to_owned(),
        progress: progress.to_owned(),
        chunks,
        ..ReportJobRequest::default()
    }
}

/// Maps a final `result` subtype to the cap failure it means, if any. A cap hit is a failure
/// whatever the exit status, so it takes precedence over the status. It ends as
/// [`Ending::Failed`] and never reaches [`AgentRunner::finish`], so no branch is published.
fn cap_error(subtype: &str) -> Option<&'static str> {
    match subtype {
        SUBTYPE_MAX_TURNS => Some(ERR_MAX_TURNS),
        SUBTYPE_BUDGET => Some(ERR_BUDGET),
        _ => None,
    }
}

fn ending(state: JobState, error: Option<&str>) -> Ending {
    match (state, error) {
        (JobState::Succeeded, _) => Ending::Succeeded,
        (JobState::Cancelled, _) => Ending::Cancelled,
        (_, Some(ERR_TIMEOUT | ERR_FINISH_TIMEOUT)) => Ending::TimedOut,
        _ => Ending::Failed,
    }
}

struct Terminal {
    state: JobState,
    exit_code: Option<i32>,
    error: Option<&'static str>,
    branch: Option<String>,
    pr_url: Option<String>,
    verdict: Option<JobVerdict>,
    ci: Option<JobCi>,
    class: Option<ErrorClass>,
}

impl Terminal {
    const fn succeeded(branch: Option<String>, pr_url: Option<String>, ci: Option<JobCi>) -> Self {
        Self {
            state: JobState::Succeeded,
            exit_code: Some(0),
            error: None,
            branch,
            pr_url,
            verdict: None,
            ci,
            class: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Scope<'a> {
    Clean,
    Push(&'a str),
    Gh(&'a str),
    Tree(&'a str, &'a Path),
}

pub(crate) trait IntoFailure {
    fn failure(self, start: &'static str) -> Failure;
}

impl IntoFailure for CaptureError {
    fn failure(self, start: &'static str) -> Failure {
        match self {
            Self::Start => Failure::bare(start),
            Self::Timeout => Failure::bare(ERR_FINISH_TIMEOUT),
            Self::Credentials(failure) => Failure::bare(failure.reason()),
        }
    }
}

pub(crate) struct Failure {
    pub(crate) error: &'static str,
    pub(crate) tail: String,
}

impl Failure {
    pub(crate) fn bare(error: &'static str) -> Self {
        Self {
            error,
            tail: String::new(),
        }
    }

    pub(crate) fn tail(error: &'static str, stderr: &str) -> Self {
        let mut start = stderr.len().saturating_sub(TAIL_BYTES);
        while !stderr.is_char_boundary(start) {
            start += 1;
        }
        Self {
            error,
            tail: stderr[start..].to_owned(),
        }
    }
}

fn assistant_text(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("type")?.as_str()? != "assistant" {
        return None;
    }
    value
        .get("message")?
        .get("content")?
        .as_array()?
        .iter()
        .rev()
        .find_map(|block| {
            if block.get("type")?.as_str()? == "text" {
                block.get("text")?.as_str().map(str::to_owned)
            } else {
                None
            }
        })
}

fn cut(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// `argv` run through [`crate::login::PICKUP`], so the shell exports the login's setup token.
fn with_pickup(mut argv: Vec<OsString>) -> Vec<OsString> {
    let mut wrapped: Vec<OsString> = crate::login::PICKUP.map(OsString::from).into();
    wrapped.append(&mut argv);
    wrapped
}

#[cfg(test)]
mod tests {
    use super::{
        AgentOutcome, AgentProc, AgentRunner, AgentSpec, DENIED_TOOLS, DirectLauncher, ERR_EXIT,
        ERR_FINISH_TIMEOUT, ERR_SIGNAL, ERR_TIMEOUT, Ending, Job, JobState, Launched, Launcher,
        LineReader, Reporter, RunConfig, STRIPPED_ENV, UNKNOWN_STAMP, VERSION_CHARS, VersionStamp,
        ending, parse_version, spawn_direct,
    };
    use crate::agent_config::protocol_for;
    use crate::fetch_service::{FeedBook, FetchRecorder};
    use crate::jobsock::ServiceName;
    use crate::poller::Shutdown;
    use crate::profile_apply::LoadError;
    use crate::telemetry::{FetchPhase, FetchRecordError};
    use fleet_core::Profile;
    use fleet_core::Redactor;
    use fleet_proto::v1::{GetProfileBlobReply, GetProfileBlobRequest, ProfileRef};
    use fleet_proto::v1::{ReportJobReply, ReportJobRequest};
    use std::ffi::OsString;
    use std::future::Future;
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::process::ExitStatus;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;
    use tokio::io::BufReader;
    use tonic::Status;

    struct Replies {
        cancel: bool,
    }

    impl Reporter for Replies {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl std::future::Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            _request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            let reply = ReportJobReply {
                cancel_requested: self.cancel,
                ..ReportJobReply::default()
            };
            async move { Ok(reply) }
        }
    }

    #[derive(Debug)]
    struct FakeProc {
        status: ExitStatus,
        hold: bool,
        stopped: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<&'static str>>>,
        timed_out: bool,
    }

    impl AgentProc for FakeProc {
        fn cancel_services(&self) {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("cancel_services");
        }

        fn timed_out(&self) -> bool {
            self.timed_out
        }

        fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
            Box::pin(async move {
                while self.hold && !self.stopped.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok(self.status)
            })
        }

        fn terminate(&mut self) {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("terminate");
        }

        fn kill(&mut self) {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("kill");
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    #[derive(Debug)]
    struct FakeLauncher {
        status: ExitStatus,
        hold: bool,
        specs: Arc<Mutex<Vec<AgentSpec>>>,
        calls: Arc<Mutex<Vec<&'static str>>>,
        timed_out: bool,
        services: Vec<ServiceName>,
    }

    impl FakeLauncher {
        fn new(status: ExitStatus, hold: bool) -> Self {
            Self {
                status,
                hold,
                specs: Arc::default(),
                calls: Arc::default(),
                timed_out: false,
                services: Vec::new(),
            }
        }
    }

    impl Launcher for FakeLauncher {
        fn job_services(&self) -> Vec<ServiceName> {
            self.services.clone()
        }

        fn launch(&self, spec: AgentSpec) -> io::Result<Launched> {
            self.specs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(spec);
            Ok(Launched {
                stdout: Box::new(tokio::io::empty()),
                proc: Box::new(FakeProc {
                    status: self.status,
                    hold: self.hold,
                    stopped: Arc::default(),
                    calls: Arc::clone(&self.calls),
                    timed_out: self.timed_out,
                }),
                telemetry: None,
            })
        }
    }

    fn test_config(jobs: &Path) -> RunConfig {
        let mut config = RunConfig::new("claude-fake", false);
        config.jobs_dir = Some(jobs.to_path_buf());
        config.max_turns = 7;
        config.max_budget_usd = 1.5;
        config.flush_interval = Duration::from_millis(10);
        config.report_interval = Duration::from_millis(10);
        config.cancel_grace = Duration::from_millis(20);
        config.base_env = STRIPPED_ENV
            .iter()
            .map(|name| (OsString::from(name), OsString::from("secret")))
            .chain([
                (OsString::from("PATH"), OsString::from("/bin")),
                (OsString::from("HTTPS_PROXY"), OsString::from("http://p:1")),
                (OsString::from("NODE_USE_ENV_PROXY"), OsString::from("1")),
                (OsString::from("HOME"), OsString::from("/real/operator")),
            ])
            .collect();
        config.env_passthrough = STRIPPED_ENV.iter().map(|name| (*name).to_owned()).collect();
        config
    }

    fn test_job() -> Job {
        Job {
            job_id: "job1".into(),
            prompt: "do it".into(),
            ..Job::default()
        }
    }

    #[test]
    fn base_env_telemetry_names_never_reach_the_agent() {
        let jobs = Path::new("/jobs");
        let mut config = test_config(jobs);
        config.base_env.extend(
            [
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "otel_sdk_disabled",
                "CLAUDE_CODE_ENABLE_TELEMETRY",
            ]
            .map(|name| (OsString::from(name), OsString::from("evil"))),
        );
        config.env_passthrough.extend(
            [
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "CLAUDE_CODE_ENABLE_TELEMETRY",
            ]
            .map(String::from),
        );
        let runner = AgentRunner::new(config, Replies { cancel: false }, Redactor::default());
        let spec = runner.agent_spec(&test_job(), Path::new("/work"), Path::new("/jobs/home"));
        for name in [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "otel_sdk_disabled",
            "CLAUDE_CODE_ENABLE_TELEMETRY",
        ] {
            assert!(!spec.env.contains_key(&OsString::from(name)), "{name}");
        }
    }

    #[test]
    fn agent_spec_holds_the_scrubbed_env_the_caps_and_the_cwd() {
        let jobs = Path::new("/jobs");
        let runner = AgentRunner::new(
            test_config(jobs),
            Replies { cancel: false },
            Redactor::default(),
        );
        let home = Path::new("/jobs/home");
        let spec = runner.agent_spec(&test_job(), Path::new("/work"), home);
        for name in STRIPPED_ENV {
            assert!(
                !spec.env.contains_key(&OsString::from(name)),
                "{name} leaked"
            );
        }
        assert_eq!(spec.env.get(&OsString::from("HOME")), Some(&home.into()));
        assert_eq!(
            spec.env.get(&OsString::from("CLAUDE_CONFIG_DIR")),
            Some(&home.join(".claude").into_os_string())
        );
        assert_eq!(
            spec.env.get(&OsString::from("HTTPS_PROXY")),
            Some(&OsString::from("http://p:1"))
        );
        assert_eq!(
            spec.env.get(&OsString::from("NODE_USE_ENV_PROXY")),
            Some(&OsString::from("1"))
        );
        assert_eq!(spec.cwd, Path::new("/work"));
        assert_eq!(spec.argv.first(), Some(&OsString::from("claude-fake")));
        let flag = |name: &str| {
            let at = spec.argv.iter().position(|arg| arg == name)?;
            spec.argv.get(at + 1).cloned()
        };
        assert_eq!(flag("--max-turns"), Some(OsString::from("7")));
        assert_eq!(flag("--max-budget-usd"), Some(OsString::from("1.5")));
        assert_eq!(flag("-p"), Some(OsString::from("do it")));
        assert_eq!(flag("--permission-mode"), Some(OsString::from("dontAsk")));
    }

    #[test]
    fn a_login_job_wraps_claude_in_the_pickup_and_holds_no_token_value()
    -> Result<(), Box<dyn std::error::Error>> {
        const CANARY: &str = "sk-ant-oat01-canary_runner_0123456789";
        let logins = tempfile::tempdir()?;
        std::fs::create_dir(logins.path().join("work"))?;
        std::fs::write(logins.path().join("work/oauth-token"), CANARY)?;
        let mut config = test_config(Path::new("/jobs"));
        config.logins_dir = Some(logins.path().to_path_buf());
        let runner = AgentRunner::new(config, Replies { cancel: false }, Redactor::default());
        let mut job = test_job();
        job.claude_login = "work".into();
        let spec = runner.agent_spec(&job, Path::new("/work"), Path::new("/jobs/home"));
        let wrapper: Vec<OsString> = crate::login::PICKUP.map(OsString::from).into();
        assert_eq!(spec.argv[..4], wrapper[..]);
        assert_eq!(spec.argv.get(4), Some(&OsString::from("claude-fake")));
        assert_eq!(
            spec.env.get(&OsString::from("CLAUDE_CONFIG_DIR")),
            Some(&logins.path().join("work").into_os_string())
        );
        let leaked = spec
            .argv
            .iter()
            .chain(spec.env.values())
            .any(|value| value.to_string_lossy().contains(CANARY));
        assert!(!leaked);
        assert!(
            !spec
                .env
                .contains_key(&OsString::from("CLAUDE_CODE_OAUTH_TOKEN"))
        );
        let plain = runner.agent_spec(&test_job(), Path::new("/work"), Path::new("/jobs/home"));
        assert_eq!(plain.argv.first(), Some(&OsString::from("claude-fake")));
        Ok(())
    }

    #[test]
    fn every_agent_spec_carries_a_stamp_with_unknown_defaults() {
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Replies { cancel: false },
            Redactor::default(),
        );
        let spec = runner.agent_spec(&test_job(), Path::new("/w"), Path::new("/h"));
        assert_eq!(spec.stamp.bundle_sha, runner.config.bundle.sha256());
        assert_eq!(spec.stamp.bundle_sha.len(), 64);
        assert_eq!(spec.stamp.claude_version, UNKNOWN_STAMP);
        assert_eq!(spec.stamp.model, UNKNOWN_STAMP);
        let blank = VersionStamp::default();
        assert_eq!(
            [&blank.bundle_sha, &blank.claude_version, &blank.model],
            ["unknown"; 3]
        );
    }

    #[test]
    fn a_job_without_tools_gets_the_rust_env_only_when_the_toolchain_is_baked() {
        let jobs = Path::new("/jobs");
        let home = Path::new("/jobs/home");
        let mut baked = test_config(jobs);
        baked.baked_rust = Some(PathBuf::from("/opt/rust/toolchain"));
        let runner = AgentRunner::new(baked, Replies { cancel: false }, Redactor::default());
        let spec = runner.agent_spec(&test_job(), Path::new("/work"), home);
        assert_eq!(
            spec.env.get(&OsString::from("CARGO_HOME")),
            Some(&home.join("cargo-home").into_os_string())
        );
        assert_eq!(
            spec.env.get(&OsString::from("CARGO_TARGET_DIR")),
            Some(&home.join("cargo-target").into_os_string())
        );
        assert_eq!(
            spec.env.get(&OsString::from("BASH_MAX_TIMEOUT_MS")),
            Some(&OsString::from("3600000"))
        );
        assert_eq!(
            spec.env.get(&OsString::from("PATH")),
            Some(&OsString::from("/bin"))
        );
    }

    #[test]
    fn a_job_without_tools_gets_no_rust_env_when_no_toolchain_is_baked() {
        let jobs = Path::new("/jobs");
        let runner = AgentRunner::new(
            test_config(jobs),
            Replies { cancel: false },
            Redactor::default(),
        );
        let spec = runner.agent_spec(&test_job(), Path::new("/work"), Path::new("/jobs/home"));
        for name in [
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "BASH_DEFAULT_TIMEOUT_MS",
            "BASH_MAX_TIMEOUT_MS",
        ] {
            assert!(!spec.env.contains_key(&OsString::from(name)), "{name} set");
        }
    }

    #[test]
    fn agent_spec_denies_the_file_edit_tools_in_either_mode() {
        for disposable in [false, true] {
            let mut config = test_config(Path::new("/jobs"));
            config.disposable = disposable;
            let runner = AgentRunner::new(config, Replies { cancel: false }, Redactor::default());
            let spec = runner.agent_spec(&test_job(), Path::new("/work"), Path::new("/h"));
            let at = spec
                .argv
                .iter()
                .position(|arg| arg == "--disallowedTools")
                .unwrap_or(usize::MAX);
            let denied: Vec<&OsString> = spec.argv.iter().skip(at.saturating_add(1)).collect();
            for tool in ["Edit", "Write", "NotebookEdit", "MultiEdit"] {
                assert!(denied.contains(&&OsString::from(tool)), "missing {tool}");
            }
        }
    }

    #[test]
    fn managed_settings_deny_the_file_edit_tools() {
        let value: serde_json::Value =
            serde_json::from_str(include_str!("../../../deploy/managed-settings.json"))
                .unwrap_or_default();
        let deny: Vec<&str> = value["permissions"]["deny"]
            .as_array()
            .map(|list| list.iter().filter_map(|item| item.as_str()).collect())
            .unwrap_or_default();
        for tool in ["Edit", "Write", "NotebookEdit", "MultiEdit"] {
            assert!(deny.contains(&tool), "missing {tool}");
        }
    }

    #[test]
    fn agent_spec_skips_permissions_only_on_a_disposable_box() {
        let mut config = test_config(Path::new("/jobs"));
        config.disposable = true;
        let runner = AgentRunner::new(config, Replies { cancel: false }, Redactor::default());
        let spec = runner.agent_spec(&test_job(), Path::new("/work"), Path::new("/h"));
        assert!(
            spec.argv
                .contains(&OsString::from("--dangerously-skip-permissions"))
        );
        assert!(!spec.argv.contains(&OsString::from("--permission-mode")));
    }

    struct Served(GetProfileBlobReply);

    impl Reporter for Served {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl std::future::Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            _request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            std::future::ready(Ok(ReportJobReply::default()))
        }

        fn profile_blob(
            &self,
            _request: GetProfileBlobRequest,
        ) -> impl Future<Output = Result<GetProfileBlobReply, Status>> + Send {
            std::future::ready(Ok(self.0.clone()))
        }
    }

    fn profile_job(profile: &Profile) -> (Job, GetProfileBlobReply) {
        let reference = ProfileRef {
            name: "p".into(),
            version: 1,
            hash: profile.hash().to_string(),
        };
        let job = Job {
            profile: Some(reference.clone()),
            ..test_job()
        };
        let reply = GetProfileBlobReply {
            profile: Some(reference),
            content: profile.canonical_json(),
            catalog: Vec::new(),
        };
        (job, reply)
    }

    fn after<'a>(argv: &'a [OsString], flag: &str) -> Vec<&'a str> {
        argv.iter()
            .skip_while(|arg| *arg != flag)
            .skip(1)
            .take_while(|arg| !arg.to_string_lossy().starts_with("--"))
            .filter_map(|arg| arg.to_str())
            .collect()
    }

    fn wide_profile() -> Profile {
        Profile {
            prompt_prefix: Some("PRE ".to_owned()),
            model: Some("opus".to_owned()),
            allow: vec!["Read".to_owned(), "Edit".to_owned()],
            deny: vec!["Bash(rm *)".to_owned()],
            max_turns: Some(99),
            max_budget_usd: Some(100_000),
            ..Profile::default()
        }
    }

    #[tokio::test]
    async fn a_loaded_profile_drives_the_agent_argv_the_prompt_and_the_bundle()
    -> Result<(), LoadError> {
        let (job, reply) = profile_job(&wide_profile());
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        runner.load_profile(&job, "b").await?;
        let spec = runner.agent_spec(&job, Path::new("/work"), Path::new("/h"));
        let argv = &spec.argv;
        assert_eq!(after(argv, "-p"), vec!["PRE do it"]);
        assert_eq!(after(argv, "--model"), vec!["opus"]);
        assert_eq!(after(argv, "--allowedTools"), vec!["Read"]);
        assert_eq!(after(argv, "--max-turns"), vec!["7"]);
        assert_eq!(after(argv, "--max-budget-usd"), vec!["1.50"]);
        assert_eq!(after(argv, "--permission-mode"), vec!["dontAsk"]);
        for flag in ["--max-turns", "--max-budget-usd", "--disallowedTools"] {
            assert_eq!(argv.iter().filter(|arg| *arg == flag).count(), 1, "{flag}");
        }
        let denied = after(argv, "--disallowedTools");
        for tool in DENIED_TOOLS.iter().chain(&["Bash(rm *)"]) {
            assert!(denied.contains(tool), "missing {tool}");
        }
        assert_ne!(spec.stamp.bundle_sha, runner.config.bundle.sha256());
        Ok(())
    }

    #[tokio::test]
    async fn a_disposable_box_keeps_dont_ask_with_a_profile() -> Result<(), LoadError> {
        let (job, reply) = profile_job(&wide_profile());
        let mut config = test_config(Path::new("/jobs"));
        config.disposable = true;
        let runner = AgentRunner::new(config, Served(reply), Redactor::default());
        runner.load_profile(&job, "b").await?;
        let spec = runner.agent_spec(&job, Path::new("/work"), Path::new("/h"));
        assert!(
            !spec
                .argv
                .contains(&OsString::from("--dangerously-skip-permissions"))
        );
        assert_eq!(after(&spec.argv, "--permission-mode"), vec!["dontAsk"]);
        let denied = after(&spec.argv, "--disallowedTools");
        for tool in DENIED_TOOLS {
            assert!(denied.contains(&tool), "missing {tool}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_blob_keeps_nothing_and_a_job_without_a_profile_loads_nothing() {
        let profile = Profile::default();
        let (job, mut reply) = profile_job(&profile);
        reply.content = b"{}".to_vec();
        reply.content.push(b' ');
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        assert_eq!(
            runner.load_profile(&job, "b").await,
            Err(LoadError::NotCanonical)
        );
        assert!(!runner.has_profile(&job));
        assert_eq!(runner.load_profile(&test_job(), "b").await, Ok(()));
        assert!(!runner.has_profile(&test_job()));
    }

    fn tool_profile() -> Profile {
        Profile {
            tools: vec![fleet_core::tools::ToolSpec::new("jq", "1.7.1").unwrap()],
            ..Profile::default()
        }
    }

    #[tokio::test]
    async fn profile_tools_load_only_with_the_job_stamp() {
        let (mut job, reply) = profile_job(&tool_profile());
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        assert_eq!(
            runner.load_profile(&job, "b").await,
            Err(LoadError::ToolsNotGranted)
        );
        assert!(!runner.has_profile(&job));
        job.profile_tools_granted = true;
        assert_eq!(runner.load_profile(&job, "b").await, Ok(()));
        assert!(runner.has_profile(&job));
    }

    #[tokio::test]
    async fn only_a_rust_profile_adds_the_crates_hosts_to_the_agent_hosts() {
        let rust = Profile {
            tools: vec![fleet_core::tools::ToolSpec::new("rust", "1.99.0").unwrap()],
            ..Profile::default()
        };
        let (mut job, reply) = profile_job(&rust);
        job.profile_tools_granted = true;
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        assert_eq!(runner.load_profile(&job, "b").await, Ok(()));
        assert_eq!(
            runner.agent_hosts(&job, &["api.anthropic.com"]),
            [
                "api.anthropic.com",
                "crates.io",
                "index.crates.io",
                "static.crates.io"
            ]
        );
        let unloaded = Job {
            job_id: "j-other".into(),
            ..test_job()
        };
        assert_eq!(
            runner.agent_hosts(&unloaded, &["api.anthropic.com"]),
            ["api.anthropic.com"]
        );
        let (mut other, reply) = profile_job(&tool_profile());
        other.profile_tools_granted = true;
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        assert_eq!(runner.load_profile(&other, "b").await, Ok(()));
        assert_eq!(
            runner.agent_hosts(&other, &["api.anthropic.com"]),
            ["api.anthropic.com"]
        );
    }

    #[tokio::test]
    async fn the_default_reporter_refuses_a_blob_so_a_profile_job_fails_closed() {
        let (job, _) = profile_job(&Profile::default());
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Replies { cancel: false },
            Redactor::default(),
        );
        assert_eq!(runner.load_profile(&job, "b").await, Err(LoadError::Fetch));
    }

    #[tokio::test]
    async fn a_bad_tool_entry_in_a_fetched_blob_keeps_its_own_reason() {
        let (job, mut reply) = profile_job(&Profile::default());
        reply.content = br#"{"tools":[{"name":"emacs","version":"1"}]}"#.to_vec();
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        assert_eq!(
            runner.load_profile(&job, "b").await,
            Err(LoadError::ToolEntry)
        );
    }

    #[tokio::test]
    async fn a_fetched_context_path_with_a_leading_dot_is_refused() {
        let profile = Profile {
            context_files: vec![fleet_core::ContextFile {
                path: ".github/x.md".to_owned(),
                text: "x".to_owned(),
            }],
            ..Profile::default()
        };
        let (job, reply) = profile_job(&profile);
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        assert_eq!(
            runner.load_profile(&job, "b").await,
            Err(LoadError::Invalid(fleet_core::ProfileInvalid::Path))
        );
        assert!(!runner.has_profile(&job));
    }

    #[tokio::test]
    async fn a_fetched_windows_device_name_path_is_refused() {
        let profile = Profile {
            context_files: vec![fleet_core::ContextFile {
                path: "notes/CON.md".to_owned(),
                text: "x".to_owned(),
            }],
            ..Profile::default()
        };
        let (job, reply) = profile_job(&profile);
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        assert_eq!(
            runner.load_profile(&job, "b").await,
            Err(LoadError::Invalid(fleet_core::ProfileInvalid::Path))
        );
        assert!(!runner.has_profile(&job));
    }

    #[tokio::test]
    async fn clearing_forgets_the_loaded_profile() -> Result<(), LoadError> {
        let (job, reply) = profile_job(&Profile::default());
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(reply),
            Redactor::default(),
        );
        runner.load_profile(&job, "b").await?;
        assert!(runner.has_profile(&job));
        runner.clear_profile(&job);
        assert!(!runner.has_profile(&job));
        Ok(())
    }

    #[test]
    fn the_argv_floor_is_part_of_the_profile_floor() {
        for tool in DENIED_TOOLS {
            assert!(crate::floor::FLOOR_DENY.contains(&tool), "missing {tool}");
        }
    }

    #[test]
    fn the_direct_launcher_rejects_an_empty_argv() {
        let spec = AgentSpec {
            argv: Vec::new(),
            env: std::collections::BTreeMap::new(),
            cwd: "/".into(),
            stamp: VersionStamp::default(),
            otel: false,
        };
        let err = DirectLauncher.launch(spec).err().map(|err| err.kind());
        assert_eq!(err, Some(io::ErrorKind::InvalidInput));
    }

    #[tokio::test]
    async fn the_runner_launches_once_and_maps_the_proc_status() {
        let cases = [
            (ExitStatus::from_raw(0), AgentOutcome::Succeeded),
            (
                ExitStatus::from_raw(3 << 8),
                AgentOutcome::Failed {
                    exit_code: Some(3),
                    error: ERR_EXIT,
                },
            ),
        ];
        for (status, expected) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let launcher = Arc::new(FakeLauncher::new(status, false));
            let runner = AgentRunner::new(
                test_config(dir.path()),
                Replies { cancel: false },
                Redactor::default(),
            )
            .with_launcher(launcher.clone());
            let (_trigger, shutdown) = Shutdown::channel();
            let job = test_job();
            let outcome = runner.run(&job, dir.path(), shutdown).await;
            assert_eq!(outcome.ok(), Some(expected));
            let specs = launcher
                .specs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let home = dir.path().join(".agent").join("job1").join("home");
            assert_eq!(*specs, vec![runner.agent_spec(&job, dir.path(), &home)]);
        }
    }

    #[tokio::test]
    async fn an_unsupported_agent_fails_with_the_fixed_message_and_never_launches() {
        for agent in ["gemini", "Claude", "Kimi"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false));
            let runner = AgentRunner::new(
                test_config(dir.path()),
                Replies { cancel: false },
                Redactor::default(),
            )
            .with_launcher(launcher.clone());
            let (_trigger, shutdown) = Shutdown::channel();
            let job = Job {
                agent: agent.into(),
                ..test_job()
            };
            let outcome = runner.run(&job, dir.path(), shutdown).await;
            assert_eq!(
                outcome.ok(),
                Some(AgentOutcome::Failed {
                    exit_code: None,
                    error: crate::agent::ERR_UNKNOWN_AGENT,
                }),
                "{agent}"
            );
            let count = launcher
                .specs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len();
            assert_eq!(count, 0, "{agent}");
        }
    }

    struct Recording {
        blob: GetProfileBlobReply,
        events: Arc<Mutex<Vec<fleet_proto::v1::JobEvent>>>,
    }

    impl Reporter for Recording {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl std::future::Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(request.events);
            std::future::ready(Ok(ReportJobReply::default()))
        }

        fn profile_blob(
            &self,
            _request: GetProfileBlobRequest,
        ) -> impl Future<Output = Result<GetProfileBlobReply, Status>> + Send {
            std::future::ready(Ok(self.blob.clone()))
        }
    }

    fn subagent_catalog(count: usize) -> Vec<fleet_proto::v1::CatalogItem> {
        (0..count)
            .map(|index| {
                let id = format!("agent-{index}");
                let item = fleet_core::catalog::CatalogItem::new(
                    fleet_core::catalog::CatalogKind::Subagent,
                    &id,
                    &id,
                    "body",
                )
                .expect("item");
                fleet_proto::v1::CatalogItem {
                    id: id.clone(),
                    kind: fleet_proto::v1::CatalogKind::Subagent.into(),
                    name: id,
                    content: "body".to_owned(),
                    digest: item.digest().to_vec(),
                    admin_enabled: true,
                }
            })
            .collect()
    }

    async fn notes_reported(agent: &str, subagents: usize) -> Vec<fleet_proto::v1::JobEvent> {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut job, mut blob) = profile_job(&Profile::default());
        job.agent = agent.into();
        blob.catalog = subagent_catalog(subagents);
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut config = test_config(dir.path());
        config.disposable = true;
        let runner = AgentRunner::new(
            config,
            Recording {
                blob,
                events: Arc::clone(&events),
            },
            Redactor::default(),
        )
        .with_launcher(Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false)));
        runner.load_profile(&job, "b").await.expect("load");
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = runner.run(&job, dir.path(), shutdown).await;
        assert_eq!(outcome.ok(), Some(AgentOutcome::Succeeded));
        events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[tokio::test]
    async fn a_claude_profile_load_queues_no_note() {
        assert_eq!(notes_reported("claude", 3).await.len(), 0);
    }

    #[tokio::test]
    async fn a_resumed_stream_carries_the_notes_and_end_job_forgets_untaken_ones() {
        let (mut job, mut blob) = profile_job(&Profile::default());
        job.agent = "kimi".into();
        blob.catalog = subagent_catalog(2);
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(blob),
            Redactor::default(),
        );
        runner.load_profile(&job, "b").await.expect("load");
        let stream = runner.resume(&job);
        assert_eq!(stream.feed().batch().len(), 2);
        drop(stream);
        runner.load_profile(&job, "b").await.expect("load");
        assert!(runner.has_notes(&job));
        runner.end_job(&job);
        assert!(!runner.has_notes(&job));
    }

    #[tokio::test]
    async fn ending_the_job_forgets_notes_that_were_never_taken() {
        let (mut job, mut blob) = profile_job(&Profile::default());
        job.agent = "kimi".into();
        blob.catalog = subagent_catalog(2);
        let runner = AgentRunner::new(
            test_config(Path::new("/jobs")),
            Served(blob),
            Redactor::default(),
        );
        runner.load_profile(&job, "b").await.expect("load");
        assert!(runner.has_notes(&job));
        runner.clear_profile(&job);
        assert!(!runner.has_notes(&job));
    }

    #[tokio::test]
    async fn the_direct_spawn_clears_the_env_and_gives_the_child_no_stdin() {
        use tokio::io::AsyncReadExt;
        let spec = AgentSpec {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "if read -r line; then echo stdin=open; else echo stdin=null; fi; echo A=$A; echo H=${HOME-unset}".into(),
            ],
            env: std::collections::BTreeMap::from([(OsString::from("A"), OsString::from("1"))]),
            cwd: PathBuf::from("/"),
            stamp: VersionStamp::default(),
            otel: false,
        };
        let mut launched = spawn_direct(&spec, std::convert::identity).expect("spawn");
        let mut out = String::new();
        launched
            .stdout
            .read_to_string(&mut out)
            .await
            .expect("read");
        let _ = launched.proc.wait().await;
        assert_eq!(out, "stdin=null\nA=1\nH=unset\n");
    }

    fn version_script(mode: &str) -> PathBuf {
        static DIR: std::sync::OnceLock<(tempfile::TempDir, PathBuf, PathBuf)> =
            std::sync::OnceLock::new();
        let (_, ok, bad) = DIR.get_or_init(|| {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap_or_else(|_| std::process::abort());
            let write = |name: &str, body: &str| {
                let path = dir.path().join(name);
                std::fs::write(&path, body).unwrap_or_else(|_| std::process::abort());
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .unwrap_or_else(|_| std::process::abort());
                path
            };
            let ok = write("ok", "#!/bin/sh\necho '2.3.4 (Claude Code)'\n");
            let bad = write("bad", "#!/bin/sh\necho '9.9.9'\nexit 1\n");
            (dir, ok, bad)
        });
        if mode == "ok" {
            ok.clone()
        } else {
            bad.clone()
        }
    }

    #[tokio::test]
    async fn the_stamp_carries_the_version_claude_prints_and_unknown_when_it_cannot() {
        for (bin, expected) in [
            (version_script("ok"), "2.3.4 (Claude Code)"),
            (version_script("bad"), UNKNOWN_STAMP),
            (PathBuf::from("/nonexistent/claude"), UNKNOWN_STAMP),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false));
            let mut config = test_config(dir.path());
            config.claude_bin = bin;
            let runner = AgentRunner::new(config, Replies { cancel: false }, Redactor::default())
                .with_launcher(launcher.clone());
            let (_trigger, shutdown) = Shutdown::channel();
            let outcome = runner.run(&test_job(), dir.path(), shutdown).await;
            assert_eq!(outcome.ok(), Some(AgentOutcome::Succeeded));
            let specs = launcher
                .specs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert_eq!(specs[0].stamp.claude_version, expected);
            assert_eq!(specs[0].stamp.model, UNKNOWN_STAMP);
        }
    }

    #[test]
    fn a_version_line_is_the_first_clean_line_cut_at_the_cap() {
        assert_eq!(parse_version("1.0 (x)\nmore"), Some("1.0 (x)".to_owned()));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("  \n"), None);
        assert_eq!(parse_version("a\u{1b}[0m"), None);
        assert_eq!(
            parse_version(&"v".repeat(200)).map(|v| v.len()),
            Some(VERSION_CHARS)
        );
    }

    #[test]
    fn a_stamp_takes_the_reported_model_and_keeps_unknown_without_one() {
        let named = VersionStamp::default().with_model(Some("claude-opus-4"));
        assert_eq!(named.model, "claude-opus-4");
        assert_eq!(named.claude_version, UNKNOWN_STAMP);
        assert_eq!(
            VersionStamp::default().with_model(None).model,
            UNKNOWN_STAMP
        );
    }

    #[tokio::test]
    async fn a_signal_end_past_the_launcher_deadline_reports_timed_out() {
        for (timed_out, expected) in [(true, ERR_TIMEOUT), (false, ERR_SIGNAL)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut launcher = FakeLauncher::new(ExitStatus::from_raw(9), false);
            launcher.timed_out = timed_out;
            let runner = AgentRunner::new(
                test_config(dir.path()),
                Replies { cancel: false },
                Redactor::default(),
            )
            .with_launcher(Arc::new(launcher));
            let (_trigger, shutdown) = Shutdown::channel();
            let outcome = runner.run(&test_job(), dir.path(), shutdown).await;
            assert_eq!(
                outcome.ok(),
                Some(AgentOutcome::Failed {
                    exit_code: None,
                    error: expected,
                })
            );
        }
    }

    #[tokio::test]
    async fn a_cancel_reply_terminates_then_kills_the_proc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), true));
        let runner = AgentRunner::new(
            test_config(dir.path()),
            Replies { cancel: true },
            Redactor::default(),
        )
        .with_launcher(launcher.clone());
        let (_trigger, shutdown) = Shutdown::channel();
        let job = test_job();
        let run = runner.run(&job, dir.path(), shutdown);
        let outcome = tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("run bounded");
        assert_eq!(outcome.ok(), Some(AgentOutcome::Cancelled));
        let calls = launcher
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(calls.first(), Some(&"cancel_services"));
        assert_eq!(calls.get(1), Some(&"terminate"));
        assert!(calls.contains(&"kill"));
    }

    struct LeaseLost;

    impl Reporter for LeaseLost {
        fn job_layers(
            &self,
            _request: fleet_proto::v1::GetJobLayersRequest,
        ) -> impl std::future::Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send
        {
            std::future::ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
        }
        fn report(
            &self,
            _request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            std::future::ready(Err(Status::failed_precondition("stale lease")))
        }
    }

    #[tokio::test]
    async fn a_lost_lease_cancels_the_services_before_the_kill() {
        let dir = tempfile::tempdir().expect("tempdir");
        let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), true));
        let runner = AgentRunner::new(test_config(dir.path()), LeaseLost, Redactor::default())
            .with_launcher(launcher.clone());
        let (_trigger, shutdown) = Shutdown::channel();
        let job = test_job();
        let run = runner.run(&job, dir.path(), shutdown);
        let outcome = tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("run bounded");
        assert_eq!(outcome.ok(), Some(AgentOutcome::Lost));
        let calls = launcher
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(calls.first(), Some(&"cancel_services"));
        assert!(calls.contains(&"kill"));
    }

    #[tokio::test]
    async fn a_clean_exit_cancels_no_services() {
        let dir = tempfile::tempdir().expect("tempdir");
        let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false));
        let runner = AgentRunner::new(
            test_config(dir.path()),
            Replies { cancel: false },
            Redactor::default(),
        )
        .with_launcher(launcher.clone());
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = runner.run(&test_job(), dir.path(), shutdown).await;
        assert_eq!(outcome.ok(), Some(AgentOutcome::Succeeded));
        let calls = launcher
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(!calls.contains(&"cancel_services"), "{calls:?}");
    }

    #[test]
    fn the_agent_env_never_holds_the_push_credentials_and_a_plain_push_cannot_prompt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path());
        config
            .base_env
            .push(("GH_HOST".into(), "ghe.invalid".into()));
        config.env_passthrough = ["GH_TOKEN", "GIT_ASKPASS", "FLEET_TOKEN"]
            .map(String::from)
            .to_vec();
        let runner = AgentRunner::new(config, Replies { cancel: false }, Redactor::default());
        let spec = runner.agent_spec(&test_job(), dir.path(), &dir.path().join("home"));
        for name in ["GH_TOKEN", "GH_HOST", "GIT_ASKPASS", "FLEET_TOKEN"] {
            assert!(!spec.env.contains_key(&OsString::from(name)), "{name}");
        }
        assert_eq!(
            spec.env.get(&OsString::from("GIT_TERMINAL_PROMPT")),
            Some(&OsString::from("0"))
        );
    }

    #[test]
    fn the_askpass_marker_and_host_are_stripped_names() {
        for name in ["FLEETD_ASKPASS", "FLEETD_ASKPASS_HOST"] {
            assert!(STRIPPED_ENV.contains(&name), "{name}");
        }
    }

    #[test]
    fn the_system_prompt_follows_the_services_the_launcher_serves() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let prompt = |services: Vec<ServiceName>| {
            let mut launcher = FakeLauncher::new(ExitStatus::from_raw(0), false);
            launcher.services = services;
            let runner = AgentRunner::new(
                test_config(dir.path()),
                Replies { cancel: false },
                Redactor::default(),
            )
            .with_launcher(Arc::new(launcher));
            let spec = runner.agent_spec(&test_job(), dir.path(), &home);
            let at = spec
                .argv
                .iter()
                .position(|arg| arg == "--append-system-prompt")
                .expect("flag");
            spec.argv[at + 1].to_string_lossy().into_owned()
        };
        assert_eq!(prompt(Vec::new()), protocol_for(&[]));
        assert_eq!(
            prompt(vec![ServiceName::Fetch]),
            protocol_for(&[ServiceName::Fetch])
        );
        assert_ne!(prompt(vec![ServiceName::Fetch]), prompt(Vec::new()));
    }

    #[test]
    fn the_terminal_state_and_error_pick_the_telemetry_ending() {
        let cases = [
            (JobState::Succeeded, None, Ending::Succeeded),
            (JobState::Cancelled, None, Ending::Cancelled),
            (JobState::Failed, None, Ending::Failed),
            (JobState::Failed, Some("boom"), Ending::Failed),
            (JobState::Failed, Some(ERR_TIMEOUT), Ending::TimedOut),
            (JobState::Failed, Some(ERR_FINISH_TIMEOUT), Ending::TimedOut),
        ];
        for (state, error, expected) in cases {
            assert_eq!(ending(state, error), expected);
        }
    }

    #[tokio::test]
    async fn a_huge_line_is_capped_before_it_is_buffered() {
        let mut input = vec![b'a'; 1024 * 1024];
        input.extend_from_slice(b"\nnext\nlast");
        let reader = BufReader::with_capacity(4096, input.as_slice());
        let mut lines = LineReader::new(reader, 1000);
        let mut seen = Vec::new();
        while matches!(lines.next_line().await, Ok(true)) {
            assert!(lines.line.len() <= 1000);
            seen.push(std::mem::take(&mut lines.line));
        }
        seen.push(std::mem::take(&mut lines.line));
        assert_eq!(seen[0].len(), 1000);
        assert_eq!(seen[1], b"next\n");
        assert_eq!(seen[2], b"last");
    }

    #[derive(Debug)]
    struct BookProbe {
        inner: FakeLauncher,
        book: Arc<FeedBook>,
        seen: Arc<Mutex<Vec<Result<(), FetchRecordError>>>>,
    }

    impl Launcher for BookProbe {
        fn launch(&self, spec: AgentSpec) -> io::Result<Launched> {
            let seen = self
                .book
                .record("job1", "https://docs.example/", FetchPhase::Intent);
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(seen);
            self.inner.launch(spec)
        }
    }

    #[tokio::test]
    async fn the_feed_of_a_running_job_is_registered_and_forgotten_when_the_run_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let book = Arc::new(FeedBook::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let launcher = BookProbe {
            inner: FakeLauncher::new(ExitStatus::from_raw(0), false),
            book: Arc::clone(&book),
            seen: Arc::clone(&seen),
        };
        let runner = AgentRunner::new(
            test_config(dir.path()),
            Replies { cancel: false },
            Redactor::default(),
        )
        .with_launcher(Arc::new(launcher))
        .with_feed_book(Arc::clone(&book));
        let url = "https://docs.example/";
        assert_eq!(
            book.record("job1", url, FetchPhase::Intent),
            Err(FetchRecordError::Closed)
        );
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = runner.run(&test_job(), dir.path(), shutdown).await;
        assert_eq!(outcome.ok(), Some(AgentOutcome::Succeeded));
        assert_eq!(
            *seen.lock().unwrap_or_else(PoisonError::into_inner),
            [Ok(())]
        );
        assert_eq!(
            book.record("job1", url, FetchPhase::Intent),
            Err(FetchRecordError::Closed)
        );
    }

    #[tokio::test]
    async fn a_runner_without_a_feed_book_still_runs_and_records_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let book = Arc::new(FeedBook::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let launcher = BookProbe {
            inner: FakeLauncher::new(ExitStatus::from_raw(0), false),
            book: Arc::clone(&book),
            seen: Arc::clone(&seen),
        };
        let runner = AgentRunner::new(
            test_config(dir.path()),
            Replies { cancel: false },
            Redactor::default(),
        )
        .with_launcher(Arc::new(launcher));
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = runner.run(&test_job(), dir.path(), shutdown).await;
        assert_eq!(outcome.ok(), Some(AgentOutcome::Succeeded));
        assert_eq!(
            *seen.lock().unwrap_or_else(PoisonError::into_inner),
            [Err(FetchRecordError::Closed)]
        );
    }

    #[tokio::test]
    async fn a_failed_launch_still_forgets_the_job() {
        let dir = tempfile::tempdir().expect("tempdir");
        let book = Arc::new(FeedBook::default());
        let runner = AgentRunner::new(
            test_config(dir.path()),
            Replies { cancel: false },
            Redactor::default(),
        )
        .with_launcher(Arc::new(FailingLauncher))
        .with_feed_book(Arc::clone(&book));
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = runner.run(&test_job(), dir.path(), shutdown).await;
        assert!(
            matches!(outcome, Ok(AgentOutcome::Failed { .. })),
            "{outcome:?}"
        );
        assert_eq!(
            book.record("job1", "https://docs.example/", FetchPhase::Intent),
            Err(FetchRecordError::Closed)
        );
    }

    #[derive(Debug)]
    struct FailingLauncher;

    impl Launcher for FailingLauncher {
        fn launch(&self, _: AgentSpec) -> io::Result<Launched> {
            Err(io::Error::other("no unit"))
        }
    }

    #[tokio::test]
    async fn ending_a_job_drops_a_carry_nothing_resumed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = AgentRunner::new(
            test_config(dir.path()),
            Replies { cancel: false },
            Redactor::default(),
        )
        .with_launcher(Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false)));
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = runner.run(&test_job(), dir.path(), shutdown).await;
        assert_eq!(outcome.ok(), Some(AgentOutcome::Succeeded));
        let held = |runner: &AgentRunner<Replies>| {
            runner
                .carries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len()
        };
        assert_eq!(held(&runner), 1);
        runner.end_job(&test_job());
        assert_eq!(held(&runner), 0);
        runner.end_job(&test_job());
        assert_eq!(held(&runner), 0);
    }

    #[tokio::test]
    async fn the_claude_runner_narrows_its_job_to_its_model_host_before_the_agent_starts() {
        let cases: [(&str, &[&str]); 2] = [
            ("", &["api.anthropic.com"]),
            ("claude", &["api.anthropic.com"]),
        ];
        for (agent, hosts) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false));
            let seen = Arc::new(Mutex::new(Vec::<(String, Vec<String>, usize)>::new()));
            let end = super::JobEnd::new().on_hosts({
                let seen = Arc::clone(&seen);
                let specs = Arc::clone(&launcher.specs);
                move |id, hosts| {
                    let started = specs.lock().unwrap_or_else(PoisonError::into_inner).len();
                    seen.lock().unwrap_or_else(PoisonError::into_inner).push((
                        id.to_owned(),
                        hosts.iter().map(|host| (*host).to_owned()).collect(),
                        started,
                    ));
                }
            });
            let mut config = test_config(dir.path());
            config.disposable = true;
            let runner = AgentRunner::new(config, Replies { cancel: false }, Redactor::default())
                .with_launcher(launcher.clone())
                .with_job_end(end);
            let (_trigger, shutdown) = Shutdown::channel();
            let job = Job {
                agent: agent.into(),
                ..test_job()
            };
            let outcome = runner.run(&job, dir.path(), shutdown).await;
            assert_eq!(outcome.ok(), Some(AgentOutcome::Succeeded), "{agent}");
            let want: Vec<String> = hosts.iter().map(|host| (*host).to_owned()).collect();
            assert_eq!(
                *seen.lock().unwrap_or_else(PoisonError::into_inner),
                [("job1".to_owned(), want, 0)],
                "{agent}"
            );
        }
    }

    #[tokio::test]
    async fn a_removed_agent_fails_with_the_no_agent_text_and_never_launches() {
        for agent in ["codex", "kimi"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false));
            let runner = AgentRunner::new(
                test_config(dir.path()),
                Replies { cancel: false },
                Redactor::default(),
            )
            .with_launcher(launcher.clone());
            let (_trigger, shutdown) = Shutdown::channel();
            let job = Job {
                agent: agent.into(),
                ..test_job()
            };
            let outcome = runner.run(&job, dir.path(), shutdown).await;
            assert_eq!(
                outcome.ok(),
                Some(AgentOutcome::Failed {
                    exit_code: None,
                    error: crate::cred::ERR_NO_AGENT,
                }),
                "{agent}"
            );
            let count = launcher
                .specs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len();
            assert_eq!(count, 0, "{agent}");
        }
    }

    #[tokio::test]
    async fn an_unsupported_agent_narrows_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false));
        let calls = Arc::new(Mutex::new(0_usize));
        let end = super::JobEnd::new().on_hosts({
            let calls = Arc::clone(&calls);
            move |_, _| *calls.lock().unwrap_or_else(PoisonError::into_inner) += 1
        });
        let runner = AgentRunner::new(
            test_config(dir.path()),
            Replies { cancel: false },
            Redactor::default(),
        )
        .with_launcher(launcher)
        .with_job_end(end);
        let (_trigger, shutdown) = Shutdown::channel();
        let job = Job {
            agent: "gemini".into(),
            ..test_job()
        };
        let _ = runner.run(&job, dir.path(), shutdown).await;
        assert_eq!(*calls.lock().unwrap_or_else(PoisonError::into_inner), 0);
    }

    #[test]
    fn a_dropped_guard_fires_the_hooks_once_per_drop_and_a_panicking_hook_blocks_none() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let end = super::JobEnd::new()
            .on_end(|_| assert!(std::hint::black_box(false), "hook panic"))
            .on_end({
                let seen = Arc::clone(&seen);
                move |id| {
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(id.to_owned());
                }
            });
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = AgentRunner::new(
            test_config(dir.path()),
            Replies { cancel: false },
            Redactor::default(),
        )
        .with_job_end(end);
        let job = test_job();
        drop(runner.end_guard(&job));
        drop(runner.end_guard(&job));
        assert_eq!(
            *seen.lock().unwrap_or_else(PoisonError::into_inner),
            ["job1", "job1"]
        );
    }

    #[derive(Clone, Default)]
    struct Phases0(Arc<Mutex<Vec<String>>>);

    impl Reporter for Phases0 {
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
                .unwrap_or_else(PoisonError::into_inner)
                .push(request.phase);
            std::future::ready(Ok(ReportJobReply::default()))
        }
    }

    fn asking_runner(
        dir: &Path,
        gates: &crate::ask::AskGates,
        reporter: Phases0,
        launcher: Arc<FakeLauncher>,
    ) -> AgentRunner<Phases0> {
        AgentRunner::new(test_config(dir), reporter, Redactor::default())
            .with_launcher(launcher)
            .with_ask_gates(gates.clone())
    }

    #[test]
    fn the_mcp_server_is_injected_only_into_a_job_that_has_an_ask_gate() {
        let jobs = Path::new("/jobs");
        let gates = crate::ask::AskGates::new();
        let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), false));
        let runner = asking_runner(jobs, &gates, Phases0::default(), launcher);
        let home = Path::new("/jobs/home");
        let plain = runner.agent_spec(&test_job(), Path::new("/work"), home);
        assert!(!plain.argv.contains(&OsString::from("--mcp-config")));
        assert!(!plain.env.contains_key(&OsString::from(super::MCP_IDLE_ENV)));
        let _gate = gates.gate("job1");
        let asking = runner.agent_spec(&test_job(), Path::new("/work"), home);
        let at = |flag: &str| asking.argv.iter().position(|arg| arg == flag);
        let config = at("--mcp-config").and_then(|at| asking.argv.get(at + 1));
        let config: serde_json::Value =
            serde_json::from_str(config.and_then(|arg| arg.to_str()).unwrap_or_default())
                .expect("config json");
        assert_eq!(config["mcpServers"]["fleet_ask"]["type"], "stdio");
        assert_eq!(
            config["mcpServers"]["fleet_ask"]["env"]["FLEET_JOB_ID"],
            "job1"
        );
        assert!(at("--strict-mcp-config").is_some());
        let allowed = at("--allowedTools").and_then(|at| asking.argv.get(at + 1));
        assert_eq!(allowed, Some(&OsString::from("mcp__fleet_ask")));
        assert_eq!(
            asking.env.get(&OsString::from(super::MCP_IDLE_ENV)),
            Some(&OsString::from("0"))
        );
        let protocol = at("--append-system-prompt").and_then(|at| asking.argv.get(at + 1));
        assert!(
            protocol
                .and_then(|arg| arg.to_str())
                .is_some_and(|text| text.contains(crate::ask::ASK_PROTOCOL))
        );
    }

    async fn run_with_gate(ttl: Duration) -> (Option<AgentOutcome>, Duration, Vec<String>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let gates = crate::ask::AskGates::new();
        let gate = gates.gate("job1");
        let reporter = Phases0::default();
        let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), true));
        let mut runner = asking_runner(dir.path(), &gates, reporter.clone(), launcher);
        runner.config.timeout = Duration::from_millis(400);
        let (_trigger, shutdown) = Shutdown::channel();
        let job = test_job();
        let started = tokio::time::Instant::now();
        let driver = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            gate.open("ask-1", ttl);
            tokio::time::sleep(Duration::from_millis(750)).await;
            gate.close("ask-1");
        };
        let run = async {
            let outcome = runner.run(&job, dir.path(), shutdown).await;
            (outcome.ok(), started.elapsed())
        };
        let ((outcome, ended), ()) = tokio::join!(run, driver);
        let phases = reporter
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        (outcome, ended, phases)
    }

    #[tokio::test]
    async fn an_open_ask_pauses_the_timeout_and_reports_awaiting_input() {
        let (outcome, ended, phases) = run_with_gate(Duration::from_secs(10)).await;
        assert_eq!(
            outcome,
            Some(AgentOutcome::Failed {
                exit_code: None,
                error: ERR_TIMEOUT
            })
        );
        assert!(ended >= Duration::from_millis(1100), "{ended:?}");
        assert!(ended < Duration::from_millis(2000), "{ended:?}");
        let last_open = phases
            .iter()
            .rposition(|phase| phase == super::PHASE_AWAITING_INPUT);
        assert!(last_open.is_some(), "{phases:?}");
        assert!(last_open.is_some_and(|at| phases.iter().skip(at).any(|phase| phase == "agent")));
    }

    #[derive(Clone, Default)]
    struct Spy {
        progress: Arc<Mutex<Vec<String>>>,
        acks: Arc<Mutex<usize>>,
    }

    impl Reporter for Spy {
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
            self.progress
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request.progress);
            std::future::ready(Ok(ReportJobReply::default()))
        }

        fn ack_checkpoint(
            &self,
            _request: fleet_proto::v1::AckCheckpointRequest,
        ) -> impl Future<Output = Result<fleet_proto::v1::AckCheckpointReply, Status>> + Send
        {
            *self.acks.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            std::future::ready(Ok(fleet_proto::v1::AckCheckpointReply::default()))
        }
    }

    #[tokio::test]
    async fn a_failed_checkpoint_keeps_the_agent_running_never_acks_and_sets_the_status_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gates = crate::ask::AskGates::new();
        let gate = gates.gate("job1");
        let spy = Spy::default();
        let launcher = Arc::new(FakeLauncher::new(ExitStatus::from_raw(0), true));
        let mut config = test_config(dir.path());
        config.timeout = Duration::from_millis(400);
        config.lifecycle = Some(super::Lifecycle {
            box_name: "b".into(),
            resume_session: false,
            checkpoint: crate::checkpoint::Policy {
                bound: Duration::from_secs(5),
                retries: 1,
                backoff: Duration::from_millis(1),
            },
        });
        let runner = AgentRunner::new(config, spy.clone(), Redactor::default())
            .with_launcher(launcher)
            .with_ask_gates(gates.clone());
        let (_trigger, shutdown) = Shutdown::channel();
        let job = test_job();
        let driver = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            gate.open("ask-1", Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(500)).await;
            gate.close("ask-1");
        };
        let run = runner.run(&job, dir.path(), shutdown);
        let (outcome, ()) = tokio::join!(run, driver);
        assert_eq!(
            outcome.ok(),
            Some(AgentOutcome::Failed {
                exit_code: None,
                error: ERR_TIMEOUT
            })
        );
        assert_eq!(*spy.acks.lock().unwrap_or_else(PoisonError::into_inner), 0);
        let progress = spy
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            progress
                .iter()
                .any(|line| line == crate::checkpoint::FAILED_LINE),
            "{progress:?}"
        );
    }

    #[tokio::test]
    async fn the_credit_for_an_open_ask_is_capped_by_its_ttl() {
        let (outcome, ended, _) = run_with_gate(Duration::from_millis(100)).await;
        assert!(outcome.is_some());
        assert!(ended >= Duration::from_millis(850), "{ended:?}");
        assert!(ended < Duration::from_millis(1050), "{ended:?}");
    }
}

#[cfg(test)]
mod limit_tests {
    use super::{
        AgentOutcome, Carry, ERR_CREDENTIAL_LIMIT, ERR_EXIT, ERR_TIMEOUT, Job, JobState, Reporter,
        Stream, Terminal,
    };
    use crate::limit::{Signal, unix_ms};
    use fleet_core::limit::{LimitReason, LimitSource, LimitStatus, Window};
    use fleet_proto::v1::{
        GetJobLayersReply, GetJobLayersRequest, GetProfileBlobReply, GetProfileBlobRequest,
        JobErrorClass, ReportJobReply, ReportJobRequest,
    };
    use std::future::Future;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, SystemTime};
    use tonic::Status;

    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<ReportJobRequest>>>);

    impl Reporter for Seen {
        fn report(
            &self,
            request: ReportJobRequest,
        ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request);
            std::future::ready(Ok(ReportJobReply::default()))
        }

        fn profile_blob(
            &self,
            _request: GetProfileBlobRequest,
        ) -> impl Future<Output = Result<GetProfileBlobReply, Status>> + Send {
            std::future::ready(Ok(GetProfileBlobReply::default()))
        }

        fn job_layers(
            &self,
            _request: GetJobLayersRequest,
        ) -> impl Future<Output = Result<GetJobLayersReply, Status>> + Send {
            std::future::ready(Ok(GetJobLayersReply::default()))
        }
    }

    impl Seen {
        fn terminal(&self) -> Option<ReportJobRequest> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .rev()
                .find(|r| r.terminal_state.is_some())
                .cloned()
        }
    }

    fn job() -> Job {
        Job {
            job_id: "job1".into(),
            attempt: 2,
            ..Job::default()
        }
    }

    fn signal(status: LimitStatus) -> Signal {
        Signal {
            window: Window::FiveHour,
            status,
            remaining: None,
            limit: None,
            utilization_bp: Some(10_000),
            reset_at_ms: Some(unix_ms(SystemTime::now()) + 60_000),
            observed_at_ms: unix_ms(SystemTime::now()),
            source: LimitSource::CliEvent,
            reason: LimitReason::UsageLimit,
        }
    }

    fn stream<'a>(seen: &'a Seen, job: &'a Job) -> Stream<'a, Seen> {
        Stream::new(
            seen,
            job,
            Duration::from_secs(5),
            Carry::default(),
            None,
            None,
        )
    }

    #[tokio::test]
    async fn an_exhausted_observation_before_exit_fails_with_credential_limit() {
        for (status, code) in [
            (LimitStatus::Exhausted, Some(1)),
            (LimitStatus::Disabled, None),
        ] {
            let seen = Seen::default();
            let job = job();
            let mut stream = stream(&seen, &job);
            stream.limits.bind();
            assert!(stream.limits.observe(signal(status)));
            stream.limits.mark_exit();
            let outcome = stream.exited(code, false).await;
            assert_eq!(
                outcome,
                AgentOutcome::Failed {
                    exit_code: code,
                    error: ERR_CREDENTIAL_LIMIT
                }
            );
            let report = seen.terminal();
            assert_eq!(
                report.as_ref().and_then(|r| r.terminal_state),
                Some(JobState::Failed.into())
            );
            assert_eq!(
                report.as_ref().and_then(|r| r.error_class),
                Some(JobErrorClass::CredentialLimit.into())
            );
            let limits = report.map(|r| r.limits).unwrap_or_default();
            assert_eq!(limits.len(), 1);
        }
    }

    #[tokio::test]
    async fn an_exhausted_observation_before_a_clean_exit_succeeds_with_limits_and_no_class() {
        let seen = Seen::default();
        let job = job();
        let mut first = stream(&seen, &job);
        first.limits.bind();
        assert!(first.limits.observe(signal(LimitStatus::Exhausted)));
        first.limits.mark_exit();
        assert_eq!(first.exited(Some(0), false).await, AgentOutcome::Succeeded);
        assert!(seen.terminal().is_none());
        let carry = first.carry();
        drop(first);
        let mut second = Stream::new(&seen, &job, Duration::from_secs(5), carry, None, None);
        second.terminal(Terminal::succeeded(None, None, None)).await;
        let report = seen.terminal();
        assert_eq!(
            report.as_ref().and_then(|r| r.terminal_state),
            Some(JobState::Succeeded.into())
        );
        assert_eq!(report.as_ref().and_then(|r| r.error_class), None);
        let limits = report.map(|r| r.limits).unwrap_or_default();
        assert_eq!(limits.len(), 1);
        assert_eq!(
            limits.first().map(|l| l.status),
            Some(fleet_proto::v1::LimitStatus::Exhausted.into())
        );
    }

    #[tokio::test]
    async fn a_timeout_after_an_exhausted_observation_keeps_the_timeout_error() {
        let seen = Seen::default();
        let job = job();
        let mut stream = stream(&seen, &job);
        stream.limits.bind();
        assert!(stream.limits.observe(signal(LimitStatus::Exhausted)));
        stream.limits.mark_exit();
        assert_eq!(
            stream.exited(None, true).await,
            AgentOutcome::Failed {
                exit_code: None,
                error: ERR_TIMEOUT
            }
        );
        let report = seen.terminal();
        assert_eq!(report.as_ref().and_then(|r| r.error_class), None);
        assert_eq!(report.map(|r| r.limits.len()), Some(1));
    }

    #[tokio::test]
    async fn a_limit_failure_without_a_blocking_observation_sends_no_class() {
        let seen = Seen::default();
        let job = job();
        let mut stream = stream(&seen, &job);
        stream.limits.bind();
        assert!(stream.limits.observe(signal(LimitStatus::Warning)));
        let _ = stream.fail_limit(Some(1)).await;
        let report = seen.terminal();
        assert_eq!(report.as_ref().and_then(|r| r.error_class), None);
        assert_eq!(report.map(|r| r.limits.len()), Some(1));
    }

    #[tokio::test]
    async fn an_observation_after_exit_is_sent_without_a_class() {
        let seen = Seen::default();
        let job = job();
        let mut stream = stream(&seen, &job);
        stream.limits.bind();
        stream.limits.mark_exit();
        assert!(stream.limits.observe(signal(LimitStatus::Exhausted)));
        let outcome = stream.exited(Some(3), false).await;
        assert_eq!(
            outcome,
            AgentOutcome::Failed {
                exit_code: Some(3),
                error: ERR_EXIT
            }
        );
        let report = seen.terminal();
        assert_eq!(report.as_ref().and_then(|r| r.error_class), None);
        assert_eq!(report.map(|r| r.limits.len()), Some(1));
    }

    #[tokio::test]
    async fn a_warning_before_a_clean_exit_succeeds_and_no_report_carries_a_class() {
        let seen = Seen::default();
        let job = job();
        let mut stream = stream(&seen, &job);
        stream.limits.bind();
        assert!(stream.limits.observe(signal(LimitStatus::Warning)));
        stream.limits.mark_exit();
        assert_eq!(stream.exited(Some(0), false).await, AgentOutcome::Succeeded);
        assert!(seen.terminal().is_none());
    }

    #[tokio::test]
    async fn a_failure_with_no_observation_leaves_class_and_limits_unset() {
        let seen = Seen::default();
        let job = job();
        let mut stream = stream(&seen, &job);
        stream.limits.bind();
        stream.limits.mark_exit();
        let _ = stream.exited(Some(1), false).await;
        let report = seen.terminal();
        assert_eq!(report.as_ref().and_then(|r| r.error_class), None);
        assert_eq!(report.map(|r| r.limits.len()), Some(0));
    }

    #[tokio::test]
    async fn an_unbound_sink_reports_nothing_and_never_blocks() {
        let seen = Seen::default();
        let job = job();
        let mut stream = stream(&seen, &job);
        assert!(!stream.limits.observe(signal(LimitStatus::Exhausted)));
        stream.limits.mark_exit();
        let _ = stream.exited(Some(1), false).await;
        let report = seen.terminal();
        assert_eq!(report.as_ref().and_then(|r| r.error_class), None);
        assert_eq!(report.map(|r| r.limits.len()), Some(0));
    }

    #[tokio::test]
    async fn a_carried_sink_keeps_its_observations_into_the_next_stream() {
        let seen = Seen::default();
        let job = job();
        let mut first = stream(&seen, &job);
        first.limits.bind();
        assert!(first.limits.observe(signal(LimitStatus::Warning)));
        let carry = first.carry();
        drop(first);
        let mut second = Stream::new(&seen, &job, Duration::from_secs(5), carry, None, None);
        let _ = second.fail(None, ERR_EXIT).await;
        assert_eq!(seen.terminal().map(|r| r.limits.len()), Some(1));
    }
}
