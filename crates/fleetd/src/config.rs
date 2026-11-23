use std::path::{Path, PathBuf};
use std::time::Duration;

use fleet_core::model_allowlist::ModelAllowlist;
use serde::Deserialize;

use crate::Error;
use crate::enrol_config::{ManagedConfig, OwnBoxConfig, resolve_managed, resolve_own};
use crate::fetch_policy::{FetchCaps, FetchPolicy, HostPattern};
use crate::jobenv::TelemetryRefused;
use crate::runner::{
    DEFAULT_CI_DEADLINE, DEFAULT_MAX_BUDGET_USD, DEFAULT_MAX_TURNS, DEFAULT_TIMEOUT,
};
use crate::tools::{MisePins, MisePinsConfig, ToolsError};
use crate::update::TrustSource;

/// Config file read when `--config` is not given and the file exists.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/fleetd/config.toml";
/// Default secrets env file. A missing file at this path is not an error.
pub const DEFAULT_SECRETS_PATH: &str = "/etc/swarm/secrets.env";
const MAX_TURNS_LIMIT: u32 = 1000;

/// Largest `ci_deadline_secs`, two hours.
const MAX_CI_DEADLINE_SECS: u64 = 7200;
/// The `RuntimeMaxSec` of `deploy/fleet-agent@.service` in seconds, the unit's own backstop.
const UNIT_RUNTIME_MAX_SECS: u64 = 2 * 60 * 60;
/// Seconds the unit's `RuntimeMaxSec` must outlast `agent_timeout_secs`, so fleetd's own
/// deadline fires first and the run reads as timed out, not as a unit kill.
const RUNTIME_MAX_HEADROOM_SECS: u64 = 5 * 60;
/// Largest `agent_timeout_secs`: [`UNIT_RUNTIME_MAX_SECS`] less [`RUNTIME_MAX_HEADROOM_SECS`].
const MAX_AGENT_TIMEOUT_SECS: u64 = UNIT_RUNTIME_MAX_SECS - RUNTIME_MAX_HEADROOM_SECS;
const MAX_BUDGET_USD_LIMIT: f64 = 1000.0;
const DEFAULT_PORT: u16 = 7071;
const DEFAULT_QUEUE_MAX_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_QUEUE_MAX_AGE_SECS: u64 = 14 * 24 * 60 * 60;
const DEFAULT_DEDUPE_SECS: u64 = 10;
const DEFAULT_CLAUDE_BIN: &str = "claude";

/// Refusal text for a `claude_bin` that is not absolute under `agent_launcher = "systemd"`.
/// It names no path, so the rejected value never reaches a log.
pub const CLAUDE_BIN_NOT_ABSOLUTE: &str =
    "claude_bin must be an absolute path when agent_launcher is systemd";
const GH_SEARCH_DIRS: [&str; 4] = ["/usr/local/bin", "/usr/bin", "/opt/homebrew/bin", "/bin"];
const GH_FALLBACK: &str = "/usr/bin/gh";
const DEFAULT_REPO_HOSTS: [&str; 1] = ["github.com"];
const DEFAULT_TOKEN_HOST: &str = "github.com";
const MAX_FETCH_BODY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FETCH_DECODED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FETCH_CONNECT_SECS: u64 = 60;
const MAX_FETCH_TOTAL_SECS: u64 = 300;
const MAX_FETCH_REDIRECTS: u64 = 10;
const MAX_FETCH_PER_JOB: u64 = 1000;
const DEFAULT_HOOK_EVENTS: [&str; 7] = [
    "SessionStart",
    "UserPromptSubmit",
    "Stop",
    "Notification",
    "SessionEnd",
    "PostToolUse",
    "PostToolUseFailure",
];

/// The startup warning for a config file that sets `update_hosts`. fleetd takes the release
/// host from the signed manifest and ignores the key with any value (ADR-0085). The text names
/// the key and never its value.
const UPDATE_HOSTS_IGNORED: &str =
    "update_hosts is ignored; the release host comes from the signed manifest";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    http_port: Option<u16>,
    socket_path: Option<PathBuf>,
    db_path: Option<PathBuf>,
    queue_max_bytes: Option<u64>,
    queue_max_age_secs: Option<u64>,
    hook_events: Option<Vec<String>>,
    secrets_file: Option<PathBuf>,
    box_name: Option<String>,
    dedupe_window_secs: Option<u64>,
    claude_bin: Option<PathBuf>,
    kimi_bin: Option<PathBuf>,
    gh_bin: Option<PathBuf>,
    disposable: Option<bool>,
    host_netns_attested: Option<bool>,
    jobs_dir: Option<PathBuf>,
    repo_hosts: Option<Vec<String>>,
    model_allowlist: Option<Vec<String>>,
    token_host: Option<String>,
    agent_config_dir: Option<PathBuf>,
    agent_env_passthrough: Option<Vec<String>>,
    max_turns: Option<i64>,
    max_jobs: Option<i64>,
    max_budget_usd: Option<f64>,
    agent_timeout_secs: Option<i64>,
    ci_deadline_secs: Option<i64>,
    hook_socket: Option<PathBuf>,
    hook_socket_uid: Option<u32>,
    hook_socket_group: Option<String>,
    job_group: Option<String>,
    job_user: Option<String>,
    login_group: Option<String>,
    login_user: Option<String>,
    login_status_user: Option<String>,
    tool_cache_uid: Option<u32>,
    job_uid: Option<u32>,
    agent_launcher: Option<String>,
    systemctl_path: Option<PathBuf>,
    fetch_policy: Option<String>,
    fetch_allow: Option<Vec<String>>,
    fetch_max_body_bytes: Option<i64>,
    fetch_max_decoded_bytes: Option<i64>,
    fetch_connect_timeout_secs: Option<i64>,
    fetch_total_timeout_secs: Option<i64>,
    fetch_max_redirects: Option<i64>,
    fetch_max_per_job: Option<i64>,
    egress_allow: Option<Vec<String>>,
    egress_observe: Option<bool>,
    update_trust_root: Option<PathBuf>,
    update_hosts: Option<serde::de::IgnoredAny>,
    mise: Option<MisePinsConfig>,
    managed: Option<bool>,
    enrol_url: Option<String>,
    enrol_token_file: Option<PathBuf>,
    own_box: Option<bool>,
    ask_enabled: Option<bool>,
    lifecycle: Option<bool>,
    resume_session: Option<bool>,
}

/// How agents are started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum AgentLauncher {
    /// A child process of fleetd.
    #[default]
    Direct,
    /// A `fleet-agent@<id>.service` unit started through `systemctl`.
    Systemd,
}

/// Where redaction secrets are read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretsFile {
    /// Env file path.
    pub path: PathBuf,
    /// True when the operator named the path, so a missing file is a startup error.
    pub required: bool,
}

