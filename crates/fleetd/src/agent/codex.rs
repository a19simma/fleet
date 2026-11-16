//! The Codex CLI runner (ADR-0044).
//!
//! Codex runs as `codex exec` with the Floor set by sandbox and approval settings, not by hooks:
//! the sandbox is `workspace-write` with network off, approvals are `never` and hooks are
//! disabled and never trusted. A per-attempt `CODEX_HOME` holds the rules file and the Composed
//! instructions as `AGENTS.md`, and is removed when the attempt ends. Codex reads
//! `$CODEX_HOME/AGENTS.md` as plain text and expands no `@` import line, so the Composed text
//! carries the context files inline. The only secret in the child environment is
//! `CODEX_API_KEY`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::AgentRunner;
use crate::agent_config::AGENTS_MD;
use crate::runner::{RunConfig, env_forbidden};
use crate::workspace::validate_job_id;

/// The `Job.agent` name of this runner.
pub const NAME: &str = "codex";

/// The environment variable that carries the Codex credential.
pub const API_KEY_ENV: &str = "CODEX_API_KEY";

/// The environment variable that points Codex at its per-job home.
pub const HOME_ENV: &str = "CODEX_HOME";

/// The executable name used when no Codex path is configured.
pub const DEFAULT_PROGRAM: &str = "codex";

const SANDBOX: &str = "workspace-write";
const APPROVAL_OVERRIDE: &str = "approval_policy=\"never\"";
const HOOKS_OVERRIDE: &str = "features.hooks=false";
const NETWORK_OVERRIDE: &str = "sandbox_workspace_write.network_access=false";
const CODEX_DIR: &str = ".codex";
const RULES_DIR: &str = "rules";
const RULES_FILE: &str = "default.rules";
const CONFIG_FILE: &str = "config.toml";

const ENV_ALLOW: [&str; 9] = [
    "PATH",
    "LANG",
    "TERM",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// The Floor in `$CODEX_HOME/config.toml`.
///
/// The argv overrides the file, so a changed argv can still loosen what the file sets. The file
/// only covers a flag the argv leaves out.
pub const CONFIG_TOML: &str = "approval_policy = \"never\"\nsandbox_mode = \"workspace-write\"\n\n[features]\nhooks = false\n\n[sandbox_workspace_write]\nnetwork_access = false\n";

/// Extra `forbidden` command prefixes in `$CODEX_HOME/rules/default.rules`.
///
/// Codex treats a script with substitution as one invocation, so these rules narrow the plain
/// forms only. The sandbox with network off is the Floor.
pub const RULES: &str = "prefix_rule(pattern = [\"git\", \"push\"], decision = \"forbidden\", justification = \"the daemon publishes the branch\")\nprefix_rule(pattern = [\"gh\"], decision = \"forbidden\", justification = \"the daemon opens the pull request\")\nprefix_rule(pattern = [\"curl\"], decision = \"forbidden\", justification = \"fetches go through the egress proxy\")\n";

const MODEL_HOSTS: &[&str] = &["api.openai.com"];

pub(super) struct Codex;

impl AgentRunner for Codex {
    fn name(&self) -> &'static str {
        NAME
    }

    fn program<'a>(&self, config: &'a RunConfig) -> &'a Path {
        &config.codex_bin
    }

    fn config_dir_env(&self) -> &'static str {
        HOME_ENV
    }

    fn model_hosts(&self) -> &'static [&'static str] {
        MODEL_HOSTS
    }
}

/// What one Codex job runs with.
#[derive(Debug, Clone, Copy)]
pub struct CodexJob<'a> {
    /// The prompt, passed after `--` so a leading dash is never a flag.
    pub prompt: &'a str,
    /// The worktree the agent works in.
    pub cwd: &'a Path,
    /// The model, when the Profile sets one.
    pub model: Option<&'a str>,
}

/// The command line for `job`, with `program` first.
///
/// Passes no `--ignore-rules`, so the deny rules in `CODEX_HOME` apply, and no
/// `--dangerously-bypass-hook-trust` or `--dangerously-bypass-approvals-and-sandbox`.
#[must_use]
pub fn argv(program: &Path, job: &CodexJob<'_>) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![program.as_os_str().to_owned()];
    argv.extend(
        [
            "exec",
            "--json",
            "--ephemeral",
            "--skip-git-repo-check",
            "--cd",
        ]
        .map(OsString::from),
    );
    argv.push(job.cwd.as_os_str().to_owned());
    argv.extend(["--sandbox", SANDBOX].map(OsString::from));
    for setting in [APPROVAL_OVERRIDE, HOOKS_OVERRIDE, NETWORK_OVERRIDE] {
        argv.extend(["-c", setting].map(OsString::from));
    }
    if let Some(model) = job.model {
        argv.extend(["--model", model].map(OsString::from));
    }
    argv.extend(["--", job.prompt].map(OsString::from));
    argv
}

