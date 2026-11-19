//! The agent CLI a Job runs under (ADR-0044).
//!
//! [`AgentRunner`] owns what differs between agent CLIs. `claude`, `codex` and `kimi` exist; the
//! [`resolve`] table maps a `Job.agent` name to its runner. The command line of a `claude` job is
//! still built in `runner.rs` from `claude_bin`, not through [`AgentRunner::program`].

pub mod codex;
pub mod kimi;
pub mod notes;

mod claude;

pub use claude::{
    API_KEY_ENV, NAME as CLAUDE, OAUTH_TOKEN_ENV, TelemetryEnv, TelemetryEnvError, model_env,
};

use std::path::Path;

use crate::runner::RunConfig;

/// Fixed failure message for a Job whose `agent` names no runner.
pub const ERR_UNKNOWN_AGENT: &str = "agent is not supported";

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
        codex::NAME => Some(&codex::Codex),
        kimi::NAME => Some(&kimi::Kimi),
        _ => None,
    }
}

/// True when `held` carries the model credential the runner of `agent` needs.
///
/// `claude` needs an Anthropic key or a subscription token, `codex` a `codex_api_key` and `kimi`
/// a `kimi_membership_key` or a `kimi_platform_key`.
#[must_use]
pub(crate) fn holds_model_credential(agent: &str, held: &crate::cred::JobCredentials) -> bool {
    match resolve(agent) {
        Some(runner) if runner.name() == CLAUDE => model_env(held).is_some(),
        Some(runner) if runner.name() == codex::NAME => held
            .get(fleet_core::credential::CredentialKind::CodexApiKey)
            .is_some(),
        Some(runner) if runner.name() == kimi::NAME => {
            use fleet_core::credential::CredentialKind;
            held.get(CredentialKind::KimiMembershipKey).is_some()
                || held.get(CredentialKind::KimiPlatformKey).is_some()
        }
        _ => true,
    }
}

/// The kind of the model Credential `held` gives the runner of `agent`, with the same
/// precedence the runner uses to pick it. `None` for an unknown agent or no model Credential.
#[must_use]
pub(crate) fn model_credential_kind(
    agent: &str,
    held: &crate::cred::JobCredentials,
) -> Option<fleet_core::credential::CredentialKind> {
    use fleet_core::credential::CredentialKind;
    let pick = |kinds: &[CredentialKind]| kinds.iter().copied().find(|k| held.get(*k).is_some());
    match resolve(agent)?.name() {
        CLAUDE => pick(&[
            CredentialKind::AnthropicApiKey,
            CredentialKind::ClaudeSubscriptionToken,
        ]),
        codex::NAME => pick(&[CredentialKind::CodexApiKey]),
        kimi::NAME => pick(&[
            CredentialKind::KimiMembershipKey,
            CredentialKind::KimiPlatformKey,
        ]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentRunner, resolve};

    #[test]
    fn each_runner_declares_exact_model_hosts() {
        for (name, hosts) in [
            ("claude", &["api.anthropic.com"][..]),
            ("codex", &["api.openai.com"][..]),
            ("kimi", &["api.kimi.ai"][..]),
        ] {
            let runner = resolve(name).map(AgentRunner::model_hosts);
            assert_eq!(runner, Some(hosts), "{name}");
        }
    }
}
