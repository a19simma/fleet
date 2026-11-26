//! Std-only stand-in for `claude` in the box simulation image (ADR-0127).
//!
//! [`run`] plays one invocation: `--version`, `auth status`, `auth login`, or a `-p` run that
//! replays a scenario from [`Config::scenario_dir`]. A prompt carrying `[[fake:<name>]]` picks
//! `<name>.jsonl`. Every other seam is a [`Config`] field, never an environment variable.
//!
//! A scenario file holds stream-json lines, replayed as written with `session_id` replaced, and
//! these directives:
//!
//! - `@wait-file <path>`: wait until the path exists, relative to the working directory.
//! - `@gate <name>`: create `<name>.reached` in the working directory, then wait for `<name>.open`.
//! - `@auth-status exit=N`: make later `auth status` runs exit `N` until the next login.
//! - `@result-401`: end the run on a 401 result, until the next login.
//! - `@ask <tool> <json>`: call an MCP tool of the `--mcp-config` server as the model would.

#![expect(
    clippy::redundant_pub_crate,
    reason = "conflicts with unreachable_pub in private modules"
)]

mod args;
mod auth;
mod hooks;
mod json;
mod mcp;
mod player;
mod scenario;
mod time;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

pub use mcp::{McpPipe, McpServer, McpSpawn, ProcessSpawn};

/// The version `--version` prints and the init line reports.
pub const CLAUDE_VERSION: &str = "2.1.289";

/// Where scenario files live in the image.
pub const SCENARIO_DIR: &str = "/etc/fake-claude";

/// Everything one invocation reads from outside its arguments.
pub struct Config {
    /// Directory of `<name>.jsonl` scenario files.
    pub scenario_dir: PathBuf,
    /// The program run as `<program> hook <Event>`.
    pub hook_program: PathBuf,
    /// The Claude config directory: credentials, session records and state files.
    pub config_dir: PathBuf,
    /// The working directory, for `@wait-file`, `@gate` and hook payloads.
    pub cwd: PathBuf,
    /// Whether `CLAUDE_CODE_OAUTH_TOKEN` is set, which makes `auth status` ready.
    pub env_token: bool,
    /// Milliseconds a login stays valid.
    pub login_ttl_ms: u64,
    /// Delay between checks while waiting on a file.
    pub poll_every: Duration,
    /// Longest a wait directive blocks before the run fails.
    pub wait_limit: Duration,
    /// How MCP servers are started.
    pub spawn: Box<dyn McpSpawn>,
}

impl Config {
    /// The configuration of the shipped binary, from the environment `claude` itself reads.
    #[must_use]
    pub fn from_env() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR").map_or_else(
            || {
                std::env::var_os("HOME")
                    .map_or_else(|| cwd.clone(), PathBuf::from)
                    .join(".claude")
            },
            PathBuf::from,
        );
        Self {
            scenario_dir: PathBuf::from(SCENARIO_DIR),
            hook_program: PathBuf::from("fleetd"),
            config_dir,
            cwd,
            env_token: std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_some_and(|v| !v.is_empty()),
            login_ttl_ms: 8 * 60 * 60 * 1000,
            poll_every: Duration::from_millis(100),
            wait_limit: Duration::from_secs(3600),
            spawn: Box::new(ProcessSpawn),
        }
    }
}

/// Plays one invocation and returns its exit code.
pub fn run(
    config: &Config,
    args: &[String],
    stdin: &mut dyn BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let outcome = match args::parse(args) {
        Ok(args::Command::Version) => writeln!(stdout, "{CLAUDE_VERSION} (Claude Code)")
            .map(|()| 0)
            .map_err(player::Failure::from),
        Ok(args::Command::AuthStatus) => auth::status(config, stdout).map_err(Into::into),
        Ok(args::Command::AuthLogin) => {
            auth::login(config, stdin, stdout, stderr).map_err(Into::into)
        }
        Ok(args::Command::Print(print)) => player::play(config, &print, stdout),
        Err(message) => Err(player::Failure::usage(message)),
    };
    match outcome {
        Ok(code) => code,
        Err(failure) => {
            let _ = writeln!(stderr, "error: {failure}");
            failure.code()
        }
    }
}