/// Resolved fleetd settings.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent operator switch"
)]
pub struct Config {
    /// Loopback TCP port for hooks.
    pub http_port: u16,
    /// Unix socket path for local tools.
    pub socket_path: PathBuf,
    /// SQLite queue file.
    pub db_path: PathBuf,
    /// Cap on queued payload bytes.
    pub queue_max_bytes: u64,
    /// Cap on the age of a queued event.
    pub queue_max_age: Duration,
    /// Hook event names to record.
    pub hook_events: Vec<String>,
    /// Redaction secrets source.
    pub secrets_file: SecretsFile,
    /// Box name override. Defaults to the hostname when absent.
    pub box_name: Option<String>,
    /// Window in which an identical hook body is dropped as a repeat.
    pub dedupe_window: Duration,
    /// Agent binary that runs jobs, `claude` when unset. Under `agent_launcher = "systemd"` it
    /// must be absolute: a relative or unset value fails the load with
    /// [`CLAUDE_BIN_NOT_ABSOLUTE`], because the job unit cannot reach a per-user install.
    pub claude_bin: PathBuf,
    /// Kimi Code binary that runs `kimi` jobs, `kimi` when unset. Use an absolute path when the
    /// job user has no `kimi` in its `PATH`.
    pub kimi_bin: PathBuf,
    /// GitHub CLI binary that opens pull requests. It is an absolute path: a relative value
    /// fails the load. When the key is unset, the first `gh` in `/usr/local/bin`, `/usr/bin`,
    /// `/opt/homebrew/bin` and `/bin` is used, else `/usr/bin/gh`. No job looks `gh` up in `PATH`.
    pub gh_bin: PathBuf,
    /// True when the box is disposable. Only then a Job without a Profile runs with permission
    /// checks off, and only then a Kimi job runs.
    pub disposable: bool,
    /// Operator attestation that fleetd runs in the host network namespace. Default `false`.
    ///
    /// Telemetry capture trusts fleetd's own namespace as the host one when `/proc/1/ns/net`
    /// is unreadable, so it starts only when this is `true` ([`Config::require_host_netns`]).
    pub host_netns_attested: bool,
    /// Directory for job worktrees and git mirrors. Defaults to `jobs` under
    /// `STATE_DIRECTORY`, else `jobs` in the working directory.
    pub jobs_dir: PathBuf,
    /// Hosts a job repo may name, lowercase. Jobs run only https repos on these hosts, with
    /// no port. Defaults to `github.com`. An empty list rejects every repo.
    pub repo_hosts: Vec<String>,
    /// Exact model ids a job may run, config file only. Unset is `None`: fleetd adds no
    /// restriction of its own. A key that is present must hold at least one valid entry, or
    /// fleetd fails to start. See [`ModelAllowlist`] for the entry rules.
    pub model_allowlist: Option<ModelAllowlist>,
    /// The one host whose prompts receive `GH_TOKEN`, lowercase. Config file only. Defaults to
    /// `github.com` when `repo_hosts` lists it, else none. An explicit value must be in
    /// `repo_hosts`. A host in `repo_hosts` other than this one never gets the token.
    pub token_host: Option<String>,
    /// Directory copied over the embedded agent config bundle, config file only. Unset uses
    /// the embedded bundle alone. See [`crate::agent_config`] for what it may hold.
    pub agent_config_dir: Option<PathBuf>,
    /// Extra environment variable names the agent inherits from fleetd, config file only.
    /// Names that hold fleetd credentials or start with `FLEETD_` are rejected.
    pub agent_env_passthrough: Vec<String>,
    /// Agentic turns one job may take, 1 to 1000, 100 by default. Always passed as
    /// `--max-turns`. See [`crate::runner::DEFAULT_MAX_TURNS`].
    pub max_turns: u32,
    /// Jobs the box runs at once, 1 to [`crate::poller::MAX_JOBS_LIMIT`], 1 by default, config
    /// file only. The poller claims while fewer jobs than this run (ADR-0109).
    pub max_jobs: usize,
    /// Dollars one job may spend, above 0 and at most 1000, 5.0 by default. Always passed as
    /// `--max-budget-usd`. See [`crate::runner::DEFAULT_MAX_BUDGET_USD`].
    pub max_budget_usd: f64,
    /// Longest one agent run may take, 1 to [`MAX_AGENT_TIMEOUT_SECS`] seconds, 1800 by
    /// default, config file only. It sets `RunConfig::timeout` and, with the systemd launcher,
    /// the deadline past which a unit kill reads as a timeout. The unit's `RuntimeMaxSec`
    /// outlasts the maximum by [`RUNTIME_MAX_HEADROOM_SECS`].
    pub agent_timeout: Duration,
    /// Longest time to wait for the pull request checks to settle after the push, 1 to
    /// [`MAX_CI_DEADLINE_SECS`] seconds, 900 by default, config file only. A job whose checks
    /// have not settled by then ends its CI state as `timeout`. It may exceed the 120 s lease,
    /// because the wait renews the lease every `report_interval`.
    pub ci_deadline: Duration,
    /// Admits `file://` and absolute-path repos. Always false from [`Config::resolve`],
    /// which has no file key or environment variable for it. Only code that builds a
    /// `Config` for a test sets it.
    pub allow_file_repos: bool,
    /// Second unix socket that serves only the hook routes, mode 0660. Absolute path, unset
    /// by default, which creates no second socket. Env `FLEETD_HOOK_SOCKET`. The hook client
    /// connects here instead of `socket_path` when it is set.
    pub hook_socket: Option<PathBuf>,
    /// Uid that must own the socket the hook client connects to and must be the peer on that
    /// connection. Unset means the client's own effective uid. Env `FLEETD_HOOK_SOCKET_UID`.
    pub hook_socket_uid: Option<u32>,
    /// Group that owns `hook_socket`, a numeric gid or a name from `/etc/group`. Needs
    /// `hook_socket`. Unset leaves the group the process default. Env
    /// `FLEETD_HOOK_SOCKET_GROUP`.
    pub hook_socket_group: Option<String>,
    /// Group the per-job directories are shared with, a numeric gid or a name from
    /// `/etc/group`. Unset keeps today's modes and sets no group. Env `FLEETD_JOB_GROUP`.
    pub job_group: Option<String>,
    /// Account Job-target Box shells run as, a name from `/etc/passwd`. Unset refuses every
    /// Job-target shell. The account's uid must be neither 0 nor fleetd's. Env
    /// `FLEETD_JOB_USER`.
    pub job_user: Option<String>,
    /// Who owns and shares the Claude login directories (ADR-0095).
    pub login: LoginConfig,
    /// How agents start, `direct` or `systemd`, `direct` by default. Env
    /// `FLEETD_AGENT_LAUNCHER`.
    pub agent_launcher: AgentLauncher,
    /// Absolute path of the `systemctl` binary the systemd launcher runs, `/usr/bin/systemctl`
    /// by default. Env `FLEETD_SYSTEMCTL_PATH`.
    pub systemctl_path: PathBuf,
    /// Which hosts `fleetd fetch` may reach. `fetch_policy` is `allow_all_public` (the default,
    /// any public host, an exfiltration path by decision in ADR-0038) or `allowlist`, which
    /// needs `fetch_allow`. Config file only: no environment variable and no Profile field
    /// sets it.
    pub fetch_policy: FetchPolicy,
    /// Limits on one fetch and on the fetches of one Job. Config file only, each key bounded:
    /// `fetch_max_body_bytes` 1 to 64 MiB, `fetch_max_decoded_bytes` from the body cap to
    /// 256 MiB, `fetch_connect_timeout_secs` 1 to 60, `fetch_total_timeout_secs` from the
    /// connect time to 300, `fetch_max_redirects` 0 to 10, `fetch_max_per_job` 1 to 1000. The
    /// URL cap is fixed at [`crate::fetch_policy::MAX_URL_BYTES`].
    pub fetch_caps: FetchCaps,
    /// Hosts the egress proxy may `CONNECT` to, `host.example` or `*.example`, empty by
    /// default. Config file only: no Profile or bundle can add hosts (ADR-0038).
    pub egress_allow: Vec<HostPattern>,
    /// When true, the egress proxy logs each refused host name once per process, host only,
    /// and still refuses. Default false. Config file only.
    pub egress_observe: bool,
    /// Path of the minisign public key file that replaces the embedded update key,
    /// `/etc/fleetd/update.pub` by default. An unsafe or invalid file disables self-update,
    /// and so does a missing file when the path is set. Config file only.
    pub update_trust_root: PathBuf,
    /// [`TrustSource::Explicit`] when the config file sets `update_trust_root`, which makes
    /// the file required, else [`TrustSource::Default`], where a missing file selects the
    /// embedded key.
    pub update_trust_source: TrustSource,
    /// Warnings about the config file for fleetd to log once at startup. Each is a fixed text
    /// that names a key and never its value: `update_hosts is ignored; the release host comes from
    /// the signed manifest` when the file sets
    /// `update_hosts`.
    pub warnings: Vec<&'static str>,
    /// Pins for the bundled mise binary, the `[mise]` table. Config file only, unknown keys
    /// refused. Use [`Config::mise_pins`] to validate them.
    pub mise: Option<MisePinsConfig>,
    /// Uid that owns the tool cache `/var/lib/fleet/tools`, the install uid the agent side
    /// reads the cache as. Env `FLEETD_TOOL_CACHE_UID` wins over the file key. Required when
    /// `[mise]` is set, see [`Config::tool_cache_owner`]. Root and `u32::MAX` are refused.
    pub tool_cache_uid: Option<u32>,
    /// Uid the Environment delivery tree is handed to, normally `fleet-job`. Env
    /// `FLEETD_JOB_UID` wins over the file key. Unset keeps the tree with the fleetd uid and
    /// shares it with `job_group` (directory 0750, files 0440). Set, the tree is directory
    /// 0700 and files 0400 owned by that uid, which needs `CAP_CHOWN` and `CAP_DAC_OVERRIDE`
    /// in fleetd. Root and `u32::MAX` are refused.
    pub job_uid: Option<u32>,
    /// Managed-box enrolment, `None` unless `managed = true` or `FLEETD_MANAGED=1`. The box
    /// name then comes from `EnrolBox` and a configured `box_name` is refused. See
    /// [`ManagedConfig`] for the URL and the projected token file.
    pub managed: Option<ManagedConfig>,
    /// Own-box enrolment (ADR-0105), `None` unless `own_box = true` or `FLEETD_OWN_BOX=1`. The
    /// box name then comes from the one-time code exchange and a configured `box_name` is
    /// refused. See [`OwnBoxConfig`].
    pub own_box: Option<OwnBoxConfig>,
    /// Whether this box serves the `ask` Job socket service (ADR-0102), `false` by default,
    /// config file only. A Job also opts in on submit. Nothing reads it until the asks lane
    /// lands.
    pub ask_enabled: bool,
    /// Whether this box checkpoints a Job that waits on an Ask and resumes a Job that carries
    /// resume info (ADR-0111), `false` by default, config file only. The server flag
    /// `FLEET_BOXES_LIFECYCLE` does not reach the box, so a deployment sets both.
    pub lifecycle: bool,
    /// Whether a resumed Job runs `claude --resume` when its transcript is present, `false` by
    /// default, config file only. Needs `lifecycle`. The CLI behaviour across pods is unverified.
    pub resume_session: bool,
}

impl Config {
    /// Validates the `[mise]` table, `None` when it is absent.
    ///
    /// # Errors
    ///
    /// Returns [`ToolsError`] naming the missing or malformed pin.
    pub fn mise_pins(&self) -> Result<Option<MisePins>, ToolsError> {
        self.mise.clone().map(MisePins::new).transpose()
    }

    /// The cache owner uid for the tool pre-flight: `None` when `[mise]` is absent.
    ///
    /// The ADR names no default uid and the `fleet-job` uid differs per box, so a box with
    /// `[mise]` and no `tool_cache_uid` is refused rather than guessed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidValue`] naming `tool_cache_uid` when `[mise]` is set and the key
    /// is not.
    pub fn tool_cache_owner(&self) -> Result<Option<u32>, Error> {
        match (&self.mise, self.tool_cache_uid) {
            (None, _) => Ok(None),
            (Some(_), Some(uid)) => Ok(Some(uid)),
            (Some(_), None) => Err(Error::InvalidValue {
                name: "tool_cache_uid",
                value: String::from("required when [mise] is set"),
            }),
        }
    }

    /// Loads config from `explicit` or, when absent, from [`DEFAULT_CONFIG_PATH`] if that
    /// file exists, then applies the process environment. Only the selected file is read.
    ///
    /// # Errors
    ///
    /// Fails when the selected file is unreadable, the TOML is invalid, or a value is rejected.
    pub fn load(explicit: Option<&Path>) -> Result<Self, Error> {
        let fallback = Path::new(DEFAULT_CONFIG_PATH);
        let path = explicit.or_else(|| fallback.exists().then_some(fallback));
        let text = path.map(read).transpose()?;
        Self::resolve(text.as_deref(), &|name| std::env::var(name).ok())
    }

