//! The tool pre-flight of the runner (ADR-0048).
//!
//! A job whose Profile carries `tools` must find each tool in the [`ToolCache`] before its agent
//! starts. A hit is used as is. A miss goes to the [`ToolInstaller`], which stands for the
//! sandboxed install unit, and the cache is read again afterwards. Any failure ends the job with
//! [`TOOL_PREFLIGHT_FAILED`]: no tool name, path or stderr reaches that text. The detail goes to
//! the log as a closed reason, plus, for a failed install unit, the last 2 KiB of its output
//! after redaction. The box log ships that line to the server.
//!
//! The agent `PATH` is built from the resolved tools by [`build_agent_path`] and replaces
//! whatever the parent environment held ([`apply_agent_path_env`]). A job without tools never
//! passes through here, so its environment is unchanged.
//!
//! Nothing here is verified on a live box. A box with `tool_cache_uid` set and the systemd
//! launcher installs misses through the production [`ToolInstaller`]; any other box serves cache
//! hits and fails every miss.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};

use fleet_core::Redactor;
use fleet_core::tools::ToolSpec;
use fleet_proto::v1::Job;

use crate::agent_exec::{AgentPathError, SYSTEM_PATH_TAIL, build_agent_path, refuse_path_override};
use crate::runner::{AgentRunner, Reporter};
use crate::systemd::InstallOutput;
use crate::tools::ToolCache;

/// The one error text of a job whose tools could not be resolved. It never names a tool.
pub const TOOL_PREFLIGHT_FAILED: &str = "tool preflight failed";

/// The future an install returns.
pub type InstallFuture<'a> = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

/// Installs missing tools into the cache the pre-flight reads.
///
/// An implementation runs the install through the launcher path (the sandboxed install unit)
/// and returns once the cache holds the entries or the install failed. The runner re-reads the
/// cache afterwards and trusts nothing the installer reports beyond success or failure.
pub trait ToolInstaller: Send + Sync + fmt::Debug {
    /// Installs `tools` for job `job_id`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of a failed install.
    fn install<'a>(&'a self, job_id: &'a str, tools: &'a [ToolSpec]) -> InstallFuture<'a>;
}

/// The cache and the optional installer the pre-flight uses.
#[derive(Debug, Clone)]
pub struct ToolPreflight {
    cache: ToolCache,
    installer: Option<Arc<dyn ToolInstaller>>,
}

/// Fixed prefix of the install unit output in the failure log line.
const UNIT_OUTPUT_PREFIX: &str = "install unit output: ";

impl PreflightError {
    /// The install unit output behind a failed install, redacted and behind a fixed prefix.
    /// `None` when the failure carries no output.
    pub(crate) fn unit_output(&self, redactor: &Redactor) -> Option<String> {
        let Self::Install(_, Some(output)) = self else {
            return None;
        };
        output
            .render(redactor)
            .map(|text| format!("{UNIT_OUTPUT_PREFIX}{text}"))
    }
}

impl ToolPreflight {
    /// A pre-flight over `cache` with no installer: every miss fails.
    #[must_use]
    pub const fn new(cache: ToolCache) -> Self {
        Self {
            cache,
            installer: None,
        }
    }

    /// Installs misses through `installer`.
    #[must_use]
    pub fn with_installer(mut self, installer: Arc<dyn ToolInstaller>) -> Self {
        self.installer = Some(installer);
        self
    }
}

/// Why a pre-flight failed. Logged as its [`fmt::Display`] text, never sent to the server.
#[derive(Debug)]
#[non_exhaustive]
pub enum PreflightError {
    /// The box has no pre-flight configured.
    NotConfigured,
    /// A tool is missing and no installer is configured.
    NoInstaller,
    /// The installer failed. The output is the tail of the install unit's journal, raw.
    Install(io::ErrorKind, Option<InstallOutput>),
    /// The cache lookup or the `PATH` build failed.
    Path(AgentPathError),
}

impl fmt::Display for PreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("no mise pins are configured on this box"),
            Self::NoInstaller => f.write_str("a tool is not cached and no installer is wired"),
            Self::Install(kind, _) => write!(f, "install failed: {kind}"),
            Self::Path(err) => write!(f, "agent path refused: {err}"),
        }
    }
}

impl ToolPreflight {
    pub(crate) async fn resolve(
        &self,
        job_id: &str,
        tools: &[ToolSpec],
        passthrough: &[String],
    ) -> Result<String, PreflightError> {
        refuse_path_override(passthrough.iter().map(String::as_str))
            .map_err(PreflightError::Path)?;
        let mut missing = Vec::new();
        for tool in tools {
            let hit = self
                .cache
                .lookup(tool.name().as_str(), tool.version().as_str())
                .map_err(|_| PreflightError::Path(AgentPathError::Cache))?;
            if hit.is_none() {
                missing.push(tool.clone());
            }
        }
        if !missing.is_empty() {
            let installer = self.installer.as_ref().ok_or(PreflightError::NoInstaller)?;
            installer.install(job_id, &missing).await.map_err(|err| {
                let kind = err.kind();
                tracing::info!(install_unit = "failed", error_kind = %kind, "tool install finished");
                let output = err
                    .into_inner()
                    .and_then(|inner| inner.downcast::<InstallOutput>().ok())
                    .map(|boxed| *boxed);
                PreflightError::Install(kind, output)
            })?;
            tracing::info!(install_unit = "succeeded", "tool install finished");
        }
        let pairs: Vec<(String, String)> = tools
            .iter()
            .map(|tool| {
                (
                    tool.name().as_str().to_owned(),
                    tool.version().as_str().to_owned(),
                )
            })
            .collect();
        let path = build_agent_path(&self.cache, &pairs).map_err(PreflightError::Path)?;
        let bin_dirs = path.strip_suffix(SYSTEM_PATH_TAIL).unwrap_or(&path);
        let named: Vec<String> = pairs
            .iter()
            .map(|(name, version)| format!("{name}@{version}"))
            .collect();
        tracing::info!(tools = %named.join(","), bin_dirs, "tool preflight resolved");
        Ok(path)
    }
}