/// The complete child environment.
///
/// `base` is filtered to [`ENV_ALLOW`] and `LC_*`, minus any forbidden name, so no host secret
/// passes. `api_key` becomes [`API_KEY_ENV`], the one secret. `home` is the per-job `HOME`
/// and `codex_home` the per-job [`HOME_ENV`].
#[must_use]
pub fn env(
    base: &[(OsString, OsString)],
    api_key: &str,
    job_id: &str,
    home: &Path,
    codex_home: &Path,
) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = base
        .iter()
        .filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                !env_forbidden(name) && (ENV_ALLOW.contains(&name) || name.starts_with("LC_"))
            })
        })
        .cloned()
        .collect();
    let fixed: [(&str, OsString); 8] = [
        ("FLEET_JOB_ID", job_id.into()),
        ("SWARM_BOX", "1".into()),
        ("HOME", home.into()),
        (HOME_ENV, codex_home.into()),
        ("XDG_CONFIG_HOME", home.join(".config").into()),
        ("XDG_CACHE_HOME", home.join(".cache").into()),
        ("GIT_TERMINAL_PROMPT", "0".into()),
        (API_KEY_ENV, api_key.into()),
    ];
    env.extend(fixed.map(|(name, value)| (OsString::from(name), value)));
    env
}

/// The per-attempt `CODEX_HOME`, `<root>/.codex/<job id>.<attempt>`, removed on drop.
///
/// A job id holds only `[A-Za-z0-9_]`, so the name of one attempt never matches another job's
/// directory, and a retry of the same job gets a directory of its own. It holds the Floor
/// config and rules, the `AGENTS.md` it was built with, and whatever Codex writes there while
/// it runs.
#[derive(Debug)]
pub struct CodexHome {
    path: PathBuf,
}

impl CodexHome {
    /// Builds the directory of `attempt` of `job_id` with mode 0700 and its files 0600. With
    /// `agents_md` it also writes `$CODEX_HOME/AGENTS.md`, the global instructions file Codex
    /// reads. A leftover of the same attempt is replaced.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when the id is invalid or a file cannot be written. A failed
    /// write leaves no directory behind.
    pub fn create(
        root: &Path,
        job_id: &str,
        attempt: u32,
        agents_md: Option<&[u8]>,
    ) -> io::Result<Self> {
        Self::build(root, job_id, attempt, agents_md, |path, body| {
            fs::write(path, body)
        })
    }

    fn build(
        root: &Path,
        job_id: &str,
        attempt: u32,
        agents_md: Option<&[u8]>,
        write: impl Fn(&Path, &[u8]) -> io::Result<()>,
    ) -> io::Result<Self> {
        validate_job_id(job_id).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let parent = root.join(CODEX_DIR);
        let path = parent.join(format!("{job_id}.{attempt}"));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&parent)?;
        remove_if_present(&path)?;
        let home = Self { path };
        home.fill(agents_md, write)?;
        Ok(home)
    }

    fn fill(
        &self,
        agents_md: Option<&[u8]>,
        write: impl Fn(&Path, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let rules = self.path.join(RULES_DIR);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&rules)?;
        let agents = agents_md.map(|body| (self.path.join(AGENTS_MD), body));
        for (target, body) in [
            (self.path.join(CONFIG_FILE), CONFIG_TOML.as_bytes()),
            (rules.join(RULES_FILE), RULES.as_bytes()),
        ]
        .into_iter()
        .chain(agents)
        {
            write(&target, body)?;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// The directory, the value of [`HOME_ENV`].
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CodexHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::{CODEX_DIR, CodexHome};
    use crate::agent_config::AGENTS_MD;

    #[test]
    fn agents_md_is_written_private_in_the_attempt_home() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let home = CodexHome::create(root.path(), "job1", 3, Some(b"rules\n"))?;
        assert_eq!(home.path(), root.path().join(CODEX_DIR).join("job1.3"));
        let target = home.path().join(AGENTS_MD);
        assert_eq!(fs::read(&target)?, b"rules\n");
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o7777, 0o600);
        Ok(())
    }

    #[test]
    fn a_failed_agents_md_write_is_refused_and_leaves_no_home()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let built = CodexHome::build(
            root.path(),
            "job1",
            1,
            Some(b"rules"),
            |path: &Path, body: &[u8]| {
                if path.ends_with(AGENTS_MD) {
                    fs::write(path, &body[..1])?;
                    Err(io::Error::from(io::ErrorKind::StorageFull))
                } else {
                    fs::write(path, body)
                }
            },
        );
        assert_eq!(
            built.map(|_| ()).map_err(|err| err.kind()),
            Err(io::ErrorKind::StorageFull)
        );
        assert!(root.path().join(CODEX_DIR).is_dir());
        assert!(!root.path().join(CODEX_DIR).join("job1.1").exists());
        Ok(())
    }
}