    /// Resolves config from optional TOML text and an environment lookup.
    ///
    /// Precedence is environment, then file, then default. The overrides are
    /// `FLEETD_PORT`, `FLEET_BOX_NAME`, `FLEETD_DB`, `FLEETD_SOCKET` and
    /// `FLEETD_SECRETS_FILE`, plus `FLEETD_HOOK_SOCKET`, `FLEETD_HOOK_SOCKET_UID` and
    /// `FLEETD_HOOK_SOCKET_GROUP` for the hook socket keys. Without an override the db lives
    /// under `STATE_DIRECTORY` and the socket under `RUNTIME_DIRECTORY`, else the working
    /// directory.
    ///
    /// # Errors
    ///
    /// Fails on invalid TOML, an unparsable `FLEETD_PORT`, a zero
    /// `queue_max_bytes` or `queue_max_age_secs`, a `max_turns` outside 1 to 1000, a
    /// `max_budget_usd` that is not finite, not above 0 or above 1000, a `repo_hosts` entry that
    /// is not a bare host name, a `token_host` that is not in `repo_hosts`, a `hook_socket`
    /// that is relative or equals `socket_path`, an unparsable `hook_socket_uid`, or a `hook_socket_group` that
    /// is not a plain name or has no `hook_socket`. An empty environment value
    /// counts as unset.
    #[expect(
        clippy::too_many_lines,
        reason = "one flat field-by-field assembly of the resolved config"
    )]
    pub fn resolve(
        file: Option<&str>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, Error> {
        let env = |name: &str| env(name).filter(|value| !value.is_empty());
        let file: FileConfig = match file {
            Some(text) => toml::from_str(text).map_err(Error::ConfigFile)?,
            None => FileConfig::default(),
        };
        let (fetch_policy, fetch_caps, egress_allow) = resolve_fetch(&file)?;
        let (update_trust_root, update_trust_source) = resolve_update(&file);
        let warnings = file
            .update_hosts
            .map(|_| UPDATE_HOSTS_IGNORED)
            .into_iter()
            .collect();
        let http_port = match env("FLEETD_PORT") {
            Some(raw) => raw.parse().map_err(|_| Error::InvalidValue {
                name: "FLEETD_PORT",
                value: raw,
            })?,
            None => file.http_port.unwrap_or(DEFAULT_PORT),
        };
        let db_path = env("FLEETD_DB")
            .map(PathBuf::from)
            .or(file.db_path)
            .unwrap_or_else(|| {
                env("STATE_DIRECTORY")
                    .as_deref()
                    .and_then(first_dir)
                    .map_or_else(|| PathBuf::from("fleetd.db"), |dir| dir.join("queue.db"))
            });
        let socket_path = env("FLEETD_SOCKET")
            .map(PathBuf::from)
            .or(file.socket_path)
            .unwrap_or_else(|| {
                env("RUNTIME_DIRECTORY")
                    .as_deref()
                    .and_then(first_dir)
                    .map_or_else(
                        || PathBuf::from("fleetd.sock"),
                        |dir| dir.join("fleetd.sock"),
                    )
            });
        let secrets_file = resolve_secrets(&env, file.secrets_file);
        let (queue_max_bytes, queue_max_age) =
            resolve_queue(file.queue_max_bytes, file.queue_max_age_secs)?;
        let repo_hosts = resolve_repo_hosts(file.repo_hosts)?;
        let token_host = resolve_token_host(file.token_host, &repo_hosts)?;
        let model_allowlist = resolve_model_allowlist(file.model_allowlist)?;
        let agent_env_passthrough = resolve_passthrough(file.agent_env_passthrough)?;
        let max_budget_usd = resolve_max_budget(file.max_budget_usd)?;
        let (hook_socket, hook_socket_uid, hook_socket_group) = resolve_hook_socket(
            &env,
            (
                file.hook_socket,
                file.hook_socket_uid,
                file.hook_socket_group,
            ),
            &socket_path,
        )?;
        let (agent_launcher, systemctl_path) =
            resolve_launcher(&env, file.agent_launcher, file.systemctl_path)?;
        let box_name = env("FLEET_BOX_NAME")
            .or(file.box_name)
            .filter(|n| !n.is_empty());
        let managed = resolve_managed(
            &env,
            (file.managed, file.enrol_url, file.enrol_token_file),
            box_name.as_deref(),
        )?;
        let own_box = resolve_own(&env, file.own_box, box_name.as_deref(), managed.is_some())?;
        Ok(Self {
            http_port,
            socket_path,
            db_path,
            queue_max_bytes,
            queue_max_age,
            hook_events: file.hook_events.unwrap_or_else(default_hook_events),
            secrets_file,
            box_name,
            dedupe_window: Duration::from_secs(
                file.dedupe_window_secs.unwrap_or(DEFAULT_DEDUPE_SECS),
            ),
            claude_bin: resolve_claude_bin(file.claude_bin, agent_launcher)?,
            kimi_bin: file
                .kimi_bin
                .unwrap_or_else(|| PathBuf::from(crate::agent::kimi::DEFAULT_PROGRAM)),
            gh_bin: resolve_gh_bin(file.gh_bin)?,
            disposable: file.disposable.unwrap_or(false),
            host_netns_attested: file.host_netns_attested.unwrap_or(false),
            jobs_dir: resolve_jobs_dir(&env, file.jobs_dir),
            repo_hosts,
            model_allowlist,
            token_host,
            agent_config_dir: file.agent_config_dir,
            agent_env_passthrough,
            max_turns: resolve_max_turns(file.max_turns)?,
            max_jobs: resolve_max_jobs(file.max_jobs)?,
            max_budget_usd,
            agent_timeout: resolve_agent_timeout(file.agent_timeout_secs)?,
            ci_deadline: resolve_ci_deadline(file.ci_deadline_secs)?,
            allow_file_repos: false,
            hook_socket,
            hook_socket_uid,
            hook_socket_group,
            job_group: resolve_job_group(&env, file.job_group)?,
            job_user: resolve_job_user(&env, file.job_user)?,
            login: resolve_login(
                &env,
                [file.login_group, file.login_user, file.login_status_user],
            )?,
            tool_cache_uid: resolve_uid(&env, file.tool_cache_uid, TOOL_CACHE_UID_KEY)?,
            job_uid: resolve_uid(&env, file.job_uid, JOB_UID_KEY)?,
            agent_launcher,
            systemctl_path,
            fetch_policy,
            fetch_caps,
            egress_allow,
            egress_observe: file.egress_observe.unwrap_or(false),
            update_trust_root,
            update_trust_source,
            warnings,
            mise: file.mise,
            managed,
            own_box,
            ask_enabled: file.ask_enabled.unwrap_or(false),
            lifecycle: file.lifecycle.unwrap_or(false),
            resume_session: file.resume_session.unwrap_or(false),
        })
    }
}

fn default_hook_events() -> Vec<String> {
    DEFAULT_HOOK_EVENTS
        .iter()
        .map(|e| (*e).to_owned())
        .collect()
}

fn resolve_secrets(env: &dyn Fn(&str) -> Option<String>, file: Option<PathBuf>) -> SecretsFile {
    let named = env("FLEETD_SECRETS_FILE").map(PathBuf::from).or(file);
    SecretsFile {
        required: named.is_some(),
        path: named.unwrap_or_else(|| PathBuf::from(DEFAULT_SECRETS_PATH)),
    }
}

fn bad_key(name: &'static str) -> Error {
    Error::InvalidValue {
        name,
        value: "<redacted>".to_owned(),
    }
}

fn bounded(
    name: &'static str,
    raw: Option<i64>,
    default: u64,
    range: std::ops::RangeInclusive<u64>,
) -> Result<u64, Error> {
    let Some(raw) = raw else { return Ok(default) };
    u64::try_from(raw)
        .ok()
        .filter(|value| range.contains(value))
        .ok_or_else(|| Error::InvalidValue {
            name,
            value: raw.to_string(),
        })
}

fn patterns(name: &'static str, raw: &[String]) -> Result<Vec<HostPattern>, Error> {
    raw.iter()
        .map(|text| HostPattern::parse(text).map_err(|_| bad_key(name)))
        .collect()
}

fn resolve_update(file: &FileConfig) -> (PathBuf, TrustSource) {
    file.update_trust_root.clone().map_or_else(
        || {
            (
                PathBuf::from(crate::update::DEFAULT_TRUST_ROOT),
                TrustSource::Default,
            )
        },
        |path| (path, TrustSource::Explicit),
    )
}

fn resolve_fetch(file: &FileConfig) -> Result<(FetchPolicy, FetchCaps, Vec<HostPattern>), Error> {
    let policy = match (file.fetch_policy.as_deref(), &file.fetch_allow) {
        (None | Some("allow_all_public"), None) => FetchPolicy::AllowAllPublicHosts,
        (Some("allowlist"), Some(allow)) => FetchPolicy::Allowlist(patterns("fetch_allow", allow)?),
        (Some("allowlist"), None) | (None | Some("allow_all_public"), Some(_)) => {
            return Err(bad_key("fetch_allow"));
        }
        (Some(_), _) => return Err(bad_key("fetch_policy")),
    };
    let defaults = FetchCaps::default();
    let body = bounded(
        "fetch_max_body_bytes",
        file.fetch_max_body_bytes,
        defaults.max_body_bytes,
        1..=MAX_FETCH_BODY_BYTES,
    )?;
    let decoded = bounded(
        "fetch_max_decoded_bytes",
        file.fetch_max_decoded_bytes,
        defaults.max_decoded_bytes.max(body),
        body..=MAX_FETCH_DECODED_BYTES,
    )?;
    let connect = bounded(
        "fetch_connect_timeout_secs",
        file.fetch_connect_timeout_secs,
        defaults.connect_timeout.as_secs(),
        1..=MAX_FETCH_CONNECT_SECS,
    )?;
    let total = bounded(
        "fetch_total_timeout_secs",
        file.fetch_total_timeout_secs,
        defaults.total_timeout.as_secs().max(connect),
        connect..=MAX_FETCH_TOTAL_SECS,
    )?;
    let redirects = bounded(
        "fetch_max_redirects",
        file.fetch_max_redirects,
        u64::from(defaults.max_redirects),
        0..=MAX_FETCH_REDIRECTS,
    )?;
    let per_job = bounded(
        "fetch_max_per_job",
        file.fetch_max_per_job,
        u64::from(defaults.max_fetches_per_job),
        1..=MAX_FETCH_PER_JOB,
    )?;
    let caps = FetchCaps {
        max_body_bytes: body,
        max_decoded_bytes: decoded,
        connect_timeout: Duration::from_secs(connect),
        total_timeout: Duration::from_secs(total),
        max_redirects: u8::try_from(redirects).map_err(|_| bad_key("fetch_max_redirects"))?,
        max_fetches_per_job: u32::try_from(per_job).map_err(|_| bad_key("fetch_max_per_job"))?,
        ..defaults
    };
    let egress = patterns(
        "egress_allow",
        file.egress_allow.as_deref().unwrap_or_default(),
    )?;
    Ok((policy, caps, egress))
}

fn resolve_launcher(
    env: &dyn Fn(&str) -> Option<String>,
    launcher: Option<String>,
    systemctl: Option<PathBuf>,
) -> Result<(AgentLauncher, PathBuf), Error> {
    let launcher = match env("FLEETD_AGENT_LAUNCHER").or(launcher).as_deref() {
        None | Some("direct") => AgentLauncher::Direct,
        Some("systemd") => AgentLauncher::Systemd,
        Some(other) => {
            return Err(Error::InvalidValue {
                name: "agent_launcher",
                value: other.to_owned(),
            });
        }
    };
    let systemctl = env("FLEETD_SYSTEMCTL_PATH")
        .map(PathBuf::from)
        .or(systemctl)
        .unwrap_or_else(|| PathBuf::from(crate::systemd::DEFAULT_SYSTEMCTL));
    if systemctl.is_absolute() {
        Ok((launcher, systemctl))
    } else {
        Err(Error::InvalidValue {
            name: "systemctl_path",
            value: systemctl.display().to_string(),
        })
    }
}

