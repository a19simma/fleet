//! The `fleet` command line client: job submission and inspection over gRPC.

pub mod ask;
pub mod auth;
pub mod batch;
pub mod box_backup;
pub mod box_cmd;
pub mod box_facts;
pub mod box_log;
pub mod box_token;
pub mod catalog;
pub mod config;
pub mod credential;
pub mod edit;
pub mod env;
pub mod exec;
pub mod host;
pub mod inline_review;
pub mod job_id;
pub mod layer;
pub mod list;
pub mod login;
pub mod login_fanout;
pub mod logs;
pub mod own_box;
pub mod patch;
mod pretty;
pub mod profile;
pub mod profile_apply;
pub mod profile_store;
pub mod profile_sync;
pub mod repo;
pub mod retro;
pub mod setup;
pub mod setup_token;
pub mod signin_link;
pub mod stats;
pub mod telemetry;
pub mod timing;
pub mod token_store;
pub mod trace;
pub mod watch;
pub mod work;

use std::fmt;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use fleet_core::LoginName;
use fleet_core::environment::EnvironmentName;
use fleet_core::text::{Cap, sanitise_lines, sanitise_text};
use fleet_proto::v1::fleet_asks_client::FleetAsksClient;
use fleet_proto::v1::fleet_batches_client::FleetBatchesClient;
use fleet_proto::v1::fleet_box_shell_client::FleetBoxShellClient;
use fleet_proto::v1::fleet_box_tokens_client::FleetBoxTokensClient;
use fleet_proto::v1::fleet_credentials_client::FleetCredentialsClient;
use fleet_proto::v1::fleet_edit_client::FleetEditClient;
use fleet_proto::v1::fleet_environments_client::FleetEnvironmentsClient;
use fleet_proto::v1::fleet_hosts_client::FleetHostsClient;
use fleet_proto::v1::fleet_identity_client::FleetIdentityClient;
use fleet_proto::v1::fleet_jobs_client::FleetJobsClient;
use fleet_proto::v1::fleet_layers_client::FleetLayersClient;
use fleet_proto::v1::fleet_logins_client::FleetLoginsClient;
use fleet_proto::v1::fleet_managed_boxes_client::FleetManagedBoxesClient;
use fleet_proto::v1::fleet_my_box_client::FleetMyBoxClient;
use fleet_proto::v1::fleet_own_box_client::FleetOwnBoxClient;
use fleet_proto::v1::fleet_profiles_client::FleetProfilesClient;
use fleet_proto::v1::fleet_query_client::FleetQueryClient;
use fleet_proto::v1::fleet_repos_client::FleetReposClient;
use fleet_proto::v1::fleet_retro_client::FleetRetroClient;
use fleet_proto::v1::fleet_work_client::FleetWorkClient;
use fleet_proto::v1::{
    CancelJobRequest, GetJobRequest, Job, JobState, ListJobsRequest, SubmitJobRequest,
};
use fleet_proto::{CredentialNotice, MAX_PROFILE_MESSAGE_BYTES};
use tonic::metadata::MetadataValue;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint};
use tonic::{Request, Status};
use trace::{Trace, TracedChannel};

pub use config::{Config, ConfigError};
use token_store::StoreSet;

const MAX_SERVER_TEXT: usize = 200;
const ELLIPSIS: char = '\u{2026}';

/// Time allowed to establish the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed for one request. Above the server's own 30 s limit.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
/// Interval between HTTP/2 keepalive pings.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// Time to wait for a keepalive ping to be acknowledged.
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest reply a client accepts. The server caps a transcript page at 4 MiB before framing.
const MAX_DECODE_BYTES: usize = 16 * 1024 * 1024;
/// Largest `--limit` the server honours.
const MAX_JOBS_LIMIT: u32 = 200;
/// Jobs shown when `--limit` is not given.
const DEFAULT_JOBS_LIMIT: u32 = 50;

/// Command line arguments.
#[derive(Debug, Parser)]
#[command(name = "fleet", version, about = "Fleet command line client")]
pub struct Cli {
    /// Server URL. Falls back to `FLEET_SERVER_URL`.
    #[arg(long, global = true)]
    pub server: Option<String>,
    /// Allow sending the token over plain http to a non-loopback host.
    #[arg(long, global = true)]
    pub insecure: bool,
    /// Print one timing line per step and RPC to stderr, and a total. Stdout stays unchanged.
    #[arg(long, global = true)]
    pub timing: bool,
    /// Like `--timing`, plus the command, server host, RPC path and HTTP status of each call.
    /// `FLEET_DEBUG=1` does the same. Tokens, headers and bodies are never printed.
    #[arg(long, global = true)]
    pub debug: bool,
    /// The subcommand to run.
    #[command(subcommand)]
    pub command: Command,
}

/// Agent names `--agent` accepts.
pub const AGENTS: [&str; 3] = ["claude", "codex", "kimi"];

/// The line `fleet submit --no-platform-layer` prints to stderr once the server accepted the Job.
pub const PLATFORM_OFF_WARNING: &str = "fleet: warning: the Platform layer is off for this Job. \
It runs without the shared Platform instructions, and the Job records platform=off.";

/// A subcommand.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// List every box and what it is doing.
    List,
    /// Open a shell in your box or in one of its running jobs. Needs a per-user API token.
    Exec(exec::ExecArgs),
    /// Submit a job and print its id.
    Submit {
        /// Repository the job works in: an https URL, or `owner/name`, which always means
        /// `https://github.com/owner/name`. Pass the https URL for any other host.
        #[arg(long)]
        repo: String,
        /// Ref the job branches from.
        #[arg(long)]
        base: String,
        /// Do not open a pull request when the job finishes.
        #[arg(long)]
        no_pr: bool,
        /// Key that makes a repeated submit return the same job.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Agent that runs the job: claude, codex or kimi. Empty means claude.
        #[arg(
            long,
            value_name = "AGENT",
            value_parser = AGENTS,
            help = "Agent that runs the job [default: claude]"
        )]
        agent: Option<String>,
        /// Environment to attach to the job, by name.
        #[arg(long, value_name = "NAME", conflicts_with = "no_env")]
        env: Option<String>,
        /// Attach no environment, even when a default binding exists.
        #[arg(long)]
        no_env: bool,
        /// Run the job without the Platform layer. Discouraged: prints a warning.
        #[arg(long)]
        no_platform_layer: bool,
        /// Claude login the job runs under. Without it the server picks your ready login with the
        /// fewest queued and running jobs, and a user with no login submits as before.
        #[arg(long, value_name = "NAME")]
        login: Option<String>,
        /// Profile to run the job under, by name. Without it the job runs under no profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Task prompt, or `-` to read it from stdin.
        prompt: String,
    },
    /// List jobs.
    Jobs {
        /// Only jobs in this state, for example `running`.
        #[arg(long)]
        state: Option<String>,
        /// Most jobs to show, 1 to 200.
        #[arg(long, default_value_t = DEFAULT_JOBS_LIMIT, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_JOBS_LIMIT)))]
        limit: u32,
    },
    /// Show one job.
    Status {
        /// Job id, in either case.
        #[arg(value_parser = job_id::parse)]
        id: String,
        /// Also list the job's tool calls.
        #[arg(long)]
        tools: bool,
    },
    /// Follow a job until it ends; exits 0 only on success.
    Watch {
        /// Job id, in either case.
        #[arg(value_parser = job_id::parse)]
        id: String,
    },
    /// Print a job transcript.
    Logs {
        /// Job id, in either case.
        #[arg(value_parser = job_id::parse)]
        id: String,
        /// Keep polling until the job ends; exit nonzero unless it succeeded.
        #[arg(short, long)]
        follow: bool,
        /// Print the stored stream-json lines unchanged instead of the readable view.
        #[arg(long)]
        raw: bool,
    },
    /// List, show and answer the Asks your Jobs wait on. Needs a per-user API token.
    Ask {
        #[command(subcommand)]
        /// The action.
        action: ask::AskAction,
    },
    /// Request cancellation of a job.
    Cancel {
        /// Job id, in either case.
        #[arg(value_parser = job_id::parse)]
        id: String,
    },
    /// Show job outcome and telemetry statistics.
    Stats {
        /// Window start: a duration such as `7d`, `24h` or `90m`, or a unix time in seconds.
        #[arg(long, default_value = "7d")]
        since: String,
        /// Only jobs for this repository.
        #[arg(long)]
        repo: Option<String>,
        /// Only jobs that ran on this box.
        #[arg(long = "box")]
        box_name: Option<String>,
        /// Group rows by this column. Without it one row covers every job.
        #[arg(long, value_enum)]
        by: Option<StatsBy>,
    },
    /// Show where the time of one job went.
    Timing {
        /// Job id, in either case.
        #[arg(value_parser = job_id::parse)]
        job: String,
        /// Also list the job's shell commands with their durations.
        #[arg(long)]
        commands: bool,
        /// Stream the live log of one shell command until it ends.
        #[arg(long, value_name = "COMMAND_ID", conflicts_with = "commands")]
        follow: Option<String>,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Compare the jobs of a batch, one column per profile.
    Batch {
        /// The batch action.
        #[command(subcommand)]
        action: BatchAction,
    },
    /// Manage the capabilities of users.
    #[command(name = "user")]
    UserCap {
        /// The user area.
        #[command(subcommand)]
        area: catalog::UserArea,
    },
    /// Create, list, show, share, unshare and edit named agent profiles.
    Profile {
        /// The profile action.
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Admin review commands.
    Admin {
        /// The admin action.
        #[command(subcommand)]
        action: inline_review::AdminAction,
    },
    /// Show and pull the Platform layer and your Box layers.
    Layer {
        /// The layer action.
        #[command(subcommand)]
        action: layer::LayerAction,
    },
    /// Store, list, delete and verify git credentials. Secrets are read from stdin.
    Credential {
        /// The credential action.
        #[command(subcommand)]
        action: credential::CredentialAction,
    },
    /// Sign in or out, and show which fleet user the configured token belongs to.
    Auth {
        /// The auth action.
        #[command(subcommand)]
        action: auth::AuthAction,
    },
    /// Add, list and remove git hosts. Removing and approving private hosts is for admins.
    Host {
        /// The host action.
        #[command(subcommand)]
        action: host::HostAction,
    },
    /// Add or show your own Managed Box (per-user API token). Create, delete and list boxes
    /// for any user (admin API token).
    #[command(name = "box")]
    BoxAdmin {
        /// The box action.
        #[command(subcommand)]
        action: box_cmd::BoxAction,
    },
    /// Issue, list and revoke per-box tokens. Needs a per-user API token.
    #[command(name = "box-token")]
    BoxToken {
        /// The box-token action.
        #[command(subcommand)]
        action: box_token::BoxTokenAction,
    },
    /// Add, list and remove the repositories you work on. Each add is checked with the forge.
    Repo {
        /// The repository action.
        #[command(subcommand)]
        action: repo::RepoAction,
    },
    /// Create, list, show and remove Environments, store secrets and edit setup scripts.
    Env {
        /// The environment action.
        #[command(subcommand)]
        action: env::EnvAction,
    },
    /// Manage Work projects, items, claims and Defers on the server.
    Work(work::WorkArgs),
    /// Open and close Retros and read the brief for a Work item.
    Retro(retro::RetroArgs),
    /// File, list and decide Improvements.
    Improvement(retro::ImprovementArgs),
    /// Record and list Pitfalls.
    Pitfall(retro::PitfallArgs),
    /// File, decide and apply suggested edits.
    Edit(edit::EditArgs),
}

/// A `fleet batch` action.
#[derive(Debug, Subcommand)]
pub enum BatchAction {
    /// Show one column per profile: outcome, cost, turns, times, tool figures and commands.
    Show {
        /// Batch id.
        id: String,
    },
    /// Submit one job per profile at a pinned commit and print the batch and job ids.
    Submit {
        /// Task prompt, or `-` to read it from stdin.
        #[arg(long)]
        prompt: String,
        /// Repository the jobs work in.
        #[arg(long)]
        repo: String,
        /// Commit the jobs start from: 40 lowercase hex characters.
        #[arg(long)]
        base: String,
        /// Profile names, comma separated: 1 to 16 distinct names.
        #[arg(long)]
        profiles: String,
        /// Key that makes a repeated submit return the same batch. A fresh key is used
        /// when it is absent.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Agent that runs every job: claude, codex or kimi. Empty means claude.
        #[arg(
            long,
            value_name = "AGENT",
            value_parser = AGENTS,
            help = "Agent that runs every job [default: claude]"
        )]
        agent: Option<String>,
        /// Apply each claiming Box's Box layer to the jobs. Off by default.
        #[arg(long)]
        with_box_layer: bool,
    },
}

