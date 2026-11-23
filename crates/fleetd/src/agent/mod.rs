//! The agent CLI a Job runs under (ADR-0044).
//!
//! [`AgentRunner`] owns what differs between agent CLIs. Only `claude` exists; the [`resolve`]
//! table maps a `Job.agent` name to its runner. The command line of a `claude` job is built in
//! `runner.rs` from `claude_bin`, not through [`AgentRunner::program`]. The server holds no agent
//! credential (ADR-0118), so a job runs under a box-local Claude login or not at all, and the
//! `codex` and `kimi` runners are gone.

pub mod notes;

mod claude;

pub use claude::{API_KEY_ENV, NAME as CLAUDE, OAUTH_TOKEN_ENV, TelemetryEnv, TelemetryEnvError};

use std::path::Path;

use crate::runner::RunConfig;

/// Fixed failure message for a Job whose `agent` names no runner.
pub const ERR_UNKNOWN_AGENT: &str = "agent is not supported";

/// The `Job.agent` names of the runners ADR-0118 removed. Their API keys lived in the server.
pub(crate) const REMOVED: [&str; 2] = ["codex", "kimi"];

/// True when `agent` names a runner ADR-0118 removed. Such a Job fails like a Job with no login,
/// with [`crate::cred::ERR_NO_AGENT`], before anything launches.
#[must_use]
pub(crate) fn is_removed(agent: &str) -> bool {
    REMOVED.contains(&agent)
}

/// What differs between agent CLIs.
pub trait AgentRunner: Send + Sync {
    /// The name a `Job.agent` carries for this runner.
    fn name(&self) -> &'static str;

    /// The executable that starts this agent.
    fn program<'a>(&self, config: &'a RunConfig) -> &'a Path;

    /// The environment variable that points the CLI at its config directory.
    fn config_dir_env(&self) -> &'static str;

    /// The model API host names this runner calls, exact names only.
    ///
    /// The proxy allows each only when it lies inside the Box `egress_allow` ceiling
    /// (ADR-0038). Declaring a host never adds it to that ceiling.
    fn model_hosts(&self) -> &'static [&'static str];
}

/// The runner for the `agent` field of a Job.
///
/// An empty name comes from servers that predate the field and means `claude`. Any other
/// name that no runner claims returns `None`. The job start fails the Job with
/// [`ERR_UNKNOWN_AGENT`]; the other callers skip their runner-specific step.
#[must_use]
pub fn resolve(agent: &str) -> Option<&'static dyn AgentRunner> {
    match agent {
        "" | claude::NAME => Some(&claude::Claude),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentRunner, is_removed, resolve};

    #[test]
    fn the_claude_runner_declares_its_exact_model_host() {
        let hosts = resolve("claude").map(AgentRunner::model_hosts);
        assert_eq!(hosts, Some(&["api.anthropic.com"][..]));
    }

    #[test]
    fn removed_agents_resolve_to_no_runner() {
        for name in ["codex", "kimi"] {
            assert!(resolve(name).is_none(), "{name}");
            assert!(is_removed(name), "{name}");
        }
        assert!(!is_removed("claude"));
        assert!(!is_removed(""));
    }
}