fn resolve_claude_bin(file: Option<PathBuf>, launcher: AgentLauncher) -> Result<PathBuf, Error> {
    let bin = file.unwrap_or_else(|| PathBuf::from(DEFAULT_CLAUDE_BIN));
    if launcher == AgentLauncher::Systemd && !bin.is_absolute() {
        return Err(Error::InvalidValue {
            name: "claude_bin",
            value: CLAUDE_BIN_NOT_ABSOLUTE.to_owned(),
        });
    }
    Ok(bin)
}

fn group_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn resolve_gh_bin(file: Option<PathBuf>) -> Result<PathBuf, Error> {
    resolve_gh_bin_in(file, &GH_SEARCH_DIRS)
}

fn resolve_gh_bin_in(file: Option<PathBuf>, dirs: &[&str]) -> Result<PathBuf, Error> {
    match file {
        Some(path) if !path.is_absolute() => Err(Error::InvalidValue {
            name: "gh_bin",
            value: path.display().to_string(),
        }),
        Some(path) => Ok(path),
        None => Ok(dirs
            .iter()
            .map(|dir| Path::new(dir).join("gh"))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| PathBuf::from(GH_FALLBACK))),
    }
}

const TOOL_CACHE_UID_KEY: (&str, &str) = ("tool_cache_uid", "FLEETD_TOOL_CACHE_UID");

const JOB_UID_KEY: (&str, &str) = ("job_uid", "FLEETD_JOB_UID");

fn resolve_uid(
    env: &dyn Fn(&str) -> Option<String>,
    file: Option<u32>,
    (name, env_name): (&'static str, &str),
) -> Result<Option<u32>, Error> {
    let bad = |value: String| Error::InvalidValue { name, value };
    let uid = match env(env_name) {
        Some(raw) => {
            let plain = !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit());
            let parsed = plain.then(|| raw.parse::<u32>().ok()).flatten();
            Some(parsed.ok_or_else(|| bad(raw))?)
        }
        None => file,
    };
    match uid {
        Some(0 | u32::MAX) => Err(bad(uid.map_or_else(String::new, |u| u.to_string()))),
        other => Ok(other),
    }
}

fn resolve_job_group(
    env: &dyn Fn(&str) -> Option<String>,
    file: Option<String>,
) -> Result<Option<String>, Error> {
    match env("FLEETD_JOB_GROUP").or(file) {
        Some(group) if !group_name_ok(&group) => Err(Error::InvalidValue {
            name: "job_group",
            value: group,
        }),
        group => Ok(group),
    }
}

/// The accounts of the shared Claude login directory (ADR-0095).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginConfig {
    /// Group every login directory carries, a numeric gid or a name from `/etc/group`. Unset
    /// refuses every Login Job. Env `FLEETD_LOGIN_GROUP`.
    pub group: Option<String>,
    /// Account that owns every login directory, a name from `/etc/passwd`, `user` by default.
    /// Env `FLEETD_LOGIN_USER`.
    pub user: String,
    /// Account that runs `claude auth status` for a login, the login user by default. fleetd
    /// refuses uid 0 and its own uid. Env `FLEETD_LOGIN_STATUS_USER`.
    pub status_user: String,
    /// Owner and group the login directories must carry. Never read from the file or the
    /// environment: `None` resolves `group` and `user` at startup, and a test sets it to skip
    /// that lookup.
    pub access: Option<crate::login::LoginAccess>,
}

fn resolve_login(
    env: &dyn Fn(&str) -> Option<String>,
    [group, user, status_user]: [Option<String>; 3],
) -> Result<LoginConfig, Error> {
    let name = |key: &'static str, var: &str, file: Option<String>| match env(var).or(file) {
        Some(value) if !group_name_ok(&value) => Err(Error::InvalidValue { name: key, value }),
        value => Ok(value),
    };
    let group = name("login_group", "FLEETD_LOGIN_GROUP", group)?;
    let user = name("login_user", "FLEETD_LOGIN_USER", user)?
        .unwrap_or_else(|| crate::shell::BOX_SHELL_USER.to_owned());
    let status_user = name("login_status_user", "FLEETD_LOGIN_STATUS_USER", status_user)?
        .unwrap_or_else(|| user.clone());
    Ok(LoginConfig {
        group,
        user,
        status_user,
        access: None,
    })
}

fn resolve_job_user(
    env: &dyn Fn(&str) -> Option<String>,
    file: Option<String>,
) -> Result<Option<String>, Error> {
    match env("FLEETD_JOB_USER").or(file) {
        Some(user) if !group_name_ok(&user) => Err(Error::InvalidValue {
            name: "job_user",
            value: user,
        }),
        user => Ok(user),
    }
}

fn resolve_queue(bytes: Option<u64>, age_secs: Option<u64>) -> Result<(u64, Duration), Error> {
    Ok((
        nonzero("queue_max_bytes", bytes, DEFAULT_QUEUE_MAX_BYTES)?,
        Duration::from_secs(nonzero(
            "queue_max_age_secs",
            age_secs,
            DEFAULT_QUEUE_MAX_AGE_SECS,
        )?),
    ))
}

fn nonzero(name: &'static str, raw: Option<u64>, default: u64) -> Result<u64, Error> {
    match raw.unwrap_or(default) {
        0 => Err(Error::InvalidValue {
            name,
            value: "0".to_owned(),
        }),
        value => Ok(value),
    }
}

fn resolve_jobs_dir(env: &dyn Fn(&str) -> Option<String>, file: Option<PathBuf>) -> PathBuf {
    let dir = env("FLEETD_JOBS_DIR")
        .map(PathBuf::from)
        .or(file)
        .unwrap_or_else(|| {
            env("STATE_DIRECTORY")
                .as_deref()
                .and_then(first_dir)
                .map_or_else(|| PathBuf::from("jobs"), |dir| dir.join("jobs"))
        });
    std::path::absolute(&dir).unwrap_or(dir)
}

type HookSocket = (Option<PathBuf>, Option<u32>, Option<String>);

fn resolve_hook_socket(
    env: &dyn Fn(&str) -> Option<String>,
    file: HookSocket,
    main_socket: &Path,
) -> Result<HookSocket, Error> {
    let socket = env("FLEETD_HOOK_SOCKET").map(PathBuf::from).or(file.0);
    let uid = match env("FLEETD_HOOK_SOCKET_UID") {
        Some(raw) => Some(raw.parse().map_err(|_| Error::InvalidValue {
            name: "FLEETD_HOOK_SOCKET_UID",
            value: raw,
        })?),
        None => file.1,
    };
    let group = env("FLEETD_HOOK_SOCKET_GROUP").or(file.2);
    check_hook_socket(socket.as_deref(), group.as_deref(), main_socket)?;
    Ok((socket, uid, group))
}

fn check_hook_socket(
    socket: Option<&Path>,
    group: Option<&str>,
    main_socket: &Path,
) -> Result<(), Error> {
    let invalid = |name: &'static str, value: String| Error::InvalidValue { name, value };
    if let Some(socket) = socket
        && (!socket.is_absolute() || socket == main_socket)
    {
        return Err(invalid("hook_socket", socket.display().to_string()));
    }
    match group {
        Some(group) if socket.is_none() || !group_name_ok(group) => {
            Err(invalid("hook_socket_group", group.to_owned()))
        }
        _ => Ok(()),
    }
}

fn resolve_max_turns(raw: Option<i64>) -> Result<u32, Error> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_MAX_TURNS);
    };
    u32::try_from(raw)
        .ok()
        .filter(|turns| (1..=MAX_TURNS_LIMIT).contains(turns))
        .ok_or_else(|| Error::InvalidValue {
            name: "max_turns",
            value: raw.to_string(),
        })
}

fn resolve_max_jobs(raw: Option<i64>) -> Result<usize, Error> {
    let Some(raw) = raw else {
        return Ok(1);
    };
    usize::try_from(raw)
        .ok()
        .filter(|jobs| (1..=crate::poller::MAX_JOBS_LIMIT).contains(jobs))
        .ok_or_else(|| Error::InvalidValue {
            name: "max_jobs",
            value: raw.to_string(),
        })
}

fn resolve_agent_timeout(raw: Option<i64>) -> Result<Duration, Error> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_TIMEOUT);
    };
    u64::try_from(raw)
        .ok()
        .filter(|secs| (1..=MAX_AGENT_TIMEOUT_SECS).contains(secs))
        .map(Duration::from_secs)
        .ok_or_else(|| Error::InvalidValue {
            name: "agent_timeout_secs",
            value: raw.to_string(),
        })
}

fn resolve_ci_deadline(raw: Option<i64>) -> Result<Duration, Error> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_CI_DEADLINE);
    };
    u64::try_from(raw)
        .ok()
        .filter(|secs| (1..=MAX_CI_DEADLINE_SECS).contains(secs))
        .map(Duration::from_secs)
        .ok_or_else(|| Error::InvalidValue {
            name: "ci_deadline_secs",
            value: raw.to_string(),
        })
}

/// NaN fails both comparisons and infinity fails the upper bound, so the range alone keeps the
/// value finite.
fn resolve_max_budget(raw: Option<f64>) -> Result<f64, Error> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_MAX_BUDGET_USD);
    };
    if raw > 0.0 && raw <= MAX_BUDGET_USD_LIMIT {
        Ok(raw)
    } else {
        Err(Error::InvalidValue {
            name: "max_budget_usd",
            value: raw.to_string(),
        })
    }
}

fn resolve_repo_hosts(raw: Option<Vec<String>>) -> Result<Vec<String>, Error> {
    let hosts = raw.map_or_else(
        || DEFAULT_REPO_HOSTS.map(str::to_owned).to_vec(),
        |hosts| hosts.iter().map(|h| h.to_ascii_lowercase()).collect(),
    );
    let bare = |host: &String| {
        !host.is_empty()
            && !host.starts_with(['.', '-'])
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    };
    if hosts.iter().all(bare) {
        Ok(hosts)
    } else {
        Err(Error::InvalidValue {
            name: "repo_hosts",
            value: "<redacted>".to_owned(),
        })
    }
}

impl Config {
    /// Gate for starting telemetry capture.
    ///
    /// # Errors
    ///
    /// [`TelemetryRefused::HostNetnsUnattested`] unless `host_netns_attested` is `true`.
    pub fn require_host_netns(&self) -> Result<(), TelemetryRefused> {
        if self.host_netns_attested {
            Ok(())
        } else {
            Err(TelemetryRefused::HostNetnsUnattested)
        }
    }
}

fn resolve_model_allowlist(raw: Option<Vec<String>>) -> Result<Option<ModelAllowlist>, Error> {
    raw.map(ModelAllowlist::new)
        .transpose()
        .map_err(|e| Error::InvalidValue {
            name: "model_allowlist",
            value: e.to_string(),
        })
}