/// Replaces every `PATH` key of `env`, in any letter case, with `path`.
pub(super) fn apply_agent_path_env(env: &mut BTreeMap<OsString, OsString>, path: &str) {
    env.retain(|key, _| !key.to_str().is_some_and(|k| k.eq_ignore_ascii_case("PATH")));
    env.insert(OsString::from("PATH"), OsString::from(path));
}

impl<R: Reporter> AgentRunner<R> {
    /// Resolves the tools of `job`'s Profile before its agent starts.
    ///
    /// A job with no kept Profile or no tools returns `Ok` and changes nothing. Otherwise every
    /// tool must be cached or installable, and the resulting `PATH` is kept for
    /// [`AgentRunner::agent_spec`] until [`AgentRunner::clear_profile`].
    ///
    /// # Errors
    ///
    /// Returns [`TOOL_PREFLIGHT_FAILED`]. The caller must end the job with it and must not run
    /// the agent. The reason is logged without any tool name.
    pub async fn preflight_tools(&self, job: &Job) -> Result<(), &'static str> {
        let tools = self
            .profile_for(job)
            .map(|applied| applied.tools.clone())
            .unwrap_or_default();
        if tools.is_empty() {
            return Ok(());
        }
        let outcome = match &self.tool_preflight {
            Some(preflight) => {
                preflight
                    .resolve(&job.job_id, &tools, &self.config.env_passthrough)
                    .await
            }
            None => Err(PreflightError::NotConfigured),
        };
        match outcome {
            Ok(path) => {
                self.tool_paths
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(Self::carry_key(job), path);
                Ok(())
            }
            Err(err) => {
                let output = err.unit_output(&self.redactor);
                tracing::warn!(reason = %err, unit_output = output.as_deref(), "tool preflight failed");
                if matches!(
                    err,
                    PreflightError::Path(
                        AgentPathError::NotCached { .. } | AgentPathError::BinDir { .. }
                    )
                ) && let Some(preflight) = &self.tool_preflight
                {
                    tracing::warn!(
                        layout = %preflight.cache.layout_listing(),
                        "tool cache layout"
                    );
                }
                Err(TOOL_PREFLIGHT_FAILED)
            }
        }
    }

    pub(crate) fn tool_path_for(&self, job: &Job) -> Option<String> {
        self.tool_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&Self::carry_key(job))
            .cloned()
    }

    pub(crate) fn clear_tool_path(&self, job: &Job) {
        self.tool_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&Self::carry_key(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(text: &str, redactor: &Redactor) -> String {
        InstallOutput::from_text(text)
            .render(redactor)
            .unwrap_or_default()
    }

    #[test]
    fn unit_output_is_redacted_and_prefixed_only_for_an_install_failure() {
        let redactor = Redactor::new(["hunter2-hunter2"]);
        let output = InstallOutput::from_text("mise ERROR token hunter2-hunter2 rejected");
        let err = PreflightError::Install(io::ErrorKind::Other, Some(output));
        let text = err.unit_output(&redactor).unwrap_or_default();
        assert_eq!(
            text,
            format!(
                "{UNIT_OUTPUT_PREFIX}mise ERROR token {} rejected",
                redactor.redact_str("hunter2-hunter2")
            )
        );
        assert!(!text.contains("hunter2"), "{text}");
        let bare = PreflightError::Install(io::ErrorKind::Other, None);
        assert_eq!(bare.unit_output(&redactor), None);
    }

    #[test]
    fn a_secret_straddling_the_cap_or_holding_a_tab_leaves_no_fragment() {
        let redactor = Redactor::new(["hunter2-hunter2", "tab\tsecret-value"]);
        let tail = "b".repeat(crate::systemd::INSTALL_OUTPUT_CAP - 7);
        let text = format!(
            "{}hunter2-hunter2{tail}\ntab\tsecret-value",
            "a".repeat(100)
        );
        let out = render(&text, &redactor);
        assert!(
            out.len() <= crate::systemd::INSTALL_OUTPUT_CAP,
            "{}",
            out.len()
        );
        for fragment in ["hunter2", "ter2-hunter2", "secret-value", "tab"] {
            assert!(!out.contains(fragment), "{fragment}: {out}");
        }
    }

    #[test]
    fn line_breaks_become_separators_and_bidi_and_line_separators_are_dropped() {
        let out = render(
            "a\nb\u{202E}c\u{2028}d\r\n\u{2066}e\u{200F}\u{1b}[0m\n\n",
            &Redactor::default(),
        );
        assert_eq!(out, "a | bcd | e [0m");
    }
}