/// A `fleet profile` action.
#[derive(Debug, Subcommand)]
pub enum ProfileAction {
    /// Store a profile from a JSON or TOML file or stdin; the same content keeps its version.
    /// The input may hold at most `MAX_PROFILE_JSON_BYTES` bytes.
    Create {
        /// Profile name: 1 to 64 characters of letters, digits, `_` and `-`.
        name: String,
        /// File holding the profile JSON, or TOML with `--toml`, or `-` to read it from stdin.
        #[arg(long)]
        file: String,
        /// Read the input as TOML. Only TOML may set `tools`, and saving them needs the
        /// `profile:tools` capability.
        #[arg(long)]
        toml: bool,
    },
    /// List every profile with its latest version, hash, owner and visibility.
    List,
    /// Show a profile: owner, visibility, authored prompt, content, version and hash.
    Show {
        /// Profile name, or `name@version` for a pinned version.
        target: String,
    },
    /// Share one of your profiles so every user can read it.
    Share {
        /// Profile name.
        name: String,
    },
    /// Make one of your shared profiles private again.
    Unshare {
        /// Profile name.
        name: String,
    },
    /// Set the authored prompt of a profile from a file or stdin. Saves a new version, or
    /// keeps the current one when nothing changes. Empty input clears the prompt.
    Prompt {
        /// Profile name.
        profile: String,
        /// File holding the prompt text, or `-` to read it from stdin: at most
        /// `MAX_PROMPT_TEXT_BYTES` bytes, no control characters but newline and tab.
        #[arg(long)]
        file: String,
    },
    /// Capture a Claude Code config directory into a new local profile. Prints dropped items.
    Capture {
        /// Local profile name: 1 to 64 of letters, digits, `.`, `_` and `-`.
        name: String,
        /// Target directory; `~/.claude` when absent. A relative path is resolved once.
        #[arg(long)]
        target: Option<PathBuf>,
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Print dropped items and the hash without storing.
        #[arg(long)]
        dry_run: bool,
    },
    /// List local profiles with `*` on the one active on the target.
    Local {
        /// Target directory; `~/.claude` when absent.
        #[arg(long)]
        target: Option<PathBuf>,
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Diff two local profiles, one against the live target, or the active one against it.
    Diff {
        /// Left local profile; the active one when absent.
        a: Option<String>,
        /// Right local profile; the live target when absent.
        b: Option<String>,
        /// Target directory; `~/.claude` when absent.
        #[arg(long)]
        target: Option<PathBuf>,
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Remove a local profile. The active one and a baseline need `--force`.
    Rm {
        /// Local profile name.
        name: String,
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Remove even the active profile or a baseline.
        #[arg(long)]
        force: bool,
        /// Print what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Upload a local profile, or every one but baselines and pulls, with the canonical JSON
    /// stored. Re-runs the secret check first; a refusal of a named profile sends nothing.
    Push(profile_sync::PushArgs),
    /// Download a server profile version, the latest of every readable one, or the version a
    /// Batch Job pins, verify its bytes, hash and contents, and store it under a local name.
    /// Does not apply it or any layer; a refusal stores nothing.
    Pull(profile_sync::PullArgs),
    /// Apply a local profile to the target. Refuses on drift unless told to capture or
    /// discard it; a profile from another origin or with allow rules needs `--trust`.
    Use(profile::local::UseArgs),
    /// Print the active local profile, its hash, origin, provenance and drifted paths.
    Current {
        /// Target directory; `~/.claude` when absent.
        #[arg(long)]
        target: Option<PathBuf>,
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Apply the baseline captured before the first `use` on the target.
    Restore(profile::local::RestoreArgs),
    /// Finish or roll back an interrupted switch on the target.
    Recover {
        /// Target directory; `~/.claude` when absent.
        #[arg(long)]
        target: Option<PathBuf>,
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Print what recovery would do and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete store objects no local profile, active pointer or switch journal refers to.
    Gc {
        /// Store root; beats `FLEET_PROFILE_STORE`.
        #[arg(long)]
        store: Option<PathBuf>,
        /// List the objects gc would delete and delete nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

/// A column `fleet stats` groups its rows by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum StatsBy {
    /// One row per repository.
    Repo,
    /// One row per box.
    Box,
    /// One row per job state.
    State,
    /// One row per UTC day.
    Day,
    /// One row per agent config bundle hash.
    BundleSha,
    /// One row per Claude Code version.
    ClaudeVersion,
    /// One row per model.
    Model,
}

/// A failure while running a command.
#[derive(Debug)]
pub enum CliError {
    /// Bad configuration.
    Config(ConfigError),
    /// Bad argument value.
    Usage(String),
    /// The connection could not be set up.
    Connect(String),
    /// The server answered with an error status.
    Rpc(Status),
    /// Reading input or writing output failed.
    Io(std::io::Error),
    /// A watched or followed job ended in a state other than succeeded.
    JobEnded(&'static str),
    /// The job exists but no timing report was stored for it.
    NoTimingReport,
    /// A credential command ended in a fixed notice. It holds no server text or input.
    Credential(CredentialNotice),
    /// A command was refused with fixed text that is not a credential notice.
    Refused(&'static str),
    /// A shell opened by `fleet exec` exited with this non-zero status.
    ShellExit(u8),
    /// A `fleet exec --command` run passed its time limit. Exit status 124.
    TimedOut,
    /// A `fleet exec --command` run passed its output limit. Exit status 125.
    OutputCapped,
    /// A shell ended without an exit status, for example when it was killed. Exit status 126.
    ShellKilled,
    /// The user interrupted a running command with SIGINT.
    Interrupted,
    /// A local conflict with fixed text: a held store lock, an existing name, the active ref
    /// or a Baseline.
    Conflict(&'static str),
    /// Refused content with fixed text: a secret, a cap, a symlink, a hostile path or a failed
    /// verification.
    Content(&'static str),
    /// `edit apply` refused or failed. The message is fixed text and scrubbed git output.
    Apply(String),
    /// The server issued a per-Box token and writing it to the output failed. The token is lost,
    /// so the error names its id for `fleet box-token revoke`.
    TokenNotDelivered {
        /// The id of the issued token.
        id: i64,
    },
}

impl CliError {
    /// Redacts the message of a server status. Without a scrubber no connection was opened,
    /// so the status is local and its message is fixed text.
    fn scrubbed(self, scrub: Option<&Scrub>) -> Self {
        match (self, scrub) {
            (Self::Rpc(status), Some(scrub)) => {
                Self::Rpc(Status::new(status.code(), scrub.text(status.message())))
            }
            (other, _) => other,
        }
    }

    /// Process exit code: 2 for usage and configuration errors, 3 for a job with no timing
    /// report, 4 for a local conflict, 5 for refused content, 130 for SIGINT, 1 for everything else.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Config(_) | Self::Usage(_) => 2,
            Self::NoTimingReport => 3,
            Self::Conflict(_) => 4,
            Self::Content(_) => 5,
            Self::ShellExit(code) => *code,
            Self::TimedOut => 124,
            Self::OutputCapped => 125,
            Self::ShellKilled => 126,
            Self::Interrupted => 130,
            Self::Connect(_)
            | Self::Rpc(_)
            | Self::Io(_)
            | Self::JobEnded(_)
            | Self::Apply(_)
            | Self::Refused(_)
            | Self::TokenNotDelivered { .. }
            | Self::Credential(_) => 1,
        }
    }
}

/// Redacts, strips, redacts, strips, keeping newline and tab: [`sanitise_lines`] without a cap.
///
/// The redact before the first strip matches a secret that itself holds a stripped character.
pub(crate) fn scrub(redactor: &fleet_core::Redactor, text: &str) -> String {
    sanitise_lines(redactor, text, Cap::Bytes(usize::MAX)).text
}

fn strip_lines(text: &str) -> String {
    scrub(&fleet_core::Redactor::new(None::<String>), text)
}

/// Scrubs server text of the client token. Every path that prints server-supplied job text
/// goes through one of these.
#[derive(Clone, Debug)]
pub struct Scrub {
    redactor: fleet_core::Redactor,
    secret: String,
}

impl Default for Scrub {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Scrub {
    /// A scrubber for `secret`. A secret [`fleet_core::Redactor`] ignores scrubs nothing. Every
    /// scrubber also masks a per-Box token by its shape.
    #[must_use]
    pub fn new(secret: Option<&str>) -> Self {
        let redactor = fleet_core::Redactor::new(secret.map(str::to_owned));
        let secret = if redactor.is_empty() {
            String::new()
        } else {
            secret.unwrap_or_default().to_owned()
        };
        Self {
            redactor: redactor.with_box_tokens(),
            secret,
        }
    }

    fn of(config: &Config) -> Self {
        let bearer = config.bearer();
        Self::new(bearer.strip_prefix("Bearer "))
    }

    pub(crate) fn redactor(&self) -> &fleet_core::Redactor {
        &self.redactor
    }

    /// Redacts, strips, redacts and strips `text` with no length cap, keeping newline and tab.
    #[must_use]
    pub fn text(&self, text: &str) -> String {
        scrub(&self.redactor, text)
    }

    /// Scrubs `text` and strips newline and tab too, for a field printed whole on one line.
    #[must_use]
    pub fn ident(&self, text: &str) -> String {
        sanitize(&self.text(text))
    }

    /// Scrubs a stored job id for display in lowercase.
    #[must_use]
    pub fn job_id(&self, id: &str) -> String {
        self.ident(&job_id::display(id))
    }

    /// Scrubs free-form `text` and cuts it to 200 characters.
    #[must_use]
    pub fn free(&self, text: &str) -> String {
        sanitize_free(&self.text(text))
    }

    /// Starts scrubbing one stream that arrives in pieces.
    #[must_use]
    pub fn stream(&self) -> ScrubStream<'_> {
        ScrubStream {
            scrub: self,
            tail: String::new(),
        }
    }

    fn held_len(&self, text: &str) -> usize {
        self.secret
            .char_indices()
            .skip(1)
            .map(|(at, _)| at)
            .filter(|at| text.ends_with(&self.secret[..*at]))
            .max()
            .unwrap_or(0)
            .max(box_token_hold(text))
    }
}

/// The length of the suffix of `text` that could be the start of a per-Box token: the prefix
/// and any hex digits after it, or a proper prefix of the prefix.
fn box_token_hold(text: &str) -> usize {
    const PREFIX: &str = fleet_core::BOX_TOKEN_PREFIX;
    let run = text
        .bytes()
        .rev()
        .take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        .count();
    if text[..text.len() - run].ends_with(PREFIX) {
        return run + PREFIX.len();
    }
    (1..PREFIX.len())
        .rev()
        .find(|n| text.ends_with(&PREFIX[..*n]))
        .unwrap_or(0)
}

/// Scrubs a stream piece by piece. A suffix that could start the token is held back until the
/// next piece or [`ScrubStream::finish`], so a token split across pieces is still redacted.
#[derive(Debug)]
pub struct ScrubStream<'a> {
    scrub: &'a Scrub,
    tail: String,
}

impl ScrubStream<'_> {
    /// Adds `text` and returns the part that is safe to print.
    ///
    /// Strips `text` before it redacts, so a secret that holds a hostile character is not
    /// matched here. A bearer token cannot hold one.
    pub fn push(&mut self, text: &str) -> String {
        let mut whole = std::mem::take(&mut self.tail);
        whole.push_str(&strip_lines(text));
        let hold = self.scrub.held_len(&whole);
        let split = whole.len() - hold;
        let (ready, kept) = whole.split_at(split);
        let redactor = &self.scrub.redactor;
        let ready_clean = redactor.redact_str(ready);
        let all = redactor.redact_str(&whole);
        if format!("{ready_clean}{kept}") == all {
            kept.clone_into(&mut self.tail);
            return strip_lines(&ready_clean);
        }
        let all = all.into_owned();
        let end = all
            .rfind(fleet_core::PLACEHOLDER)
            .map_or(0, |at| at + fleet_core::PLACEHOLDER.len());
        all[end..].clone_into(&mut self.tail);
        strip_lines(&all[..end])
    }

    /// Ends a stream the caller cut short. A held suffix that could start the token is dropped,
    /// because the rest of the token may have been cut off with the stream.
    pub fn finish_cut(&mut self) -> String {
        let tail = std::mem::take(&mut self.tail);
        let hold = self.scrub.held_len(&tail);
        self.scrub.text(&tail[..tail.len() - hold])
    }

    /// Returns the held text, scrubbed.
    pub fn finish(&mut self) -> String {
        let tail = std::mem::take(&mut self.tail);
        self.scrub.text(&tail)
    }
}

/// Strips hostile characters from server text. The text is not shortened.
pub fn sanitize(text: &str) -> String {
    sanitise_text(
        &fleet_core::Redactor::new(None::<String>),
        text,
        Cap::Bytes(usize::MAX),
    )
    .text
}

/// Strips hostile characters from free-form server text and cuts it to 200 characters,
/// ending with an ellipsis when it was cut.
pub fn sanitize_free(text: &str) -> String {
    let clean = sanitise_text(
        &fleet_core::Redactor::new(None::<String>),
        text,
        Cap::Chars(MAX_SERVER_TEXT),
    );
    let mut text = clean.text;
    if clean.cut {
        text.push(ELLIPSIS);
    }
    text
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(e) => write!(f, "{e}"),
            Self::Usage(m) | Self::Apply(m) => write!(f, "{m}"),
            Self::Refused(m) | Self::Conflict(m) | Self::Content(m) => f.write_str(m),
            Self::Connect(m) => write!(f, "cannot connect: {m}"),
            Self::Rpc(s) => write!(
                f,
                "server error {:?}: {}",
                s.code(),
                sanitize_free(s.message())
            ),
            Self::Io(e) => write!(f, "{e}"),
            Self::JobEnded(state) => write!(f, "job ended {state}"),
            Self::ShellExit(code) => write!(f, "shell exited with status {code}"),
            Self::TimedOut => f.write_str("the command did not finish within the time limit"),
            Self::OutputCapped => {
                f.write_str("the command output passed the size limit and was cut off")
            }
            Self::ShellKilled => f.write_str("the shell ended without an exit code"),
            Self::Interrupted => f.write_str("interrupted"),
            Self::NoTimingReport => write!(f, "no timing report for this job"),
            Self::Credential(notice) => f.write_str(notice.text()),
            Self::TokenNotDelivered { id } => write!(
                f,
                "box token {id} was issued but could not be written; revoke it with: fleet box-token revoke {id}"
            ),
        }
    }
}

impl std::error::Error for CliError {}

impl From<ConfigError> for CliError {
    fn from(e: ConfigError) -> Self {
        Self::Config(e)
    }
}

impl From<Status> for CliError {
    fn from(e: Status) -> Self {
        Self::Rpc(e)
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

type Client = FleetJobsClient<InterceptedService<TracedChannel, Bearer>>;
type QueryClient = FleetQueryClient<InterceptedService<TracedChannel, Bearer>>;

struct Session {
    trace: Trace,
    jobs: Client,
    query: QueryClient,
    profiles: profile::ProfilesClient,
    batches: batch::BatchesClient,
    credentials: credential::CredentialsClient,
    hosts: host::HostsClient,
    box_tokens: box_token::BoxTokensClient,
    managed_boxes: box_cmd::ManagedBoxesClient,
    my_box: box_cmd::MyBoxClient,
    own_boxes: own_box::OwnBoxClient,
    asks: ask::AsksClient,
    logins: box_cmd::LoginsClient,
    box_facts: box_facts::FactsClient,
    backups: box_backup::BackupsClient,
    box_logs: box_log::LogsClient,
    identity: auth::IdentityClient,
    repos: repo::ReposClient,
    work: work::WorkClient,
    retro: retro::RetroClient,
    edit: edit::EditClient,
    environments: env::EnvironmentsClient,
    shell: exec::ShellClient,
    layers: layer::LayersClient,
    inline: inline_review::InlineClient,
    scrub: Scrub,
}

/// Adds the bearer token to every request.
#[derive(Clone)]
pub struct Bearer(MetadataValue<tonic::metadata::Ascii>);

impl tonic::service::Interceptor for Bearer {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        request
            .metadata_mut()
            .insert("authorization", self.0.clone());
        Ok(request)
    }
}

async fn open_channel(
    config: &Config,
    timeouts: bool,
    trace: &Trace,
) -> Result<TracedChannel, CliError> {
    open_channel_with(config, timeouts, true, trace).await
}

async fn open_channel_with(
    config: &Config,
    timeouts: bool,
    request_timeout: bool,
    trace: &Trace,
) -> Result<TracedChannel, CliError> {
    let mut endpoint = Endpoint::from_shared(config.server.clone())
        .map_err(|e| CliError::Connect(e.to_string()))?;
    if timeouts {
        endpoint = endpoint
            .connect_timeout(CONNECT_TIMEOUT)
            .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
            .keep_alive_timeout(KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true);
        if request_timeout {
            endpoint = endpoint.timeout(REQUEST_TIMEOUT);
        }
    }
    if config.uses_tls() {
        let mut tls = ClientTlsConfig::new().with_webpki_roots();
        if let Some(path) = &config.ca_cert {
            let pem = std::fs::read(path)
                .map_err(|e| CliError::Connect(format!("{}: {e}", path.display())))?;
            tls = tls.ca_certificate(Certificate::from_pem(pem));
        }
        endpoint = endpoint
            .tls_config(tls)
            .map_err(|e| CliError::Connect(e.to_string()))?;
    }
    let channel = endpoint
        .connect()
        .await
        .map_err(|e| CliError::Connect(e.to_string()))?;
    trace.step("connect");
    Ok(TracedChannel::new(
        channel,
        trace.clone(),
        &trace::host_of(&config.server),
    ))
}

fn bearer(config: &Config) -> Result<Bearer, CliError> {
    let mut value = MetadataValue::try_from(config.bearer())
        .map_err(|_| CliError::Usage("token has invalid characters".into()))?;
    value.set_sensitive(true);
    Ok(Bearer(value))
}

/// The wire value of the submit environment choice: `-` for `--no-env`, the checked name for
/// `--env`, and empty when neither flag is given.
fn environment_field(name: Option<&str>, no_env: bool) -> Result<String, CliError> {
    if no_env {
        return Ok(fleet_proto::ENV_NONE.to_owned());
    }
    name.map_or_else(
        || Ok(String::new()),
        |raw| {
            EnvironmentName::new(raw)
                .map(|checked| checked.as_str().to_owned())
                .map_err(|err| CliError::Usage(err.to_string()))
        },
    )
}

fn parse_state(name: &str) -> Result<JobState, CliError> {
    let full = format!("JOB_STATE_{}", name.to_ascii_uppercase());
    JobState::from_str_name(&full)
        .filter(|s| *s != JobState::Unspecified)
        .ok_or_else(|| CliError::Usage(format!("unknown state {}", sanitize(name))))
}

fn state_name(job: &Job) -> &'static str {
    match JobState::try_from(job.state) {
        Ok(JobState::Unspecified) | Err(_) => "UNKNOWN",
        Ok(JobState::Queued) => "QUEUED",
        Ok(JobState::Running) => "RUNNING",
        Ok(JobState::Succeeded) => "SUCCEEDED",
        Ok(JobState::Failed) => "FAILED",
        Ok(JobState::Cancelled) => "CANCELLED",
        Ok(JobState::Lost) => "LOST",
    }
}

fn or_dash<T: fmt::Display>(value: Option<&T>) -> String {
    value.map_or_else(|| "-".into(), |v| sanitize(&v.to_string()))
}

fn ident_or_dash(scrub: &Scrub, value: Option<&String>) -> String {
    value.map_or_else(|| "-".into(), |v| scrub.ident(v))
}

fn free_or_dash(scrub: &Scrub, value: Option<&String>) -> String {
    value.map_or_else(|| "-".into(), |v| scrub.free(v))
}

fn require_success(job: &Job) -> Result<(), CliError> {
    if JobState::try_from(job.state) == Ok(JobState::Succeeded) {
        Ok(())
    } else {
        Err(CliError::JobEnded(state_name(job)))
    }
}

fn write_status(out: &mut impl Write, scrub: &Scrub, job: &Job) -> std::io::Result<()> {
    writeln!(out, "id: {}", scrub.job_id(&job.job_id))?;
    writeln!(out, "state: {}", state_name(job))?;
    writeln!(out, "phase: {}", scrub.ident(&job.phase))?;
    writeln!(
        out,
        "box: {}",
        ident_or_dash(scrub, Some(&job.r#box).filter(|name| !name.is_empty()))
    )?;
    writeln!(
        out,
        "login: {}",
        ident_or_dash(
            scrub,
            Some(&job.claude_login).filter(|name| !name.is_empty())
        )
    )?;
    if !job.queue_reason.is_empty() {
        writeln!(out, "queued: {}", scrub.free(&job.queue_reason))?;
    }
    writeln!(out, "branch: {}", ident_or_dash(scrub, job.branch.as_ref()))?;
    writeln!(out, "pr_url: {}", ident_or_dash(scrub, job.pr_url.as_ref()))?;
    writeln!(out, "exit_code: {}", or_dash(job.exit_code.as_ref()))?;
    writeln!(out, "error: {}", free_or_dash(scrub, job.error.as_ref()))?;
    if let Some(summary) = &job.summary {
        telemetry::write_summary(out, scrub, summary)?;
    }
    Ok(())
}

fn read_prompt(prompt: String, stdin: &mut impl Read) -> Result<String, CliError> {
    let text = if prompt == "-" {
        let mut buf = String::new();
        stdin.read_to_string(&mut buf)?;
        buf
    } else {
        prompt
    };
    if text.trim().is_empty() {
        return Err(CliError::Usage("prompt is empty".into()));
    }
    Ok(text)
}

struct Resolved {
    config: Config,
    scrub: Scrub,
    shadowed_login: bool,
    trace: Trace,
}

/// The outcome of resolving the flags and the variable lookup once per run. Every command and
/// the error scrubber share it, so the token is read once.
type Resolution = Result<Resolved, ConfigError>;

async fn resolve(
    server: Option<String>,
    insecure: bool,
    env: &config::EnvSnapshot,
    stores: &StoreSet,
    probe_shadow: bool,
    trace: Trace,
) -> Resolution {
    let lookup = |name: &str| env.get(name);
    let account = config::server_account(server.as_deref(), &lookup);
    let found = match &account {
        Some(account) => token_store::resolve_token(stores, env, account).await,
        None => None,
    };
    let config = Config::from_lookup_with(server, insecure, lookup, found)?;
    let shadowed_login = match &account {
        Some(account) if probe_shadow && config.token_source() == token_store::TokenSource::Env => {
            token_store::has_stored_login(stores, account).await
        }
        _ => false,
    };
    let scrub = Scrub::of(&config);
    Ok(Resolved {
        config,
        scrub,
        shadowed_login,
        trace,
    })
}

async fn session(env: &Resolution, timeouts: bool) -> Result<Session, CliError> {
    session_with(env, timeouts, true).await
}

async fn session_with(
    env: &Resolution,
    timeouts: bool,
    request_timeout: bool,
) -> Result<Session, CliError> {
    let resolved = env.as_ref().map_err(Clone::clone)?;
    let config = &resolved.config;
    if let Some(warning) = config.token_warning() {
        let _ = writeln!(std::io::stderr(), "fleet: warning: {warning}");
    }
    let channel = open_channel_with(config, timeouts, request_timeout, &resolved.trace).await?;
    let token = bearer(config)?;
    Ok(Session {
        scrub: resolved.scrub.clone(),
        trace: resolved.trace.clone(),
        jobs: FleetJobsClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        query: FleetQueryClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        profiles: FleetProfilesClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_PROFILE_MESSAGE_BYTES),
        batches: FleetBatchesClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        credentials: FleetCredentialsClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        hosts: FleetHostsClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        box_tokens: FleetBoxTokensClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        managed_boxes: FleetManagedBoxesClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        my_box: FleetMyBoxClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        own_boxes: FleetOwnBoxClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        asks: FleetAsksClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        logins: FleetLoginsClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        box_facts: fleet_proto::v1::fleet_box_facts_client::FleetBoxFactsClient::with_interceptor(
            channel.clone(),
            token.clone(),
        )
        .max_decoding_message_size(MAX_DECODE_BYTES),
        backups:
            fleet_proto::v1::fleet_box_backups_client::FleetBoxBackupsClient::with_interceptor(
                channel.clone(),
                token.clone(),
            )
            .max_decoding_message_size(MAX_DECODE_BYTES),
        box_logs: fleet_proto::v1::fleet_box_logs_client::FleetBoxLogsClient::with_interceptor(
            channel.clone(),
            token.clone(),
        )
        .max_decoding_message_size(MAX_DECODE_BYTES),
        identity: FleetIdentityClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        repos: FleetReposClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        work: FleetWorkClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        retro: FleetRetroClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        edit: FleetEditClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        layers: FleetLayersClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(layer::MAX_LAYER_REPLY_BYTES),
        inline: FleetProfilesClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(fleet_proto::MAX_INLINE_REPLY_BYTES),
        shell: FleetBoxShellClient::with_interceptor(channel.clone(), token.clone())
            .max_decoding_message_size(MAX_DECODE_BYTES),
        environments: FleetEnvironmentsClient::with_interceptor(channel, token)
            .max_decoding_message_size(MAX_DECODE_BYTES),
    })
}

async fn cancel(
    mut client: Client,
    scrub: &Scrub,
    id: String,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let job = client
        .cancel_job(CancelJobRequest { job_id: id })
        .await?
        .into_inner();
    writeln!(out, "{}\t{}", scrub.job_id(&job.job_id), state_name(&job))?;
    Ok(())
}

async fn list_jobs(
    client: &mut Client,
    scrub: &Scrub,
    state: Option<JobState>,
    limit: u32,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .list_jobs(ListJobsRequest {
            state: state.map(|s| s as i32),
            limit,
        })
        .await?
        .into_inner();
    for job in &reply.jobs {
        writeln!(
            out,
            "{}\t{}\t{}\t{}",
            scrub.job_id(&job.job_id),
            state_name(job),
            scrub.ident(&job.repo),
            scrub.ident(&job.phase)
        )?;
    }
    if usize::try_from(limit).is_ok_and(|n| n == reply.jobs.len()) {
        writeln!(
            out,
            "-- showing {limit} jobs, the limit; raise --limit to see more --"
        )?;
    }
    Ok(())
}

async fn run_batch(
    action: BatchAction,
    env: &Resolution,
    timeouts: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    match action {
        BatchAction::Submit {
            prompt,
            repo,
            base,
            profiles,
            idempotency_key,
            agent,
            with_box_layer,
        } => {
            let request = batch::prepare(
                batch::Submit {
                    prompt,
                    repo,
                    base,
                    profiles,
                    idempotency_key,
                    agent: agent.unwrap_or_default(),
                    with_box_layer,
                },
                stdin,
            )?;
            let mut session = session(env, timeouts).await?;
            batch::submit(&mut session.batches, &session.scrub, request, out).await
        }
        BatchAction::Show { id } => {
            let mut session = session(env, timeouts).await?;
            batch::show(
                &mut session.batches,
                &mut session.jobs,
                &session.scrub,
                id,
                out,
            )
            .await
        }
    }
}

async fn run_credential(
    action: credential::CredentialAction,
    env: &Resolution,
    timeouts: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    credential::no_stray(action.rest())?;
    match action {
        credential::CredentialAction::List { host, .. } => {
            let only = host.as_deref().map(credential::parse_host).transpose()?;
            let mut session = session(env, timeouts).await?;
            credential::list(&mut session.credentials, &session.scrub, only.as_ref(), out).await
        }
        credential::CredentialAction::Put { kind, host, .. } => {
            let kind = credential::parse_kind(&kind)?;
            let host = credential::put_host(kind, host.as_deref())?;
            let value = credential::read_secret(stdin)?;
            let mut session = session(env, timeouts).await?;
            credential::put(
                &mut session.credentials,
                &session.scrub,
                kind,
                &host,
                value,
                out,
            )
            .await
        }
        credential::CredentialAction::Delete { id, host, .. } => {
            let id = credential::parse_id(&id)?;
            let host = host.as_deref().map(credential::parse_host).transpose()?;
            let mut session = session(env, timeouts).await?;
            credential::delete(&mut session.credentials, id, host.as_ref(), out).await
        }
        credential::CredentialAction::Verify { id, .. } => {
            let id = credential::parse_id(&id)?;
            let mut session = session(env, timeouts).await?;
            credential::verify(&mut session.credentials, &session.scrub, id, out).await
        }
    }
}

async fn run_env(
    action: env::EnvAction,
    env: &Resolution,
    timeouts: bool,
    tty: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let call = action.prepare(stdin, tty)?;
    let mut session = session(env, timeouts).await?;
    env::execute(call, &mut session.environments, &session.scrub, out).await
}

async fn run_auth(
    action: auth::AuthAction,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let auth::AuthAction::Status { json } = action else {
        return Err(CliError::Refused("sign-in commands run before dispatch"));
    };
    if matches!(env, Err(ConfigError::Missing(name)) if *name == config::TOKEN_VAR) {
        return Err(CliError::Config(ConfigError::NotSignedIn));
    }
    if env.as_ref().is_ok_and(|resolved| resolved.shadowed_login) {
        let _ = writeln!(
            std::io::stderr(),
            "fleet: warning: {} overrides the stored login; unset it to use the stored login",
            config::TOKEN_VAR
        );
    }
    let mut session = match session(env, timeouts).await {
        Err(CliError::Connect(_)) => return Err(CliError::Refused(auth::UNREACHABLE)),
        other => other?,
    };
    let server = env
        .as_ref()
        .map_or("", |resolved| resolved.config.server.as_str());
    let source = env
        .as_ref()
        .map_or(token_store::TokenSource::Env, |resolved| {
            resolved.config.token_source()
        });
    auth::status(
        &mut session.identity,
        server,
        &session.scrub,
        json,
        source,
        out,
    )
    .await
}

async fn run_host(
    action: host::HostAction,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    action.no_stray()?;
    match action {
        host::HostAction::Add { host: text, .. } => {
            let name = host::parse_host(&text)?;
            let mut session = session(env, timeouts).await?;
            host::add(&mut session.hosts, &session.scrub, &name, out).await
        }
        host::HostAction::List { .. } => {
            let mut session = session(env, timeouts).await?;
            host::list(&mut session.hosts, &session.scrub, out).await
        }
        host::HostAction::Remove { host: text, .. } => {
            let name = host::parse_host(&text)?;
            let mut session = session(env, timeouts).await?;
            host::remove(&mut session.hosts, &name, out).await
        }
        host::HostAction::ApprovePrivate {
            host: text,
            addresses,
        } => {
            let name = host::parse_host(&text)?;
            let ips = host::parse_addresses(&addresses)?;
            let mut session = session(env, timeouts).await?;
            host::approve(&mut session.hosts, &session.scrub, &name, &ips, out).await
        }
        host::HostAction::RevokePrivate { host: text, .. } => {
            let name = host::parse_host(&text)?;
            let mut session = session(env, timeouts).await?;
            host::revoke(&mut session.hosts, &session.scrub, &name, out).await
        }
        host::HostAction::Requests { .. } => {
            let mut session = session(env, timeouts).await?;
            host::requests(&mut session.hosts, &session.scrub, out).await
        }
    }
}

fn parse_login(login: Option<&str>) -> Result<Option<LoginName>, CliError> {
    login
        .map(LoginName::new)
        .transpose()
        .map_err(|err| CliError::Usage(err.to_string()))
}

async fn run_box_logs(
    env: &Resolution,
    timeouts: bool,
    name: Option<String>,
    job: Option<String>,
    since: Option<String>,
    unit: Option<box_log::LogUnit>,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let since_seconds = since.as_deref().map(box_log::parse_span).transpose()?;
    let mut session = session(env, timeouts).await?;
    box_log::logs(
        &mut session.box_logs,
        &session.scrub,
        box_log::LogQuery {
            name,
            job,
            since_seconds: since_seconds.unwrap_or_default(),
            unit,
        },
        out,
    )
    .await
}

async fn run_box_logins(
    action: Option<box_cmd::LoginsAction>,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let mut session = session(env, timeouts).await?;
    match action {
        None => box_cmd::logins(&mut session.logins, &session.scrub, out).await,
        Some(box_cmd::LoginsAction::Remove { name, yes, force }) => {
            box_cmd::remove_login(&mut session.logins, &session.scrub, &name, yes, force, out).await
        }
        Some(box_cmd::LoginsAction::SetMode { name, mode }) => {
            login_fanout::set_mode(&mut session.logins, &session.scrub, &name, mode, out).await
        }
        Some(box_cmd::LoginsAction::Fanout {
            action: login_fanout::FanoutAction::Status,
        }) => login_fanout::status(&mut session.logins, &session.scrub, out).await,
    }
}

async fn run_box_admin(
    action: box_cmd::BoxAction,
    env: &Resolution,
    setup_token: Option<setup_token::SetupToken>,
    (timeouts, tty): (bool, bool),
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    match action {
        box_cmd::BoxAction::Add { name } => {
            let mut session = session(env, timeouts).await?;
            box_cmd::add(&mut session.my_box, &session.scrub, name, out).await
        }
        box_cmd::BoxAction::Setup {
            name,
            box_name,
            no_smoke,
            login,
            repo,
            base,
            ..
        } => {
            let options = setup::Options {
                name,
                box_name,
                smoke: !no_smoke,
                login: parse_login(login.as_deref())?,
                repo,
                base,
                interactive: tty,
                token: setup_token,
            };
            let session = session_with(env, timeouts, false).await?;
            Box::pin(setup::command(
                session,
                options,
                (tty, timeouts),
                stdin,
                out,
            ))
            .await
        }
        box_cmd::BoxAction::Status => {
            let mut session = session(env, timeouts).await?;
            box_cmd::status(&mut session.my_box, &session.scrub, out).await
        }
        box_cmd::BoxAction::Own { action } => run_own_box(action, env, timeouts, out).await,
        box_cmd::BoxAction::Logins { action } => run_box_logins(action, env, timeouts, out).await,
        box_cmd::BoxAction::Facts { name, json } => {
            let mut session = session(env, timeouts).await?;
            box_facts::facts(
                &mut session.box_facts,
                &session.scrub,
                name.as_deref(),
                json,
                out,
            )
            .await
        }
        box_cmd::BoxAction::Logs {
            name,
            job,
            since,
            unit,
        } => run_box_logs(env, timeouts, name, job, since, unit, out).await,
        box_cmd::BoxAction::Backup { name, action } => {
            run_box_backup(name, action, env, timeouts, out).await
        }
        box_cmd::BoxAction::Restore { name, from, yes } => {
            run_box_restore(name, (&from, yes), env, timeouts, out).await
        }
        box_cmd::BoxAction::Create { user } => {
            let user_id = box_cmd::parse_id("for", &user)?;
            let mut session = session(env, timeouts).await?;
            box_cmd::create(&mut session.managed_boxes, &session.scrub, user_id, out).await
        }
        box_cmd::BoxAction::Delete { id } => {
            let id = box_cmd::parse_id("id", &id)?;
            let mut session = session(env, timeouts).await?;
            box_cmd::delete(&mut session.managed_boxes, &session.scrub, id, out).await
        }
        box_cmd::BoxAction::List => {
            let mut session = session(env, timeouts).await?;
            box_cmd::list(&mut session.managed_boxes, &session.scrub, out).await
        }
    }
}

async fn run_box_restore(
    name: Option<String>,
    (from, yes): (&str, bool),
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let from = box_backup::Source::parse(from)?;
    let mut session = session_with(env, timeouts, false).await?;
    let target = box_backup::target(
        &mut session.my_box,
        &session.scrub,
        name.as_deref(),
        box_backup::no_box(),
    )
    .await?;
    box_backup::restore(
        &mut session.backups,
        &session.scrub,
        target,
        (from, yes),
        out,
    )
    .await
}

async fn run_box_backup(
    name: Option<String>,
    action: Option<box_backup::BackupAction>,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let mut session = session_with(env, timeouts, false).await?;
    let name = match &action {
        None => name,
        Some(box_backup::BackupAction::List { name }) => name.clone(),
        Some(box_backup::BackupAction::Purge { name, .. }) => Some(name.clone()),
    };
    let target = box_backup::target(
        &mut session.my_box,
        &session.scrub,
        name.as_deref(),
        box_backup::no_box(),
    )
    .await?;
    let (client, scrub) = (&mut session.backups, &session.scrub);
    match action {
        None => box_backup::backup(client, scrub, target, out).await,
        Some(box_backup::BackupAction::List { .. }) => {
            box_backup::list(client, scrub, target, out).await
        }
        Some(box_backup::BackupAction::Purge { yes, .. }) => {
            box_backup::purge(client, scrub, target, yes, out).await
        }
    }
}

async fn run_own_box(
    action: own_box::OwnBoxAction,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let server = env.as_ref().map_err(Clone::clone)?.config.server.clone();
    let mut session = session(env, timeouts).await?;
    match action {
        own_box::OwnBoxAction::Add { label } => {
            own_box::add(&mut session.own_boxes, &session.scrub, &server, label, out).await
        }
        own_box::OwnBoxAction::List => {
            own_box::list(&mut session.own_boxes, &session.scrub, out).await
        }
        own_box::OwnBoxAction::Remove { name } => {
            own_box::remove(&mut session.own_boxes, &session.scrub, &name, out).await
        }
    }
}

async fn run_box_token(
    action: box_token::BoxTokenAction,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    match action {
        box_token::BoxTokenAction::Issue {
            box_name,
            label,
            ttl_days,
        } => {
            let args = box_token::parse_issue(&box_name, label.as_deref(), ttl_days.as_deref())?;
            let mut session = session(env, timeouts).await?;
            box_token::issue(&mut session.box_tokens, &session.scrub, args, out).await
        }
        box_token::BoxTokenAction::List => {
            let mut session = session(env, timeouts).await?;
            let now = stats::now_seconds();
            box_token::list(&mut session.box_tokens, &session.scrub, now, out).await
        }
        box_token::BoxTokenAction::Revoke { id } => {
            let id = box_token::parse_id(&id)?;
            let mut session = session(env, timeouts).await?;
            box_token::revoke(&mut session.box_tokens, id, out).await
        }
    }
}

async fn run_repo(
    action: repo::RepoAction,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    repo::no_stray(action.rest())?;
    match action {
        repo::RepoAction::List { .. } => {
            let mut session = session(env, timeouts).await?;
            repo::list(&mut session.repos, &session.scrub, out).await
        }
        repo::RepoAction::Add { repo: text, .. } => {
            let parsed = repo::parse_ref(&text)?;
            let mut session = session(env, timeouts).await?;
            repo::add(&mut session.repos, &session.scrub, &parsed, out).await
        }
        repo::RepoAction::Remove { repo: text, .. } => {
            let (host, path) = repo::locate_ref(&text)?;
            let mut session = session(env, timeouts).await?;
            repo::remove(&mut session.repos, host, path, out).await
        }
    }
}

async fn run_work(
    args: work::WorkArgs,
    env: &Resolution,
    timeouts: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let call = args.prepare(stdin)?;
    let mut session = session(env, timeouts).await?;
    work::execute(call, &mut session.work, &session.scrub, out).await
}

async fn run_family(
    command: Command,
    env: &Resolution,
    timeouts: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let call = match command {
        Command::Retro(args) => args.prepare()?,
        Command::Improvement(args) => args.prepare()?,
        Command::Pitfall(args) => args.prepare()?,
        Command::Edit(args) => {
            let call = args.prepare(stdin)?;
            let mut session = session(env, timeouts).await?;
            return edit::execute(call, &mut session.edit, &session.scrub, out).await;
        }
        _ => return Ok(()),
    };
    let mut session = session(env, timeouts).await?;
    retro::execute(call, &mut session.retro, &session.scrub, out).await
}

async fn run_push(
    args: &profile_sync::PushArgs,
    env: &Resolution,
    local: &profile::local::LocalEnv,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let plan = profile_sync::prepare(args, local)?;
    if args.dry_run {
        return profile_sync::print_dry_run(&plan, out);
    }
    let session = session(env, timeouts).await?;
    let mut client = session.profiles;
    profile_sync::push(&mut client, &session.scrub, plan, out).await
}

async fn run_pull(
    args: &profile_sync::PullArgs,
    env: &Resolution,
    local: &profile::local::LocalEnv,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let server = env
        .as_ref()
        .map(|r| r.config.server.clone())
        .unwrap_or_default();
    if args.all {
        let store = profile_sync::all::prepare(args, local)?;
        let session = session(env, timeouts).await?;
        return profile_sync::all::pull_all(session.profiles, &server, &store, args.dry_run, out)
            .await;
    }
    if args.from_batch.is_some() {
        let prepared = profile_sync::batch::prepare(args, local)?;
        let mut session = session(env, timeouts).await?;
        return profile_sync::batch::pull(
            session.profiles,
            &mut session.batches,
            &mut session.jobs,
            &server,
            prepared,
            args.dry_run,
            out,
        )
        .await;
    }
    let prepared = profile_sync::pull::prepare(args, local)?;
    let session = session(env, timeouts).await?;
    profile_sync::pull::pull(session.profiles, &server, prepared, args.dry_run, out).await
}

async fn run_layer(
    action: layer::LayerAction,
    env: &Resolution,
    local: &profile::local::LocalEnv,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    match action {
        layer::LayerAction::Show(args) => {
            let request = layer::request(&args.which)?;
            let mut session = session(env, timeouts).await?;
            layer::show(&mut session.layers, &session.scrub, &request, out).await
        }
        layer::LayerAction::Pull(args) => {
            let prepared = layer::prepare(&args, local)?;
            let server = env
                .as_ref()
                .map(|r| r.config.server.clone())
                .unwrap_or_default();
            let mut session = session(env, timeouts).await?;
            layer::pull(&mut session.layers, &server, prepared, out).await
        }
    }
}

async fn run_admin(
    action: inline_review::AdminAction,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let inline_review::AdminAction::Inline(action) = action;
    inline_review::check(&action)?;
    let mut session = session(env, timeouts).await?;
    match action {
        inline_review::InlineAction::List => {
            inline_review::list(&mut session.inline, &session.scrub, out).await
        }
        inline_review::InlineAction::Show(args) => {
            inline_review::show(&mut session.inline, &session.scrub, &args, out).await
        }
    }
}

#[expect(clippy::too_many_lines, reason = "one dispatch arm per profile verb")]
async fn run_profile(
    action: ProfileAction,
    env: &Resolution,
    local: &profile::local::LocalEnv,
    timeouts: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    match action {
        ProfileAction::Capture {
            name,
            target,
            store,
            dry_run,
        } => {
            let args = profile::local::CaptureArgs {
                name,
                target,
                store,
                dry_run,
            };
            profile::local::capture(&args, local, out)
        }
        ProfileAction::Local {
            target,
            store,
            json,
        } => profile::local::local(target.as_deref(), store.as_deref(), json, local, out),
        ProfileAction::Diff {
            a,
            b,
            target,
            store,
        } => profile::local::diff(
            &profile::local::DiffArgs {
                a,
                b,
                target,
                store,
            },
            local,
            out,
        ),
        ProfileAction::Rm {
            name,
            store,
            force,
            dry_run,
        } => profile::local::rm(&name, store.as_deref(), force, dry_run, local, out),
        ProfileAction::Gc { store, dry_run } => {
            profile::local::gc(store.as_deref(), dry_run, local, out)
        }
        ProfileAction::Use(args) => profile::local::use_ref(&args, local, out),
        ProfileAction::Restore(args) => profile::local::restore(&args, local, out),
        ProfileAction::Current { target, store } => {
            profile::local::current(target.as_deref(), store.as_deref(), local, out)
        }
        ProfileAction::Recover {
            target,
            store,
            dry_run,
        } => profile::local::recover(target.as_deref(), store.as_deref(), dry_run, local, out),
        ProfileAction::Push(args) => run_push(&args, env, local, timeouts, out).await,
        ProfileAction::Pull(args) => Box::pin(run_pull(&args, env, local, timeouts, out)).await,
        ProfileAction::Create { name, file, toml } => {
            let content = profile::read_source(&file, stdin)?;
            let session = session(env, timeouts).await?;
            let mut client = session.profiles;
            profile::create(&mut client, &session.scrub, name, content, toml, out).await
        }
        ProfileAction::List => {
            let session = session(env, timeouts).await?;
            let mut client = session.profiles;
            profile::list(&mut client, &session.scrub, out).await
        }
        ProfileAction::Show { target } => {
            let (name, version) = profile::split_target(&target)?;
            let session = session(env, timeouts).await?;
            let mut client = session.profiles;
            profile::show(&mut client, &session.scrub, name.to_owned(), version, out).await
        }
        ProfileAction::Share { name } => {
            let session = session(env, timeouts).await?;
            let mut client = session.profiles;
            profile::set_shared(&mut client, &session.scrub, name, true, out).await
        }
        ProfileAction::Unshare { name } => {
            let session = session(env, timeouts).await?;
            let mut client = session.profiles;
            profile::set_shared(&mut client, &session.scrub, name, false, out).await
        }
        ProfileAction::Prompt {
            profile: name,
            file,
        } => {
            let text = profile::read_prompt(&file, stdin)?;
            let session = session(env, timeouts).await?;
            let mut client = session.profiles;
            profile::edit(
                &mut client,
                &session.scrub,
                name,
                |content| profile::set_prompt(content, text.clone()),
                out,
            )
            .await
        }
    }
}

/// Runs a parsed command, reading a `-` prompt from `stdin` and writing results to `out`.
///
/// # Errors
/// Returns [`CliError`] on bad configuration, connection failure, a server error status
/// or an input or output failure.
pub async fn run(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    run_with(cli, lookup, true, stdin, out).await
}

async fn run_timing(
    job: &str,
    commands: bool,
    follow: Option<String>,
    json: bool,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    if let Some(c) = &follow {
        timing::check_command_id(c)?;
    }
    let session = session(env, timeouts).await?;
    let scrub = session.scrub;
    let mut client = session.jobs;
    match follow {
        Some(c) => timing::follow(&mut client, job, &c, json, &scrub, out).await,
        None if commands => {
            timing::list_commands(&mut client, scrub.redactor(), job, json, out).await
        }
        None => timing::show(&mut client, scrub.redactor(), job, json, out).await,
    }
}

/// Like [`run`], with request timeouts and keepalive pings switched by `timeouts`.
///
/// Test seam for paused-time tests over real sockets. Not part of the stable interface.
///
/// # Errors
/// Returns [`CliError`] on the same conditions as [`run`].
#[doc(hidden)]
pub async fn run_with(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    timeouts: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    run_with_color(cli, lookup, timeouts, false, stdin, out).await
}

/// Whether output may carry color: `tty` says stdout is a terminal and `no_color` is the value
/// of `NO_COLOR`. Only the binary reads the environment, the renderer takes the result.
#[must_use]
pub fn color_wanted(tty: bool, no_color: Option<&str>) -> bool {
    tty && no_color.is_none_or(str::is_empty)
}

/// Like [`run_with`], with color in the readable `logs` view switched by `color`.
///
/// Test seam and the binary's entry point. Not part of the stable interface.
///
/// # Errors
/// Returns [`CliError`] on the same conditions as [`run`].
#[doc(hidden)]
pub async fn run_with_color(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    timeouts: bool,
    color: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    run_with_tty(cli, lookup, timeouts, color, false, stdin, out).await
}

/// Like [`run_with_color`], with `tty` saying whether `stdin` is a terminal.
///
/// Test seam and the binary's entry point. A terminal on stdin needs an explicit `-` for
/// `env secret put`. Not part of the stable interface.
///
/// # Errors
/// Returns [`CliError`] on the same conditions as [`run`].
#[doc(hidden)]
pub async fn run_with_tty(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    timeouts: bool,
    color: bool,
    tty: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let stores = StoreSet::system(config::token_path(&lookup));
    let flags = Flags {
        timeouts,
        color,
        tty,
    };
    run_flags(
        cli,
        lookup,
        &stores,
        &login::LoginSeams::system(),
        (flags, None),
        stdin,
        out,
    )
    .await
}

/// Like [`run_with`], with the token stores injected instead of the OS keychain and the token
/// file.
///
/// Test seam. Not part of the stable interface.
///
/// # Errors
/// Returns [`CliError`] on the same conditions as [`run`].
#[doc(hidden)]
pub async fn run_with_stores(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    stores: &StoreSet,
    timeouts: bool,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let flags = Flags {
        timeouts,
        color: false,
        tty: false,
    };
    run_flags(
        cli,
        lookup,
        stores,
        &login::LoginSeams::system(),
        (flags, None),
        stdin,
        out,
    )
    .await
}

/// Like [`run_with_stores`], with the browser and the length of a server second injected for
/// `fleet auth login`.
///
/// Test seam. Not part of the stable interface.
///
/// # Errors
/// Returns [`CliError`] on the same conditions as [`run`].
#[doc(hidden)]
pub async fn run_with_seams(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    stores: &StoreSet,
    seams: &login::LoginSeams,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let flags = Flags {
        timeouts: false,
        color: false,
        tty: false,
    };
    run_flags(
        cli,
        lookup,
        stores,
        seams,
        (flags, None),
        &mut std::io::empty(),
        out,
    )
    .await
}

/// Like [`run_with`], with the `--timing` and `--debug` lines written to `sink` instead of
/// stderr.
///
/// Test seam. Not part of the stable interface.
///
/// # Errors
/// Returns [`CliError`] on the same conditions as [`run`].
#[doc(hidden)]
pub async fn run_with_trace(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    sink: trace::Buffer,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let stores = StoreSet::system(config::token_path(&lookup));
    let flags = Flags {
        timeouts: false,
        color: false,
        tty: false,
    };
    run_flags(
        cli,
        lookup,
        &stores,
        &login::LoginSeams::system(),
        (flags, Some(sink)),
        stdin,
        out,
    )
    .await
}

async fn run_flags(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    stores: &StoreSet,
    seams: &login::LoginSeams,
    (flags, sink): (Flags, Option<trace::Buffer>),
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let level =
        trace::Level::from_flags(cli.timing, cli.debug, lookup(trace::DEBUG_VAR).as_deref());
    let trace = Trace::new(level, sink);
    if level == trace::Level::Debug {
        let name: String = format!("{:?}", cli.command)
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect();
        trace.command(&name);
    }
    let result = run_traced(cli, lookup, (stores, seams), (flags, &trace), stdin, out).await;
    trace.finish();
    result
}

async fn run_traced(
    cli: Cli,
    lookup: impl Fn(&str) -> Option<String>,
    (stores, seams): (&StoreSet, &login::LoginSeams),
    (flags, trace): (Flags, &Trace),
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let Cli {
        server,
        insecure,
        command,
        ..
    } = cli;
    let local = profile::local::LocalEnv::from_lookup(&lookup);
    let snapshot = config::EnvSnapshot::capture(&lookup);
    let setup_token = box_setup_token(&command, &lookup, flags.tty, stdin)?;
    drop(lookup);
    let opted_out = snapshot.no_keychain()?
        || matches!(
            command,
            Command::Auth {
                action: auth::AuthAction::Login {
                    no_keychain: true,
                    ..
                }
            }
        );
    let without_keychain;
    let stores = if opted_out {
        without_keychain = stores.clone().without_keychain();
        &without_keychain
    } else {
        stores
    };
    let probe_shadow = matches!(
        command,
        Command::Auth {
            action: auth::AuthAction::Status { .. }
        }
    );
    if probe_shadow && opted_out {
        let _ = writeln!(std::io::stderr(), "{}", auth::KEYCHAIN_IGNORED);
    }
    if let Command::Auth { action } = &command {
        let ctx = login::Context {
            server: server.clone(),
            insecure,
            env: &snapshot,
            stores,
            seams,
            timeouts: flags.timeouts,
            trace: trace.clone(),
        };
        match action {
            auth::AuthAction::Login {
                device, loopback, ..
            } => {
                let forced = match (device, loopback) {
                    (true, _) => Some(login::Method::Device),
                    (_, true) => Some(login::Method::Loopback),
                    _ => None,
                };
                return login::login(forced, &ctx, out)
                    .await
                    .map_err(|e| e.scrubbed(None));
            }
            auth::AuthAction::Logout => {
                return login::logout(&ctx, out).await.map_err(|e| e.scrubbed(None));
            }
            auth::AuthAction::Status { .. } => {}
        }
    }
    let env = resolve(
        server,
        insecure,
        &snapshot,
        stores,
        probe_shadow,
        trace.clone(),
    )
    .await;
    trace.step("token load");
    Box::pin(dispatch(
        command,
        &env,
        (&local, setup_token),
        flags,
        stdin,
        out,
    ))
    .await
    .map_err(|e| e.scrubbed(env.as_ref().ok().map(|resolved| &resolved.scrub)))
}

fn box_setup_token(
    command: &Command,
    lookup: &impl Fn(&str) -> Option<String>,
    tty: bool,
    stdin: &mut impl Read,
) -> Result<Option<setup_token::SetupToken>, CliError> {
    let Command::BoxAdmin {
        action:
            box_cmd::BoxAction::Setup {
                token_env,
                token_stdin,
                token,
                ..
            },
    } = command
    else {
        return Ok(None);
    };
    if token.is_some() {
        return Err(CliError::Refused(setup_token::TOKEN_ARGV));
    }
    if *token_stdin && tty {
        return Err(CliError::Refused(setup_token::TOKEN_STDIN_TERMINAL));
    }
    match (token_env, token_stdin) {
        (Some(name), _) => setup_token::SetupToken::from_env(name, lookup).map(Some),
        (None, true) => setup_token::SetupToken::from_reader(stdin).map(Some),
        (None, false) => Ok(None),
    }
}

async fn run_logs(
    env: &Resolution,
    timeouts: bool,
    color: bool,
    (id, follow, raw): (String, bool, bool),
    out: &mut impl Write,
) -> Result<(), CliError> {
    let session = session(env, timeouts).await?;
    let view = logs::View::new(raw, color);
    logs::logs(&session.jobs, &session.scrub, id, follow, view, out).await
}

#[derive(Debug, Clone, Copy)]
struct Flags {
    timeouts: bool,
    color: bool,
    tty: bool,
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per command; each arm only routes to its module"
)]
async fn dispatch(
    command: Command,
    env: &Resolution,
    (local, setup_token): (&profile::local::LocalEnv, Option<setup_token::SetupToken>),
    flags: Flags,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let Flags {
        timeouts,
        color,
        tty,
    } = flags;
    match command {
        Command::List => {
            let mut session = session(env, timeouts).await?;
            list::list(&mut session, out).await?;
        }
        Command::Watch { id } => {
            let mut session = session(env, timeouts).await?;
            watch::watch(&mut session.jobs, &session.scrub, &id, out).await?;
        }
        Command::Exec(args) => {
            let mut session = session_with(env, timeouts, false).await?;
            let deadline = timeouts.then_some(REQUEST_TIMEOUT);
            exec::command(
                args,
                &mut session.shell,
                &session.scrub,
                (tty, deadline),
                (stdin, out),
            )
            .await?;
        }
        Command::Submit {
            repo,
            base,
            no_pr,
            idempotency_key,
            agent,
            env: environment,
            no_env,
            no_platform_layer,
            login,
            profile,
            prompt,
        } => {
            let environment = environment_field(environment.as_deref(), no_env)?;
            let given = repo;
            let repo = repo::expand_short(&given)?;
            let choice = box_cmd::LoginChoice::from_flags(login.as_deref(), agent.as_deref())?;
            let prompt = read_prompt(prompt, stdin)?;
            let session = session(env, timeouts).await?;
            let scrub = session.scrub;
            let mut logins = session.logins;
            let (mut own_boxes, mut my_box) = (session.own_boxes, session.my_box);
            let claude_login = box_cmd::submit_login(&mut logins, &choice).await?;
            let requested_login = claude_login.clone();
            let mut client = session.jobs;
            let job = client
                .submit_job(SubmitJobRequest {
                    idempotency_key: idempotency_key.unwrap_or_else(batch::fresh_key),
                    prompt,
                    repo: repo.clone(),
                    base_ref: base,
                    open_pr: !no_pr,
                    agent: agent.unwrap_or_default(),
                    profile: profile.unwrap_or_default(),
                    environment,
                    platform_off: no_platform_layer,
                    claude_login,
                })
                .await
                .map_err(|status| repo::explain_short(&given, &repo, status.into()))?
                .into_inner();
            if no_platform_layer {
                let _ = writeln!(std::io::stderr(), "{PLATFORM_OFF_WARNING}");
            }
            writeln!(out, "{}", scrub.job_id(&job.job_id))?;
            box_cmd::check_job_login(&requested_login, &job, &scrub, &mut std::io::stderr())?;
            own_box::warn_if_offline(
                &mut own_boxes,
                &mut my_box,
                !requested_login.is_empty(),
                &mut std::io::stderr(),
            )
            .await;
        }
        Command::Jobs { state, limit } => {
            let state = state.as_deref().map(parse_state).transpose()?;
            let session = session(env, timeouts).await?;
            let scrub = session.scrub;
            let mut client = session.jobs;
            list_jobs(&mut client, &scrub, state, limit, out).await?;
        }
        Command::Status { id, tools } => {
            let session = session(env, timeouts).await?;
            let scrub = session.scrub;
            let mut client = session.jobs;
            let job = client
                .get_job(GetJobRequest { job_id: id.clone() })
                .await?
                .into_inner();
            write_status(out, &scrub, &job)?;
            if tools {
                telemetry::write_tools(&mut client, &scrub, &id, out).await?;
            }
        }
        Command::Logs { id, follow, raw } => {
            run_logs(env, timeouts, color, (id, follow, raw), out).await?;
        }
        Command::Stats {
            since,
            repo,
            box_name,
            by,
        } => {
            let since = stats::parse_since(&since, stats::now_seconds())?;
            let session = session(env, timeouts).await?;
            let mut client = session.jobs;
            stats::stats(&mut client, &session.scrub, since, repo, box_name, by, out).await?;
        }
        Command::Timing {
            job,
            commands,
            follow,
            json,
        } => {
            run_timing(&job, commands, follow, json, env, timeouts, out).await?;
        }
        Command::UserCap { area } => {
            Box::pin(catalog::run_user(area, env, timeouts, out)).await?;
        }
        Command::Batch { action } => {
            run_batch(action, env, timeouts, stdin, out).await?;
        }
        Command::Profile { action } => {
            Box::pin(run_profile(action, env, local, timeouts, stdin, out)).await?;
        }
        Command::Layer { action } => run_layer(action, env, local, timeouts, out).await?,
        Command::Admin { action } => run_admin(action, env, timeouts, out).await?,
        Command::Credential { action } => run_credential(action, env, timeouts, stdin, out).await?,
        Command::Env { action } => run_env(action, env, timeouts, tty, stdin, out).await?,
        Command::Auth { action } => run_auth(action, env, timeouts, out).await?,
        Command::Host { action } => run_host(action, env, timeouts, out).await?,
        Command::BoxAdmin { action } => {
            Box::pin(run_box_admin(
                action,
                env,
                setup_token,
                (timeouts, tty),
                stdin,
                out,
            ))
            .await?;
        }
        Command::BoxToken { action } => run_box_token(action, env, timeouts, out).await?,
        Command::Repo { action } => run_repo(action, env, timeouts, out).await?,
        Command::Work(args) => run_work(args, env, timeouts, stdin, out).await?,
        family @ (Command::Retro(_)
        | Command::Improvement(_)
        | Command::Pitfall(_)
        | Command::Edit(_)) => run_family(family, env, timeouts, stdin, out).await?,
        Command::Ask { action } => {
            let mut session = session(env, timeouts).await?;
            match action {
                ask::AskAction::List { state, json } => {
                    ask::list(&mut session.asks, &session.scrub, &state, json, out).await?;
                }
                ask::AskAction::Show { id } => {
                    ask::show(&mut session.asks, &session.scrub, &id, out).await?;
                }
                ask::AskAction::Answer(args) => {
                    ask::answer(&mut session.asks, &session.scrub, &args, out).await?;
                }
            }
        }
        Command::Cancel { id } => {
            let session = session(env, timeouts).await?;
            cancel(session.jobs, &session.scrub, id, out).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fleet_core::text::is_hostile;

    #[test]
    fn sanitize_routes_through_the_core_predicate() {
        for cp in 0..=0x0010_FFFF_u32 {
            if let Some(c) = char::from_u32(cp) {
                assert_eq!(
                    sanitize(&c.to_string()).is_empty(),
                    is_hostile(c),
                    "U+{cp:04X}"
                );
                assert_eq!(
                    Scrub::new(None).text(&c.to_string()).is_empty(),
                    is_hostile(c) && c != '\n' && c != '\t',
                    "U+{cp:04X}"
                );
            }
        }
    }

    #[test]
    fn every_printing_path_strips_the_whole_tag_block() {
        let scrub = Scrub::new(None);
        for cp in 0xE0000..=0xE007F_u32 {
            let c = char::from_u32(cp).expect("tag block is valid");
            let input = format!("a{c}b");
            assert_eq!(sanitize(&input), "ab", "U+{cp:04X}");
            assert_eq!(sanitize_free(&input), "ab", "U+{cp:04X}");
            assert_eq!(scrub.text(&input), "ab", "U+{cp:04X}");
            assert_eq!(scrub.ident(&input), "ab", "U+{cp:04X}");
            assert_eq!(scrub.free(&input), "ab", "U+{cp:04X}");
            let mut stream = scrub.stream();
            let shown = stream.push(&input) + &stream.finish();
            assert_eq!(shown, "ab", "U+{cp:04X}");
        }
        assert_eq!(sanitize("a\u{E0080}b"), "a\u{E0080}b");
    }

    #[test]
    fn scrub_redacts_a_secret_that_holds_a_stripped_character() {
        for secret in [
            "line-one-aaaa\r\nline-two-bbbb",
            "zero-\u{200B}width-secret-1",
        ] {
            let redactor = fleet_core::Redactor::new([secret]);
            assert_eq!(scrub(&redactor, &format!("x {secret} y")), "x [REDACTED] y");
        }
    }

    #[test]
    fn each_printed_field_has_an_exact_hostile_output() {
        const HOSTILE: &str = "a\u{E0041}\u{202E}\u{85}\u{2028}\r\n\tb\u{1b}[31m";
        let scrub = Scrub::new(Some(TOKEN));
        let input = format!("{HOSTILE}{TOKEN}z");
        let lines = "a\n\tb[31m[REDACTED]z";
        let flat = "ab[31m[REDACTED]z";
        assert_eq!(scrub.ident(&input), flat, "box name");
        assert_eq!(scrub.ident(&input), flat, "job id, repo, phase");
        assert_eq!(scrub.free(&input), flat, "job text and error text");
        assert_eq!(scrub.text(&input), lines, "log text");
        let mut stream = scrub.stream();
        let streamed = stream.push(&input) + &stream.finish();
        assert_eq!(streamed, lines, "streamed log text");
        assert_eq!(sanitize(&input), format!("ab[31m{TOKEN}z"), "usage name");
        let rpc = CliError::Rpc(Status::new(tonic::Code::Internal, input.clone()));
        assert_eq!(
            rpc.to_string(),
            format!("server error Internal: ab[31m{TOKEN}z"),
            "unscrubbed rpc error"
        );
        let scrubbed =
            CliError::Rpc(Status::new(tonic::Code::Internal, input)).scrubbed(Some(&scrub));
        assert_eq!(
            scrubbed.to_string(),
            "server error Internal: a\n\tb[31m[REDACTED]z".replace("a\n\tb", "ab"),
            "scrubbed rpc error"
        );
    }

    use super::*;

    #[test]
    fn sanitize_strips_control_characters() {
        assert_eq!(sanitize("a\u{1b}[31mb\nc\u{7}"), "a[31mbc");
    }

    #[test]
    fn sanitize_drops_bidi_and_invisible_formatting_characters() {
        for c in [
            '\u{200B}',
            '\u{200F}',
            '\u{202A}',
            '\u{202E}',
            '\u{2028}',
            '\u{2029}',
            '\u{2060}',
            '\u{2064}',
            '\u{2066}',
            '\u{2069}',
            '\u{FEFF}',
            '\u{00AD}',
            '\u{0600}',
            '\u{0605}',
            '\u{061C}',
            '\u{06DD}',
            '\u{070F}',
            '\u{180E}',
            '\u{206A}',
            '\u{206F}',
            '\u{E0001}',
            '\u{E0020}',
            '\u{E007F}',
        ] {
            assert_eq!(sanitize(&format!("a{c}b")), "ab", "{c:?}");
        }
        assert_eq!(sanitize("a\u{2065}b\u{200A}c"), "a\u{2065}b\u{200A}c");
    }

    #[test]
    fn request_timeout_exceeds_the_server_timeout() {
        const { assert!(REQUEST_TIMEOUT.as_secs() > 30) };
    }

    #[test]
    fn sanitize_leaves_long_text_whole() {
        assert_eq!(sanitize(&"x".repeat(500)).chars().count(), 500);
    }

    #[test]
    fn sanitize_free_cuts_long_text_with_an_ellipsis() {
        let cut = sanitize_free(&"x".repeat(500));
        assert_eq!(cut.chars().count(), 201);
        assert!(cut.ends_with(ELLIPSIS));
        assert_eq!(sanitize_free(&"x".repeat(200)), "x".repeat(200));
    }

    fn failed_job() -> Job {
        Job {
            job_id: "j".into(),
            state: JobState::Failed as i32,
            branch: Some("b".repeat(300)),
            pr_url: Some(format!("https://example.com/{}", "p".repeat(300))),
            error: Some(format!("{}\u{202E}tail", "e".repeat(300))),
            ..Job::default()
        }
    }

    #[test]
    fn status_cuts_free_form_error_and_keeps_ids_and_urls_whole() -> Result<(), std::io::Error> {
        let mut out = Vec::new();
        write_status(&mut out, &Scrub::default(), &failed_job())?;
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(
            text.contains(&format!("branch: {}\n", "b".repeat(300))),
            "{text}"
        );
        assert!(text.contains(&"p".repeat(300)), "{text}");
        assert!(
            text.contains(&format!("error: {}\u{2026}\n", "e".repeat(200))),
            "{text}"
        );
        assert!(!text.contains('\u{202E}'), "{text:?}");
        Ok(())
    }

    #[test]
    fn require_success_accepts_only_succeeded() {
        let job = |state: JobState| Job {
            state: state as i32,
            ..Job::default()
        };
        assert!(require_success(&job(JobState::Succeeded)).is_ok());
        assert!(require_success(&job(JobState::Failed)).is_err());
    }

    #[test]
    fn parse_state_maps_every_named_state_and_rejects_the_rest() {
        for (name, state) in [
            ("queued", JobState::Queued),
            ("RUNNING", JobState::Running),
            ("Succeeded", JobState::Succeeded),
            ("failed", JobState::Failed),
            ("cancelled", JobState::Cancelled),
            ("lost", JobState::Lost),
        ] {
            assert_eq!(parse_state(name).ok(), Some(state), "{name}");
        }
        assert!(parse_state("unspecified").is_err());
        assert!(parse_state("bogus").is_err());
    }

    const TOKEN: &str = "client-token-0123456789";

    #[test]
    fn status_error_is_scrubbed_of_the_token() -> Result<(), std::io::Error> {
        let job = Job {
            job_id: "j".into(),
            state: JobState::Failed as i32,
            error: Some(format!(
                "boom cli\u{200B}ent-token-\u{202E}0123456789 {TOKEN}"
            )),
            ..Job::default()
        };
        let mut out = Vec::new();
        write_status(&mut out, &Scrub::new(Some(TOKEN)), &job)?;
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(
            text.contains("error: boom [REDACTED] [REDACTED]\n"),
            "{text:?}"
        );
        Ok(())
    }

    #[test]
    fn rpc_status_message_in_error_display_is_scrubbed() {
        let error = CliError::Rpc(Status::internal(format!("bad {TOKEN} x")))
            .scrubbed(Some(&Scrub::new(Some(TOKEN))));
        let shown = error.to_string();
        assert!(!shown.contains(TOKEN), "{shown}");
        assert!(shown.contains("[REDACTED]"), "{shown}");
        assert!(matches!(error, CliError::Rpc(s) if s.code() == tonic::Code::Internal));
    }

    #[test]
    fn scrub_stream_redacts_a_token_split_across_pieces() {
        let scrub = Scrub::new(Some(TOKEN));
        let mut stream = scrub.stream();
        let mut out = String::new();
        for piece in ["ab client-tok", "en-0123", "456789 cd"] {
            out.push_str(&stream.push(piece));
        }
        out.push_str(&stream.finish());
        assert_eq!(out, "ab [REDACTED] cd");
    }

    #[test]
    fn scrub_stream_splits_with_hostile_characters_inside() {
        let scrub = Scrub::new(Some(TOKEN));
        let mut stream = scrub.stream();
        let mut out = String::new();
        for piece in [
            "x client-\u{200B}to",
            "\u{202E}ken-01\u{FEFF}2345",
            "6789\u{2028}y",
        ] {
            out.push_str(&stream.push(piece));
        }
        out.push_str(&stream.finish());
        assert_eq!(out, "x [REDACTED]y");
    }

    #[test]
    fn scrub_stream_releases_a_held_prefix_that_never_completes() {
        let scrub = Scrub::new(Some(TOKEN));
        let mut stream = scrub.stream();
        assert_eq!(stream.push("end client-to"), "end ");
        assert_eq!(stream.push("xyz"), "client-toxyz");
        assert_eq!(stream.push("tail client-tok"), "tail ");
        assert_eq!(stream.finish(), "client-tok");
    }

    #[test]
    fn scrub_without_a_usable_secret_only_strips() {
        let scrub = Scrub::new(Some("short"));
        let mut stream = scrub.stream();
        assert_eq!(stream.push("a\u{200B}b short"), "ab short");
        assert_eq!(stream.finish(), "");
        assert_eq!(Scrub::default().text("p\u{202E}q"), "pq");
    }

    use fleet_proto::v1::JobSummary;

    fn laden_job() -> Job {
        let laden = |field: &str| format!("{field}-{TOKEN}");
        Job {
            job_id: laden("id"),
            state: JobState::Failed as i32,
            phase: laden("phase"),
            branch: Some(laden("branch")),
            pr_url: Some(format!("https://{TOKEN}@host.example/pr/1")),
            ..Job::default()
        }
    }

    fn status_of(job: &Job) -> String {
        let mut out = Vec::new();
        write_status(&mut out, &Scrub::new(Some(TOKEN)), job).expect("write to a Vec");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn status_job_id_is_scrubbed_of_the_token() {
        assert!(status_of(&laden_job()).contains("id: id-[REDACTED]\n"));
    }

    #[test]
    fn status_prints_the_job_id_in_lowercase() {
        let job = Job {
            job_id: "01M87MW1X95M926MZH88JX80P0".into(),
            ..Job::default()
        };
        assert!(status_of(&job).contains("id: 01m87mw1x95m926mzh88jx80p0\n"));
    }

    #[test]
    fn job_commands_take_the_id_in_either_case() {
        for (verb, shown) in [
            ("status", "01m87mw1x95m926mzh88jx80p0"),
            ("cancel", "01M87mw1x95M926MZH88jx80P0"),
        ] {
            let cli = Cli::try_parse_from(["fleet", verb, shown]).expect("parses");
            let id = match cli.command {
                Command::Status { id, .. } | Command::Cancel { id } => id,
                other => panic!("unexpected command {other:?}"),
            };
            assert_eq!(id, "01M87MW1X95M926MZH88JX80P0");
        }
    }

    #[test]
    fn status_phase_is_scrubbed_of_the_token() {
        assert!(status_of(&laden_job()).contains("phase: phase-[REDACTED]\n"));
    }

    #[test]
    fn status_branch_is_scrubbed_of_the_token() {
        assert!(status_of(&laden_job()).contains("branch: branch-[REDACTED]\n"));
    }

    #[test]
    fn status_pr_url_userinfo_is_scrubbed_of_the_token() {
        let text = status_of(&laden_job());
        assert!(
            text.contains("pr_url: https://[REDACTED]@host.example/pr/1\n"),
            "{text}"
        );
        assert!(!text.contains("client-token"), "{text}");
    }

    fn summary_text(summary: JobSummary) -> String {
        let job = Job {
            summary: Some(summary),
            ..Job::default()
        };
        status_of(&job)
    }

    fn laden_summary(set: impl FnOnce(&mut JobSummary, String)) -> JobSummary {
        let mut summary = JobSummary::default();
        set(&mut summary, format!("v-{TOKEN}"));
        summary
    }

    #[test]
    fn summary_stop_reason_is_scrubbed_of_the_token() {
        let text = summary_text(laden_summary(|s, v| s.stop_reason = Some(v)));
        assert!(text.contains("stop_reason: v-[REDACTED]\n"), "{text}");
    }

    #[test]
    fn summary_stuck_rule_is_scrubbed_of_the_token() {
        let text = summary_text(laden_summary(|s, v| s.stuck_rule = Some(v)));
        assert!(text.contains("stuck (shadow): v-[REDACTED] at"), "{text}");
    }

    #[test]
    fn summary_missing_names_are_scrubbed_of_the_token() {
        let text = summary_text(laden_summary(|s, v| s.missing = vec![v]));
        assert!(text.contains("(missing: v-[REDACTED])"), "{text}");
    }

    #[test]
    fn summary_model_is_scrubbed_of_the_token() {
        let text = summary_text(laden_summary(|s, v| s.model = Some(v)));
        assert!(text.contains("model: v-[REDACTED]\n"), "{text}");
    }

    #[test]
    fn summary_claude_version_is_scrubbed_of_the_token() {
        let text = summary_text(laden_summary(|s, v| s.claude_version = Some(v)));
        assert!(text.contains("claude_version: v-[REDACTED]\n"), "{text}");
    }

    #[test]
    fn summary_bundle_sha_is_scrubbed_of_the_token() {
        let text = summary_text(laden_summary(|s, v| s.bundle_sha = Some(v)));
        assert!(text.contains("bundle_sha: v-[REDACTED]\n"), "{text}");
    }

    #[test]
    fn ident_strips_newlines_and_redacts() {
        let scrub = Scrub::new(Some(TOKEN));
        assert_eq!(scrub.ident(&format!("a\nb{TOKEN}\tc")), "ab[REDACTED]c");
    }

    #[test]
    fn free_cut_at_200_does_not_leak_a_token_prefix() {
        let scrub = Scrub::new(Some(TOKEN));
        let text = format!("{}{TOKEN}", "x".repeat(197));
        let shown = scrub.free(&text);
        assert!(!shown.contains("cli"), "{shown}");
        assert_eq!(shown.chars().count(), 201);
    }

    #[test]
    fn rpc_display_cut_at_200_does_not_leak_a_token_prefix() {
        let status = Status::internal(format!("{}{TOKEN}", "x".repeat(197)));
        let shown = CliError::Rpc(status)
            .scrubbed(Some(&Scrub::new(Some(TOKEN))))
            .to_string();
        assert!(!shown.contains("cli"), "{shown}");
    }

    #[test]
    fn scrub_stream_push_collapses_a_token_the_holdback_overlaps() {
        let secret = "abababababab";
        let scrub = Scrub::new(Some(secret));
        let mut stream = scrub.stream();
        assert_eq!(stream.push(secret), "[REDACTED]");
        assert_eq!(stream.finish(), "");
        let mut stream = scrub.stream();
        let mut out = stream.push("x ababab");
        out.push_str(&stream.push("ababab y"));
        out.push_str(&stream.finish());
        assert_eq!(out, "x [REDACTED] y");
    }

    #[test]
    fn scrub_stream_finish_cut_drops_a_held_token_prefix() {
        let scrub = Scrub::new(Some(TOKEN));
        let mut stream = scrub.stream();
        assert_eq!(stream.push("end client-tok"), "end ");
        assert_eq!(stream.finish_cut(), "");
        let mut stream = scrub.stream();
        assert_eq!(stream.push("end client-tok"), "end ");
        assert_eq!(stream.finish(), "client-tok");
    }

    fn box_token() -> String {
        format!("fbx_{}", "ab12".repeat(16))
    }

    #[test]
    fn every_scrub_constructor_masks_a_box_token_by_shape() {
        let token = box_token();
        let line = format!("see {token} end");
        for scrub in [
            Scrub::new(None),
            Scrub::default(),
            Scrub::new(Some(TOKEN)),
            Scrub::new(Some("short")),
        ] {
            assert_eq!(scrub.text(&line), "see [REDACTED] end");
            assert_eq!(scrub.ident(&line), "see [REDACTED] end");
            assert_eq!(scrub.free(&line), "see [REDACTED] end");
        }
    }

    #[test]
    fn a_status_message_holding_a_box_token_is_masked() {
        let status = Status::internal(format!("bad {}", box_token()));
        let shown = CliError::Rpc(status)
            .scrubbed(Some(&Scrub::new(Some(TOKEN))))
            .to_string();
        assert!(!shown.contains("ab12ab12"), "{shown}");
        assert!(shown.contains("[REDACTED]"), "{shown}");
    }

    #[test]
    fn scrub_stream_masks_a_box_token_split_at_every_position() {
        let scrub = Scrub::new(Some(TOKEN));
        let whole = format!("x {} y", box_token());
        for at in 0..=whole.len() {
            let mut stream = scrub.stream();
            let mut out = stream.push(&whole[..at]);
            out.push_str(&stream.push(&whole[at..]));
            out.push_str(&stream.finish());
            assert_eq!(out, "x [REDACTED] y", "split at {at}");
        }
    }

    #[test]
    fn scrub_stream_masks_a_box_token_split_into_single_characters() {
        let scrub = Scrub::default();
        let mut stream = scrub.stream();
        let mut out = String::new();
        for c in format!("a {} b", box_token()).chars() {
            out.push_str(&stream.push(&c.to_string()));
        }
        out.push_str(&stream.finish());
        assert_eq!(out, "a [REDACTED] b");
    }

    #[test]
    fn scrub_stream_releases_a_held_box_token_prefix_that_never_completes() {
        let scrub = Scrub::default();
        let mut stream = scrub.stream();
        assert_eq!(stream.push("see fb"), "see ");
        assert_eq!(stream.push("ar"), "fbar");
        assert_eq!(stream.push("go fbx_ab12"), "go ");
        assert_eq!(stream.push("zz"), "fbx_ab12zz");
        assert_eq!(stream.push("end fbx_"), "end ");
        assert_eq!(stream.finish_cut(), "");
    }
}
