//! The Codex job path of the runner (ADR-0044).
//!
//! A Codex job runs the argv and environment of [`crate::agent::codex`]. Its one secret is the
//! `codex_api_key` the credential holder gave this job, and the `CODEX_HOME` of each attempt
//! lives in the runner, keyed by job id and attempt, until [`AgentRunner::end_job`] for that
//! attempt drops it.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

use fleet_core::credential::CredentialKind;
use fleet_proto::v1::{Job, JobKind};

use crate::agent::codex::{self, CodexHome, CodexJob};
use crate::runner::{AgentRunner, AgentSpec, Reporter, VersionStamp};

impl<R: Reporter> AgentRunner<R> {
    /// True when `job` runs under the Codex runner. A judge job always runs under Claude.
    pub(crate) fn is_codex(job: &Job) -> bool {
        job.kind() != JobKind::Judge
            && crate::agent::resolve(&job.agent).is_some_and(|runner| runner.name() == codex::NAME)
    }

    /// The per-attempt `CODEX_HOME` of `job`, built under the jobs root on the first call with
    /// the `AGENTS.md` of the attempt's bundle and kept until [`AgentRunner::end_job`] for the
    /// same attempt.
    pub(crate) fn codex_home(&self, job: &Job, cwd: &Path) -> io::Result<PathBuf> {
        let agents_md = self.with_bundle(job, |bundle| bundle.agents_md().map(<[u8]>::to_vec));
        let mut homes = self
            .codex_homes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = Self::carry_key(job);
        if let Some(home) = homes.get(&key) {
            return Ok(home.path().to_path_buf());
        }
        let home = CodexHome::create(
            self.jobs_root(cwd),
            &job.job_id,
            job.attempt,
            agents_md.as_deref(),
        )?;
        let path = home.path().to_path_buf();
        homes.insert(key, home);
        drop(homes);
        Ok(path)
    }

    pub(crate) fn forget_codex_home(&self, job: &Job) {
        self.codex_homes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&Self::carry_key(job));
    }

    fn codex_api_key(&self, job_id: &str) -> Option<String> {
        let held = self.credentials.as_ref()?.get(job_id)?;
        let secret = held.get(CredentialKind::CodexApiKey)?;
        std::str::from_utf8(secret.expose()).ok().map(str::to_owned)
    }

    /// The command line and environment of a Codex job.
    ///
    /// The environment is [`codex::env`] over the base environment: no box secret passes, and
    /// `CODEX_API_KEY` is set from the held `codex_api_key` only, and the four git identity
    /// variables from `git_env` follow. A job with none held, or a runner with no credential
    /// book, gets no key.
    pub(crate) fn codex_spec(&self, job: &Job, cwd: &Path, home: &Path) -> AgentSpec {
        let applied = self.profile_for(job);
        let prompt = applied
            .as_deref()
            .map_or(job.prompt.as_str(), |applied| applied.prompt.as_str());
        let model = applied.as_deref().and_then(|applied| {
            let at = applied.argv.iter().position(|arg| arg == "--model")?;
            applied.argv.get(at + 1).map(String::as_str)
        });
        let argv = codex::argv(
            self.config.codex_bin.as_path(),
            &CodexJob { prompt, cwd, model },
        );
        let codex_home = self.codex_home(job, cwd).unwrap_or_else(|_| {
            self.jobs_root(cwd)
                .join(".codex")
                .join(format!("{}.{}", job.job_id, job.attempt))
        });
        let key = self.codex_api_key(&job.job_id);
        let mut env = codex::env(
            &self.config.base_env,
            key.as_deref().unwrap_or_default(),
            &job.job_id,
            home,
            &codex_home,
        );
        if key.is_none() {
            env.remove(&OsString::from(codex::API_KEY_ENV));
        }
        env.extend(self.git_env(&job.job_id));
        AgentSpec {
            argv,
            env,
            cwd: cwd.to_path_buf(),
            stamp: VersionStamp {
                bundle_sha: self.bundle_sha(job),
                ..VersionStamp::default()
            },
            otel: false,
        }
    }
}