fn resolve_passthrough(raw: Option<Vec<String>>) -> Result<Vec<String>, Error> {
    let names = raw.unwrap_or_default();
    let valid = |name: &String| {
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !crate::runner::env_forbidden(name)
    };
    if names.iter().all(valid) {
        Ok(names)
    } else {
        Err(Error::InvalidValue {
            name: "agent_env_passthrough",
            value: "<redacted>".to_owned(),
        })
    }
}

fn resolve_token_host(raw: Option<String>, repo_hosts: &[String]) -> Result<Option<String>, Error> {
    let listed = |host: &str| repo_hosts.iter().any(|h| h == host);
    match raw.map(|host| host.to_ascii_lowercase()) {
        Some(host) if listed(&host) => Ok(Some(host)),
        Some(_) => Err(Error::InvalidValue {
            name: "token_host",
            value: "<redacted>".to_owned(),
        }),
        None => Ok(listed(DEFAULT_TOKEN_HOST).then(|| DEFAULT_TOKEN_HOST.to_owned())),
    }
}

fn first_dir(raw: &str) -> Option<PathBuf> {
    raw.split(':')
        .find(|part| !part.is_empty())
        .map(PathBuf::from)
}

fn read(path: &Path) -> Result<String, Error> {
    std::fs::read_to_string(path).map_err(|source| Error::Io {
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use fleet_core::model_allowlist::ModelAllowlistError;

    use super::*;

    #[test]
    fn update_hosts_is_ignored_with_a_key_only_warning() {
        let cfg =
            Config::resolve(Some("update_hosts = [\"forge.example\"]\n"), &env_of(&[])).unwrap();
        assert_eq!(cfg.warnings, vec![UPDATE_HOSTS_IGNORED]);
        assert_eq!(
            UPDATE_HOSTS_IGNORED,
            "update_hosts is ignored; the release host comes from the signed manifest"
        );
        assert!(cfg.warnings.iter().all(|w| !w.contains("forge")));
    }

    #[test]
    fn update_hosts_wildcard_does_not_stop_startup() {
        let got = Config::resolve(Some("update_hosts = [\"*.example.org\"]\n"), &env_of(&[]));
        assert!(got.is_ok(), "{got:?}");
        assert_eq!(got.unwrap().warnings, vec![UPDATE_HOSTS_IGNORED]);
    }

    #[test]
    fn update_hosts_of_any_type_does_not_stop_startup() {
        for value in ["\"x\"", "3", "[1]", "{a=1}", "[\"a\\nb\"]"] {
            let text = format!("update_hosts = {value}\n");
            let got = Config::resolve(Some(&text), &env_of(&[]));
            assert!(got.is_ok(), "{value}: {got:?}");
            assert_eq!(got.unwrap().warnings, vec![UPDATE_HOSTS_IGNORED], "{value}");
        }
    }

    #[test]
    fn update_hosts_absent_gives_no_warning() {
        let none = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(none.warnings, Vec::<&str>::new());
        let other = Config::resolve(Some("egress_observe = true\n"), &env_of(&[])).unwrap();
        assert_eq!(other.warnings, Vec::<&str>::new());
    }

    #[test]
    fn other_unknown_keys_still_stop_startup() {
        let got = Config::resolve(Some("update_hostz = []\n"), &env_of(&[]));
        assert!(got.is_err(), "{got:?}");
    }

    fn caps(text: &str) -> Result<(u32, f64), Error> {
        Config::resolve(Some(text), &env_of(&[])).map(|cfg| (cfg.max_turns, cfg.max_budget_usd))
    }

    #[test]
    fn caps_default_to_100_turns_and_5_dollars() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.max_turns, 100);
        assert!((cfg.max_budget_usd - 5.0).abs() < f64::EPSILON);
    }

    #[test]
    fn valid_caps_are_accepted_including_the_edges() {
        for (text, turns, budget) in [
            ("max_turns = 1", 1, 5.0),
            ("max_turns = 1000", 1000, 5.0),
            ("max_turns = 37", 37, 5.0),
            ("max_budget_usd = 1000.0", 100, 1000.0),
            ("max_budget_usd = 1000", 100, 1000.0),
            ("max_budget_usd = 0.01", 100, 0.01),
            ("max_turns = 2\nmax_budget_usd = 2.5", 2, 2.5),
        ] {
            let (got_turns, got_budget) = caps(text).unwrap();
            assert_eq!(got_turns, turns, "{text}");
            assert!((got_budget - budget).abs() < f64::EPSILON, "{text}");
        }
    }

    #[test]
    fn agent_timeout_defaults_and_accepts_the_edges() {
        let timeout =
            |text: &str| Config::resolve(Some(text), &env_of(&[])).map(|c| c.agent_timeout);
        assert_eq!(
            Config::resolve(None, &env_of(&[])).unwrap().agent_timeout,
            Duration::from_mins(30)
        );
        assert_eq!(
            timeout("agent_timeout_secs = 1").unwrap(),
            Duration::from_secs(1)
        );
        assert_eq!(
            timeout("agent_timeout_secs = 6900").unwrap(),
            Duration::from_secs(MAX_AGENT_TIMEOUT_SECS)
        );
    }

    #[test]
    fn ci_deadline_defaults_and_accepts_the_edges() {
        let deadline =
            |text: &str| Config::resolve(Some(text), &env_of(&[])).map(|c| c.ci_deadline);
        assert_eq!(
            Config::resolve(None, &env_of(&[])).unwrap().ci_deadline,
            Duration::from_mins(15)
        );
        assert_eq!(
            deadline("ci_deadline_secs = 1").unwrap(),
            Duration::from_secs(1)
        );
        assert_eq!(
            deadline("ci_deadline_secs = 7200").unwrap(),
            Duration::from_secs(MAX_CI_DEADLINE_SECS)
        );
    }

    #[test]
    fn invalid_ci_deadlines_fail_startup_naming_the_key() {
        for text in [
            "ci_deadline_secs = 0",
            "ci_deadline_secs = -1",
            "ci_deadline_secs = 7201",
        ] {
            match Config::resolve(Some(text), &env_of(&[])) {
                Err(Error::InvalidValue { name, .. }) => assert_eq!(name, "ci_deadline_secs"),
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    #[test]
    fn invalid_agent_timeouts_fail_startup_naming_the_key() {
        for text in [
            "agent_timeout_secs = 0",
            "agent_timeout_secs = -1",
            "agent_timeout_secs = 6901",
            "agent_timeout_secs = 7200",
        ] {
            match Config::resolve(Some(text), &env_of(&[])) {
                Err(Error::InvalidValue { name, .. }) => assert_eq!(name, "agent_timeout_secs"),
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_unit_runtime_max_outlasts_the_largest_agent_timeout() {
        let unit = include_str!("../../../deploy/fleet-agent@.service");
        assert!(unit.contains("\nRuntimeMaxSec=2h\n"));
        assert_eq!(UNIT_RUNTIME_MAX_SECS, 2 * 60 * 60);
        assert_eq!(
            MAX_AGENT_TIMEOUT_SECS + RUNTIME_MAX_HEADROOM_SECS,
            UNIT_RUNTIME_MAX_SECS
        );
    }

    #[test]
    fn max_jobs_defaults_to_one_and_accepts_one_to_eight_only() {
        let jobs = |text: &str| Config::resolve(Some(text), &env_of(&[])).map(|c| c.max_jobs);
        assert_eq!(jobs("").unwrap(), 1);
        assert_eq!(jobs("max_jobs = 8").unwrap(), 8);
        for text in ["max_jobs = 0", "max_jobs = 9", "max_jobs = -1"] {
            assert!(
                matches!(
                    jobs(text),
                    Err(Error::InvalidValue {
                        name: "max_jobs",
                        ..
                    })
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn invalid_caps_fail_startup_naming_the_key() {
        for (text, name) in [
            ("max_turns = 0", "max_turns"),
            ("max_turns = 1001", "max_turns"),
            ("max_turns = -1", "max_turns"),
            ("max_turns = 4294967297", "max_turns"),
            ("max_budget_usd = nan", "max_budget_usd"),
            ("max_budget_usd = inf", "max_budget_usd"),
            ("max_budget_usd = -inf", "max_budget_usd"),
            ("max_budget_usd = 0", "max_budget_usd"),
            ("max_budget_usd = 0.0", "max_budget_usd"),
            ("max_budget_usd = -1.5", "max_budget_usd"),
            ("max_budget_usd = 1000.01", "max_budget_usd"),
            ("max_budget_usd = 1001", "max_budget_usd"),
        ] {
            match caps(text) {
                Err(Error::InvalidValue { name: got, .. }) => assert_eq!(got, name, "{text}"),
                other => panic!("{text}: {other:?}"),
            }
        }
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn defaults_are_loopback_friendly_and_name_no_host() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.http_port, 7071);
        assert_eq!(cfg.db_path, PathBuf::from("fleetd.db"));
        assert_eq!(cfg.socket_path, PathBuf::from("fleetd.sock"));
        assert_eq!(cfg.box_name, None);
        assert_eq!(cfg.queue_max_bytes, 256 * 1024 * 1024);
        assert_eq!(cfg.queue_max_age, Duration::from_hours(14 * 24));
        assert_eq!(cfg.hook_events.len(), 7);
        assert!(cfg.hook_events.iter().any(|e| e == "PostToolUse"));
        assert!(cfg.hook_events.iter().any(|e| e == "PostToolUseFailure"));
        assert!(!cfg.secrets_file.required);
    }

    #[test]
    fn job_group_defaults_to_unset_and_reads_file_then_env() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.job_group, None);
        let file = "job_group = \"fleet-work\"\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.job_group.as_deref(), Some("fleet-work"));
        let cfg = Config::resolve(Some(file), &env_of(&[("FLEETD_JOB_GROUP", "996")])).unwrap();
        assert_eq!(cfg.job_group.as_deref(), Some("996"));
    }

    #[test]
    fn job_user_defaults_to_unset_reads_file_then_env_and_refuses_junk() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.job_user, None);
        let file = "job_user = \"fleet-job\"\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.job_user.as_deref(), Some("fleet-job"));
        let cfg = Config::resolve(Some(file), &env_of(&[("FLEETD_JOB_USER", "other")])).unwrap();
        assert_eq!(cfg.job_user.as_deref(), Some("other"));
        for bad in ["", "a b", "a:b", "x/y", "a\nb"] {
            let file = format!("job_user = {bad:?}");
            match Config::resolve(Some(&file), &env_of(&[])) {
                Err(Error::InvalidValue { name, .. }) => assert_eq!(name, "job_user", "{bad:?}"),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn login_keys_default_to_the_box_user_and_read_file_then_env() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.login.group, None);
        assert_eq!(cfg.login.user, "user");
        assert_eq!(cfg.login.status_user, "user");
        let file = "login_group = \"fleet-login\"\nlogin_user = \"owner\"\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.login.group.as_deref(), Some("fleet-login"));
        assert_eq!(cfg.login.user, "owner");
        assert_eq!(cfg.login.status_user, "owner");
        let env = env_of(&[
            ("FLEETD_LOGIN_GROUP", "995"),
            ("FLEETD_LOGIN_USER", "other"),
            ("FLEETD_LOGIN_STATUS_USER", "checker"),
        ]);
        let cfg = Config::resolve(Some(file), &env).unwrap();
        assert_eq!(cfg.login.group.as_deref(), Some("995"));
        assert_eq!(cfg.login.user, "other");
        assert_eq!(cfg.login.status_user, "checker");
    }

    #[test]
    fn a_bad_login_name_is_rejected_by_key() {
        for key in ["login_group", "login_user", "login_status_user"] {
            for bad in ["", "a b", "a:b", "x/y", "a\nb"] {
                let file = format!("{key} = {bad:?}");
                match Config::resolve(Some(&file), &env_of(&[])) {
                    Err(Error::InvalidValue { name, .. }) => assert_eq!(name, key, "{bad:?}"),
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    #[test]
    fn a_bad_job_group_is_rejected_by_name() {
        for bad in ["", "a b", "a:b", "x/y"] {
            let file = format!("job_group = {bad:?}");
            let name = match Config::resolve(Some(&file), &env_of(&[])) {
                Err(Error::InvalidValue { name, .. }) => name,
                other => panic!("{other:?}"),
            };
            assert_eq!(name, "job_group", "{bad:?}");
        }
    }

    #[test]
    fn hook_socket_keys_default_to_unset() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.hook_socket, None);
        assert_eq!(cfg.hook_socket_uid, None);
        assert_eq!(cfg.hook_socket_group, None);
    }

    #[test]
    fn hook_socket_keys_come_from_the_file_and_env_overrides_them() {
        let file = "hook_socket = \"/run/a/hook.sock\"\nhook_socket_uid = 7\nhook_socket_group = \"fleet-work\"\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.hook_socket, Some(PathBuf::from("/run/a/hook.sock")));
        assert_eq!(cfg.hook_socket_uid, Some(7));
        assert_eq!(cfg.hook_socket_group.as_deref(), Some("fleet-work"));
        let env = env_of(&[
            ("FLEETD_HOOK_SOCKET", "/run/b/hook.sock"),
            ("FLEETD_HOOK_SOCKET_UID", "8"),
            ("FLEETD_HOOK_SOCKET_GROUP", "other"),
        ]);
        let cfg = Config::resolve(Some(file), &env).unwrap();
        assert_eq!(cfg.hook_socket, Some(PathBuf::from("/run/b/hook.sock")));
        assert_eq!(cfg.hook_socket_uid, Some(8));
        assert_eq!(cfg.hook_socket_group.as_deref(), Some("other"));
    }

    #[test]
    fn invalid_hook_socket_keys_fail_startup_naming_the_key() {
        let named =
            |file: &str, env: &[(&str, &str)]| match Config::resolve(Some(file), &env_of(env)) {
                Err(Error::InvalidValue { name, .. }) => name,
                other => panic!("{other:?}"),
            };
        assert_eq!(named("hook_socket = \"hook.sock\"", &[]), "hook_socket");
        assert_eq!(
            named("socket_path = \"/a/s\"\nhook_socket = \"/a/s\"", &[]),
            "hook_socket"
        );
        assert_eq!(
            named("hook_socket_group = \"fleet-work\"", &[]),
            "hook_socket_group"
        );
        for bad in ["", "a b", "a/b", "a:b"] {
            let file = format!("hook_socket = \"/a/h\"\nhook_socket_group = {bad:?}");
            assert_eq!(named(&file, &[]), "hook_socket_group", "{bad:?}");
        }
        assert_eq!(
            named("", &[("FLEETD_HOOK_SOCKET_UID", "-1")]),
            "FLEETD_HOOK_SOCKET_UID"
        );
    }

    #[test]
    fn a_relative_gh_bin_is_rejected_at_load_naming_the_key() {
        for bad in ["gh", "bin/gh", "./gh", "../gh", ""] {
            let file = format!("gh_bin = {bad:?}\n");
            match Config::resolve(Some(&file), &env_of(&[])) {
                Err(Error::InvalidValue { name, .. }) => assert_eq!(name, "gh_bin", "{bad:?}"),
                other => panic!("{bad:?}: {other:?}"),
            }
        }
        let cfg = Config::resolve(Some("gh_bin = \"/opt/gh\"\n"), &env_of(&[])).unwrap();
        assert_eq!(cfg.gh_bin, PathBuf::from("/opt/gh"));
    }

    #[test]
    fn the_default_gh_bin_is_absolute_and_comes_from_the_fixed_dir_list() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert!(cfg.gh_bin.is_absolute(), "{:?}", cfg.gh_bin);
        assert!(cfg.gh_bin.ends_with("gh"));
        let tmp = tempfile::TempDir::new().unwrap();
        let (first, second) = (tmp.path().join("a"), tmp.path().join("b"));
        for dir in [&first, &second] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("gh"), "").unwrap();
        }
        let dirs = [first.to_str().unwrap(), second.to_str().unwrap()];
        assert_eq!(resolve_gh_bin_in(None, &dirs).unwrap(), first.join("gh"));
        assert_eq!(
            resolve_gh_bin_in(None, &["/nonexistent-dir-for-gh"]).unwrap(),
            PathBuf::from(GH_FALLBACK)
        );
        assert_eq!(
            resolve_gh_bin_in(Some(PathBuf::from("/opt/gh")), &dirs).unwrap(),
            PathBuf::from("/opt/gh")
        );
    }

    #[test]
    fn job_settings_default_to_a_cautious_agent() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.claude_bin, PathBuf::from("claude"));
        assert!(cfg.gh_bin.is_absolute());
        assert!(!cfg.disposable);
        assert!(!cfg.host_netns_attested);
        assert_eq!(
            cfg.require_host_netns(),
            Err(TelemetryRefused::HostNetnsUnattested)
        );
        assert_eq!(cfg.kimi_bin, PathBuf::from("kimi"));
        let file = "claude_bin = \"/opt/claude\"\nkimi_bin = \"/opt/kimi\"\ngh_bin = \"/opt/gh\"\ndisposable = true\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.kimi_bin, PathBuf::from("/opt/kimi"));
        assert_eq!(cfg.claude_bin, PathBuf::from("/opt/claude"));
        assert_eq!(cfg.gh_bin, PathBuf::from("/opt/gh"));
        assert!(cfg.disposable);
        assert!(!cfg.host_netns_attested);
        let attested = Config::resolve(Some("host_netns_attested = true\n"), &env_of(&[])).unwrap();
        assert!(attested.host_netns_attested);
        assert_eq!(attested.require_host_netns(), Ok(()));
        assert_eq!(
            TelemetryRefused::HostNetnsUnattested.to_string(),
            "telemetry needs host_netns_attested = true in the fleetd config"
        );
        assert_eq!(cfg.agent_config_dir, None);
        assert_eq!(cfg.agent_env_passthrough, Vec::<String>::new());
        assert_eq!(cfg.jobs_dir, std::path::absolute("jobs").unwrap());
        assert!(cfg.jobs_dir.is_absolute());
        let state = |name: &str| (name == "STATE_DIRECTORY").then(|| "/var/lib/fleetd".to_owned());
        let cfg = Config::resolve(None, &state).unwrap();
        assert_eq!(cfg.jobs_dir, PathBuf::from("/var/lib/fleetd/jobs"));
        let cfg = Config::resolve(Some("jobs_dir = \"/srv/j\"\n"), &state).unwrap();
        assert_eq!(cfg.jobs_dir, PathBuf::from("/srv/j"));
    }

    #[test]
    fn agent_keys_resolve_and_a_credential_name_is_rejected() {
        let file = "agent_config_dir = \"/etc/fleetd/agent\"\nagent_env_passthrough = [\"ANTHROPIC_BASE_URL\", \"CLAUDE_CODE_USE_BEDROCK\"]\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(
            cfg.agent_config_dir,
            Some(PathBuf::from("/etc/fleetd/agent"))
        );
        assert_eq!(
            cfg.agent_env_passthrough,
            ["ANTHROPIC_BASE_URL", "CLAUDE_CODE_USE_BEDROCK"]
        );
        for bad in [
            "GH_TOKEN",
            "FLEETD_ASKPASS",
            "FLEET_TOKEN",
            "A=B",
            "",
            "1X",
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "otel_sdk_disabled",
            "CLAUDE_CODE_ENABLE_TELEMETRY",
        ] {
            let file = format!("agent_env_passthrough = [\"{bad}\"]\n");
            assert!(Config::resolve(Some(&file), &env_of(&[])).is_err(), "{bad}");
        }
    }

    #[test]
    fn fetch_and_egress_default_to_allow_all_public_and_no_egress_hosts() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.fetch_policy, FetchPolicy::AllowAllPublicHosts);
        assert_eq!(cfg.fetch_caps, FetchCaps::default());
        assert_eq!(cfg.egress_allow, Vec::new());
        assert!(!cfg.egress_observe);
    }

    #[test]
    fn update_keys_default_to_the_adr_trust_root() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.update_trust_root, Path::new("/etc/fleetd/update.pub"));
        assert_eq!(cfg.update_trust_source, TrustSource::Default);
        let set = Config::resolve(
            Some("update_trust_root = \"/srv/k.pub\"\nupdate_hosts = [\"forge.example\"]\n"),
            &env_of(&[]),
        )
        .unwrap();
        assert_eq!(set.update_trust_root, Path::new("/srv/k.pub"));
        assert_eq!(set.update_trust_source, TrustSource::Explicit);
    }

    #[test]
    fn egress_observe_reads_a_boolean_and_rejects_other_types() {
        let on = Config::resolve(Some("egress_observe = true\n"), &env_of(&[])).unwrap();
        assert!(on.egress_observe);
        let off = Config::resolve(Some("egress_observe = false\n"), &env_of(&[])).unwrap();
        assert!(!off.egress_observe);
        assert!(Config::resolve(Some("egress_observe = \"yes\"\n"), &env_of(&[])).is_err());
    }

    #[test]
    fn fetch_and_egress_keys_resolve() {
        let file = "fetch_policy = \"allowlist\"\nfetch_allow = [\"Docs.Example\", \"*.example.org\"]\nfetch_max_body_bytes = 2048\nfetch_max_decoded_bytes = 4096\nfetch_connect_timeout_secs = 3\nfetch_total_timeout_secs = 9\nfetch_max_redirects = 2\nfetch_max_per_job = 7\negress_allow = [\"api.example\"]\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(
            cfg.fetch_policy,
            FetchPolicy::Allowlist(vec![
                HostPattern::Exact("docs.example".to_owned()),
                HostPattern::Subdomain("example.org".to_owned()),
            ])
        );
        let caps = cfg.fetch_caps;
        assert_eq!(
            (
                caps.max_body_bytes,
                caps.max_decoded_bytes,
                caps.max_redirects
            ),
            (2048, 4096, 2)
        );
        assert_eq!(caps.connect_timeout, Duration::from_secs(3));
        assert_eq!(caps.total_timeout, Duration::from_secs(9));
        assert_eq!(caps.max_fetches_per_job, 7);
        assert_eq!(caps.max_url_bytes, FetchCaps::default().max_url_bytes);
        assert_eq!(
            cfg.egress_allow,
            vec![HostPattern::Exact("api.example".to_owned())]
        );
        let explicit = Config::resolve(Some("fetch_policy = \"allow_all_public\"\n"), &env_of(&[]));
        assert_eq!(
            explicit.unwrap().fetch_policy,
            FetchPolicy::AllowAllPublicHosts
        );
        let env = env_of(&[
            ("FLEETD_FETCH_POLICY", "allowlist"),
            ("FLEETD_EGRESS_ALLOW", "x.example"),
        ]);
        let cfg = Config::resolve(None, &env).unwrap();
        assert_eq!(cfg.fetch_policy, FetchPolicy::AllowAllPublicHosts);
        assert_eq!(cfg.egress_allow, Vec::new());
    }

    #[test]
    fn fetch_caps_accept_their_edges_and_reject_the_next_value() {
        let table: [(&str, i64, i64); 6] = [
            ("fetch_max_body_bytes", 1, 64 * 1024 * 1024),
            ("fetch_max_decoded_bytes", 1, 256 * 1024 * 1024),
            ("fetch_connect_timeout_secs", 1, 60),
            ("fetch_total_timeout_secs", 1, 300),
            ("fetch_max_redirects", 0, 10),
            ("fetch_max_per_job", 1, 1000),
        ];
        let resolve = |name: &str, value: i64| {
            let extra = match name {
                "fetch_max_decoded_bytes" => "fetch_max_body_bytes = 1\n",
                "fetch_total_timeout_secs" => "fetch_connect_timeout_secs = 1\n",
                _ => "",
            };
            Config::resolve(Some(&format!("{extra}{name} = {value}\n")), &env_of(&[]))
        };
        for (name, low, high) in table {
            assert!(resolve(name, low).is_ok(), "{name} {low}");
            assert!(resolve(name, high).is_ok(), "{name} {high}");
            for bad in [low - 1, high + 1] {
                match resolve(name, bad) {
                    Err(Error::InvalidValue { name: got, .. }) => assert_eq!(got, name),
                    other => panic!("{name} {bad}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn invalid_fetch_and_egress_keys_fail_startup_naming_the_key() {
        let cases = [
            ("fetch_policy = \"open\"\n", "fetch_policy"),
            ("fetch_policy = \"allowlist\"\n", "fetch_allow"),
            ("fetch_allow = [\"a.example\"]\n", "fetch_allow"),
            (
                "fetch_policy = \"allow_all_public\"\nfetch_allow = [\"a.example\"]\n",
                "fetch_allow",
            ),
            (
                "fetch_policy = \"allowlist\"\nfetch_allow = [\"10.0.0.1\"]\n",
                "fetch_allow",
            ),
            (
                "fetch_policy = \"allowlist\"\nfetch_allow = [\"*\"]\n",
                "fetch_allow",
            ),
            ("egress_allow = [\"a b\"]\n", "egress_allow"),
            ("egress_allow = [\"*.com\"]\n", "egress_allow"),
            ("egress_allow = [\"\"]\n", "egress_allow"),
            (
                "fetch_max_body_bytes = 100\nfetch_max_decoded_bytes = 99\n",
                "fetch_max_decoded_bytes",
            ),
            (
                "fetch_connect_timeout_secs = 10\nfetch_total_timeout_secs = 9\n",
                "fetch_total_timeout_secs",
            ),
        ];
        for (text, key) in cases {
            match Config::resolve(Some(text), &env_of(&[])) {
                Err(Error::InvalidValue { name, .. }) => assert_eq!(name, key, "{text}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        let empty = "fetch_policy = \"allowlist\"\nfetch_allow = []\n";
        let cfg = Config::resolve(Some(empty), &env_of(&[])).unwrap();
        assert_eq!(cfg.fetch_policy, FetchPolicy::Allowlist(Vec::new()));
    }

    #[test]
    fn state_and_runtime_directories_set_defaults() {
        let env = env_of(&[
            ("STATE_DIRECTORY", "/var/lib/fleetd:/other"),
            ("RUNTIME_DIRECTORY", "/run/fleetd"),
        ]);
        let cfg = Config::resolve(None, &env).unwrap();
        assert_eq!(cfg.db_path, PathBuf::from("/var/lib/fleetd/queue.db"));
        assert_eq!(cfg.socket_path, PathBuf::from("/run/fleetd/fleetd.sock"));
    }

    #[test]
    fn env_overrides_file() {
        let file = "http_port = 9000\ndb_path = \"/f/q.db\"\nbox_name = \"from-file\"\nqueue_max_bytes = 10\nqueue_max_age_secs = 60\nhook_events = [\"Stop\"]\n";
        let env = env_of(&[
            ("FLEETD_PORT", "9100"),
            ("FLEETD_DB", "/e/q.db"),
            ("FLEETD_SOCKET", "/e/s.sock"),
            ("FLEET_BOX_NAME", "from-env"),
            ("FLEETD_SECRETS_FILE", "/e/secrets"),
        ]);
        let cfg = Config::resolve(Some(file), &env).unwrap();
        assert_eq!(cfg.http_port, 9100);
        assert_eq!(cfg.db_path, PathBuf::from("/e/q.db"));
        assert_eq!(cfg.socket_path, PathBuf::from("/e/s.sock"));
        assert_eq!(cfg.box_name.as_deref(), Some("from-env"));
        assert_eq!(cfg.queue_max_bytes, 10);
        assert_eq!(cfg.queue_max_age, Duration::from_secs(60));
        assert_eq!(cfg.hook_events, vec!["Stop".to_owned()]);
        assert!(cfg.secrets_file.required);
    }

    #[test]
    fn empty_env_values_count_as_unset() {
        let env = env_of(&[
            ("FLEETD_DB", ""),
            ("FLEETD_SOCKET", ""),
            ("FLEET_BOX_NAME", ""),
            ("FLEETD_SECRETS_FILE", ""),
            ("FLEETD_PORT", ""),
        ]);
        let file = "db_path = \"/f/q.db\"\nbox_name = \"from-file\"\nhttp_port = 9000\n";
        let cfg = Config::resolve(Some(file), &env).unwrap();
        assert_eq!(cfg.db_path, PathBuf::from("/f/q.db"));
        assert_eq!(cfg.box_name.as_deref(), Some("from-file"));
        assert_eq!(cfg.http_port, 9000);
        assert!(!cfg.secrets_file.required);
    }

    #[test]
    fn zero_queue_caps_are_rejected() {
        assert!(Config::resolve(Some("queue_max_bytes = 0"), &env_of(&[])).is_err());
        assert!(Config::resolve(Some("queue_max_age_secs = 0"), &env_of(&[])).is_err());
    }

    #[test]
    fn file_values_apply_without_env() {
        let cfg = Config::resolve(Some("http_port = 9000"), &env_of(&[])).unwrap();
        assert_eq!(cfg.http_port, 9000);
    }

    #[test]
    fn repo_hosts_default_to_github_and_normalise_case() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.repo_hosts, vec!["github.com".to_owned()]);
        assert!(!cfg.allow_file_repos);
        let file = "repo_hosts = [\"Git.Example.com\", \"github.com\"]";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.repo_hosts, ["git.example.com", "github.com"]);
        let cfg = Config::resolve(Some("repo_hosts = []"), &env_of(&[])).unwrap();
        assert_eq!(cfg.repo_hosts, Vec::<String>::new());
    }

    fn toml_string(raw: &str) -> String {
        let body: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':' | '/' | '[' | ']')
                {
                    c.to_string()
                } else {
                    format!("\\u{:04X}", u32::from(c))
                }
            })
            .collect();
        format!("\"{body}\"")
    }

    #[test]
    fn model_allowlist_is_none_when_the_key_is_absent() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.model_allowlist, None);
        let cfg = Config::resolve(Some("max_turns = 3"), &env_of(&[])).unwrap();
        assert_eq!(cfg.model_allowlist, None);
    }

    #[test]
    fn model_allowlist_parses_into_the_core_list_in_order() {
        let file = "model_allowlist = [\"claude-opus-4-1\", \"claude-sonnet-4-5\"]";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        let list = cfg.model_allowlist.unwrap();
        assert_eq!(list.entries(), ["claude-opus-4-1", "claude-sonnet-4-5"]);
        assert_eq!(list.check("claude-opus-4-1"), Ok(()));
        assert!(list.check("gpt-5").is_err());
    }

    #[test]
    fn model_allowlist_parses_with_the_default_config_shape() {
        let cfg = Config::resolve(Some("model_allowlist = [\"a\"]"), &env_of(&[])).unwrap();
        assert!(cfg.socket_path.is_relative());
        assert!(cfg.db_path.is_relative());
        assert!(cfg.model_allowlist.unwrap().allows("a"));
    }

    #[test]
    fn model_allowlist_empty_list_is_a_startup_error() {
        match Config::resolve(Some("model_allowlist = []"), &env_of(&[])) {
            Err(Error::InvalidValue { name, value }) => {
                assert_eq!(name, "model_allowlist");
                assert_eq!(value, ModelAllowlistError::Empty.to_string());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn model_allowlist_hostile_entries_fail_startup_without_echo() {
        let over_long = "m".repeat(fleet_core::model_allowlist::MAX_ENTRY_BYTES + 1);
        let many: Vec<String> = (0..=fleet_core::model_allowlist::MAX_ENTRIES)
            .map(|i| format!("m{i}"))
            .collect();
        let cases: Vec<(&str, Vec<String>, ModelAllowlistError)> = vec![
            ("cr", vec!["a\rb".into()], ModelAllowlistError::BadEntry),
            ("crlf", vec!["a\r\nb".into()], ModelAllowlistError::BadEntry),
            ("lf", vec!["a\nb".into()], ModelAllowlistError::BadEntry),
            (
                "nel",
                vec!["a\u{85}b".into()],
                ModelAllowlistError::BadEntry,
            ),
            (
                "line separator",
                vec!["a\u{2028}b".into()],
                ModelAllowlistError::BadEntry,
            ),
            ("space", vec!["a b".into()], ModelAllowlistError::BadEntry),
            (
                "trailing space",
                vec!["a ".into()],
                ModelAllowlistError::BadEntry,
            ),
            ("tab", vec!["a\tb".into()], ModelAllowlistError::BadEntry),
            (
                "non-ascii",
                vec!["mod\u{e9}l".into()],
                ModelAllowlistError::BadEntry,
            ),
            ("comma", vec!["a,b".into()], ModelAllowlistError::BadEntry),
            (
                "empty entry",
                vec![String::new()],
                ModelAllowlistError::EmptyEntry,
            ),
            (
                "duplicate",
                vec!["a".into(), "a".into()],
                ModelAllowlistError::Duplicate,
            ),
            (
                "over long",
                vec![over_long],
                ModelAllowlistError::EntryTooLong,
            ),
            ("over many", many, ModelAllowlistError::TooMany),
        ];
        for (label, entries, want) in cases {
            let quoted: Vec<String> = entries.iter().map(|e| toml_string(e)).collect();
            let file = format!("model_allowlist = [{}]", quoted.join(", "));
            match Config::resolve(Some(&file), &env_of(&[])) {
                Err(Error::InvalidValue { name, value }) => {
                    assert_eq!(name, "model_allowlist", "{label}");
                    assert_eq!(value, want.to_string(), "{label}");
                }
                other => panic!("{label}: {other:?}"),
            }
        }
    }

    #[test]
    fn repo_hosts_reject_anything_but_a_bare_host() {
        for bad in [
            "",
            "a b",
            "a/b",
            "a:443",
            "u@h",
            "-h",
            ".h",
            "a,b",
            "https://h",
        ] {
            let file = format!("repo_hosts = [\"{bad}\"]");
            assert!(Config::resolve(Some(&file), &env_of(&[])).is_err(), "{bad}");
        }
    }

    #[test]
    fn token_host_defaults_to_github_when_listed() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(cfg.token_host.as_deref(), Some("github.com"));
        let file = "repo_hosts = [\"gitlab.com\", \"github.com\"]";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.token_host.as_deref(), Some("github.com"));
        let cfg = Config::resolve(Some("repo_hosts = [\"gitlab.com\"]"), &env_of(&[])).unwrap();
        assert_eq!(cfg.token_host, None);
        let cfg = Config::resolve(Some("repo_hosts = []"), &env_of(&[])).unwrap();
        assert_eq!(cfg.token_host, None);
    }

    #[test]
    fn token_host_names_one_listed_host_and_normalises_case() {
        let file = "repo_hosts = [\"github.com\", \"gitlab.com\"]\ntoken_host = \"GitLab.com\"";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.token_host.as_deref(), Some("gitlab.com"));
    }

    #[test]
    fn token_host_outside_repo_hosts_is_rejected_and_has_no_env_override() {
        for file in [
            "token_host = \"gitlab.com\"",
            "repo_hosts = []\ntoken_host = \"github.com\"",
            "token_host = \"\"",
        ] {
            assert!(Config::resolve(Some(file), &env_of(&[])).is_err(), "{file}");
        }
        let env = env_of(&[("FLEETD_TOKEN_HOST", "evil.example")]);
        let cfg = Config::resolve(None, &env).unwrap();
        assert_eq!(cfg.token_host.as_deref(), Some("github.com"));
    }

    #[test]
    fn no_file_key_or_env_admits_local_repos() {
        assert!(Config::resolve(Some("allow_file = true"), &env_of(&[])).is_err());
        assert!(Config::resolve(Some("allow_file_repos = true"), &env_of(&[])).is_err());
        let env = env_of(&[("FLEETD_ALLOW_FILE", "1"), ("FLEETD_ALLOW_FILE_REPOS", "1")]);
        assert!(!Config::resolve(None, &env).unwrap().allow_file_repos);
    }

    #[test]
    fn rejects_bad_port_and_unknown_keys() {
        assert!(Config::resolve(None, &env_of(&[("FLEETD_PORT", "nope")])).is_err());
        assert!(Config::resolve(Some("bogus = 1"), &env_of(&[])).is_err());
    }

    const FULL_MISE: &str = "[mise]\nversion = \"2024.11.3\"\nsha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\nsignature_path = \"etc/mise.minisig\"\npublic_key_path = \"etc/mise.pub\"\n";

    fn mise_without(key: &str) -> String {
        FULL_MISE
            .lines()
            .filter(|line| !line.starts_with(key))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn job_uid_reads_file_then_env_defaults_to_unset_and_refuses_root_and_junk() {
        assert_eq!(Config::resolve(None, &env_of(&[])).unwrap().job_uid, None);
        let file = "job_uid = 990\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!((cfg.job_uid, cfg.tool_cache_uid), (Some(990), None));
        let env = env_of(&[("FLEETD_JOB_UID", "991")]);
        let cfg = Config::resolve(Some(file), &env).unwrap();
        assert_eq!(cfg.job_uid, Some(991));
        for raw in ["0", "-1", "+5", "4294967295", "x", "99999999999"] {
            let pairs = [("FLEETD_JOB_UID", raw)];
            let env = env_of(&pairs);
            match Config::resolve(None, &env) {
                Err(Error::InvalidValue { name, .. }) => assert_eq!(name, "job_uid", "{raw:?}"),
                other => panic!("{raw:?} accepted: {other:?}"),
            }
        }
        for file in ["job_uid = 0\n", "job_uid = 4294967295\n", "job_uid = -1\n"] {
            assert!(
                Config::resolve(Some(file), &env_of(&[])).is_err(),
                "{file:?}"
            );
        }
    }

    #[test]
    fn tool_cache_uid_reads_file_then_env_and_defaults_to_unset() {
        assert_eq!(
            Config::resolve(None, &env_of(&[])).unwrap().tool_cache_uid,
            None
        );
        let file = "tool_cache_uid = 990\n";
        let cfg = Config::resolve(Some(file), &env_of(&[])).unwrap();
        assert_eq!(cfg.tool_cache_uid, Some(990));
        let env = env_of(&[("FLEETD_TOOL_CACHE_UID", "991")]);
        let cfg = Config::resolve(Some(file), &env).unwrap();
        assert_eq!(cfg.tool_cache_uid, Some(991));
        let top = (u32::MAX - 1).to_string();
        assert_eq!(
            Config::resolve(None, &env_of(&[("FLEETD_TOOL_CACHE_UID", top.as_str())]))
                .unwrap()
                .tool_cache_uid,
            Some(u32::MAX - 1)
        );
    }

    #[test]
    fn a_bad_tool_cache_uid_is_refused_by_name() {
        for raw in [
            "abc",
            "-1",
            "+5",
            " 5",
            "5 ",
            "1.5",
            "0x10",
            "4294967296",
            "0",
            "4294967295",
            "٣",
            "5\n",
        ] {
            match Config::resolve(None, &env_of(&[("FLEETD_TOOL_CACHE_UID", raw)])) {
                Err(Error::InvalidValue { name, .. }) => {
                    assert_eq!(name, "tool_cache_uid", "{raw:?}");
                }
                other => panic!("{raw:?}: {other:?}"),
            }
        }
        for file in ["tool_cache_uid = 0\n", "tool_cache_uid = 4294967295\n"] {
            assert!(
                matches!(
                    Config::resolve(Some(file), &env_of(&[])),
                    Err(Error::InvalidValue {
                        name: "tool_cache_uid",
                        ..
                    })
                ),
                "{file}"
            );
        }
        for file in [
            "tool_cache_uid = -1\n",
            "tool_cache_uid = 4294967296\n",
            "tool_cache_uid = \"5\"\n",
        ] {
            assert!(Config::resolve(Some(file), &env_of(&[])).is_err(), "{file}");
        }
    }

    #[test]
    fn the_cache_owner_is_required_exactly_when_mise_is_set() {
        let plain = Config::resolve(None, &env_of(&[])).unwrap();
        assert_eq!(plain.tool_cache_owner().unwrap(), None);
        let uid_only = Config::resolve(Some("tool_cache_uid = 990\n"), &env_of(&[])).unwrap();
        assert_eq!(uid_only.tool_cache_owner().unwrap(), None);
        let mise_only = Config::resolve(Some(FULL_MISE), &env_of(&[])).unwrap();
        match mise_only.tool_cache_owner() {
            Err(Error::InvalidValue { name, value }) => {
                assert_eq!(name, "tool_cache_uid");
                assert!(value.contains("required"), "{value}");
            }
            other => panic!("{other:?}"),
        }
        let both = format!("tool_cache_uid = 990\n{FULL_MISE}");
        let both = Config::resolve(Some(&both), &env_of(&[])).unwrap();
        assert_eq!(both.tool_cache_owner().unwrap(), Some(990));
    }

    #[test]
    fn mise_section_absent_gives_no_pins() {
        let cfg = Config::resolve(None, &env_of(&[])).unwrap();
        assert!(cfg.mise.is_none());
        assert!(cfg.mise_pins().unwrap().is_none());
    }

    #[test]
    fn mise_section_full_builds_pins_with_relative_paths_kept() {
        let cfg = Config::resolve(Some(FULL_MISE), &env_of(&[])).unwrap();
        let raw = cfg.mise.as_ref().unwrap();
        assert_eq!(
            raw.signature_path.as_deref(),
            Some(Path::new("etc/mise.minisig"))
        );
        assert!(cfg.mise_pins().unwrap().is_some());
    }

    #[test]
    fn mise_section_missing_each_pin_names_it() {
        for key in ["version", "sha256", "signature_path", "public_key_path"] {
            let cfg = Config::resolve(Some(&mise_without(key)), &env_of(&[])).unwrap();
            match cfg.mise_pins() {
                Err(ToolsError::MissingPin(name)) => assert_eq!(name, key),
                other => panic!("{key}: {other:?}"),
            }
        }
    }

    #[test]
    fn mise_section_empty_names_the_first_missing_pin() {
        let cfg = Config::resolve(Some("[mise]\n"), &env_of(&[])).unwrap();
        assert!(matches!(
            cfg.mise_pins(),
            Err(ToolsError::MissingPin("version"))
        ));
    }

    #[test]
    fn mise_section_rejects_unknown_keys() {
        let text = format!("{FULL_MISE}extra = 1\n");
        assert!(matches!(
            Config::resolve(Some(&text), &env_of(&[])),
            Err(Error::ConfigFile(_))
        ));
    }
}
