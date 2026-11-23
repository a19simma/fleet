//! Box facts (ADR-0110): a fixed snapshot of what the box is, collected at start and then every
//! [`FACTS_PERIOD`], and reported to the server with the box token.
//!
//! The snapshot holds the fleetd version, the image reference, the OS and kernel, CPU and memory,
//! free disk, the login directory names and the toolchain. Each tool of [`TOOLS`] is probed with
//! no shell interpolation, an empty environment but `PATH` and `HOME`, a short timeout and an
//! output cap. Under the systemd launcher the probe runs as the job account, so it sees the
//! `PATH` and `HOME` a job sees and not root's.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use fleet_core::box_facts::{MAX_FACT_TEXT, clean_fact_text};
use fleet_proto::v1::fleet_box_facts_client::FleetBoxFactsClient;
use fleet_proto::v1::{BoxFacts, ReportBoxFactsRequest, ToolFact, ToolState};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tonic::Request;
use tonic::transport::Channel;

use crate::agent_exec::SYSTEM_PATH_TAIL;
use crate::systemd::Ctl;
use crate::token::Token;
use crate::transport::endpoint;

/// Time between snapshots.
pub const FACTS_PERIOD: Duration = Duration::from_mins(10);

/// Longest one tool probe may run.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Most probe output bytes read. The rest is dropped.
pub const PROBE_OUTPUT_CAP: usize = 4 * 1024;

/// Environment variable that names the box image reference.
pub const IMAGE_ENV: &str = "FLEET_BOXES_IMAGE";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const RETRY_DELAY: Duration = Duration::from_secs(30);

static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

fn probe_unit() -> String {
    format!(
        "fleet-facts-probe-{}-{}.service",
        std::process::id(),
        PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

const PROBE_SCRIPT: &str =
    "p=$(command -v -- \"$1\") || exit 127; shift; printf '%s\\n' \"$p\"; exec \"$p\" \"$@\" 2>&1";

const NOT_FOUND_CODE: i32 = 127;

/// A tool the probe looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tool {
    pub(crate) name: &'static str,
    pub(crate) args: &'static [&'static str],
}

const VERSION: &[&str] = &["--version"];

/// The allowlist, in report order.
pub(crate) const TOOLS: [Tool; 13] = [
    Tool {
        name: "cargo",
        args: VERSION,
    },
    Tool {
        name: "rustc",
        args: VERSION,
    },
    Tool {
        name: "rustup",
        args: VERSION,
    },
    Tool {
        name: "mise",
        args: VERSION,
    },
    Tool {
        name: "cargo-nextest",
        args: &["nextest", "--version"],
    },
    Tool {
        name: "node",
        args: VERSION,
    },
    Tool {
        name: "npm",
        args: VERSION,
    },
    Tool {
        name: "git",
        args: VERSION,
    },
    Tool {
        name: "docker",
        args: VERSION,
    },
    Tool {
        name: "claude",
        args: VERSION,
    },
    Tool {
        name: "pueue",
        args: VERSION,
    },
    Tool {
        name: "psql",
        args: VERSION,
    },
    Tool {
        name: "postgres",
        args: VERSION,
    },
];

/// What one probe run produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    TimedOut,
    SpawnFailed,
    Exit { code: Option<i32>, output: Vec<u8> },
}

/// Turns the outcome of probing `tool` into its fact.
pub(crate) fn tool_fact(tool: &Tool, outcome: &ProbeOutcome) -> ToolFact {
    let fact = |state: ToolState, path: String, version: String| ToolFact {
        name: tool.name.to_owned(),
        state: state.into(),
        path,
        version,
    };
    match outcome {
        ProbeOutcome::TimedOut => fact(ToolState::TimedOut, String::new(), String::new()),
        ProbeOutcome::SpawnFailed => fact(ToolState::Failed, String::new(), String::new()),
        ProbeOutcome::Exit { code, output } => {
            if *code == Some(NOT_FOUND_CODE) {
                return fact(ToolState::Missing, String::new(), String::new());
            }
            let text = String::from_utf8_lossy(output);
            let mut lines = text.lines().filter(|line| !line.trim().is_empty());
            let path = lines.next().map(clean_fact_text).unwrap_or_default();
            let version = lines.next().map(clean_fact_text).unwrap_or_default();
            let state = if *code == Some(0) {
                ToolState::Present
            } else {
                ToolState::Failed
            };
            fact(state, path, version)
        }
    }
}

/// Probes every tool of [`TOOLS`] one after another with `run`.
pub(crate) async fn toolchain<F, Fut>(run: F) -> Vec<ToolFact>
where
    F: Fn(Tool) -> Fut,
    Fut: Future<Output = ProbeOutcome>,
{
    let mut facts = Vec::with_capacity(TOOLS.len());
    for tool in TOOLS {
        facts.push(tool_fact(&tool, &run(tool).await));
    }
    facts
}

async fn read_capped(mut child: tokio::process::Child, limit: Duration) -> ProbeOutcome {
    let Some(mut stdout) = child.stdout.take() else {
        return ProbeOutcome::SpawnFailed;
    };
    let group = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw);
    let work = async {
        let mut output = Vec::new();
        let cap = u64::try_from(PROBE_OUTPUT_CAP).unwrap_or(u64::MAX);
        let _ = (&mut stdout).take(cap).read_to_end(&mut output).await;
        drop(stdout);
        let status = child.wait().await.ok()?;
        Some(ProbeOutcome::Exit {
            code: status.code(),
            output,
        })
    };
    match tokio::time::timeout(limit, work).await {
        Ok(Some(done)) => done,
        Ok(None) => ProbeOutcome::SpawnFailed,
        Err(_) => {
            if let Some(group) = group {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
            ProbeOutcome::TimedOut
        }
    }
}

fn probe_args(tool: &Tool) -> Vec<String> {
    ["-c", PROBE_SCRIPT, "sh", tool.name]
        .into_iter()
        .chain(tool.args.iter().copied())
        .map(str::to_owned)
        .collect()
}

/// The `PATH` a probe runs with: the account's own tool directories, then the system tail every
/// job path ends with.
pub(crate) fn probe_path(home: &Path) -> String {
    format!(
        "{home}/.cargo/bin:{home}/.local/bin:{SYSTEM_PATH_TAIL}",
        home = home.display()
    )
}

/// How a probe starts.
#[derive(Debug, Clone)]
pub(crate) enum ProbeRunner {
    Local {
        home: PathBuf,
    },
    Systemd {
        systemd_run: PathBuf,
        systemctl: PathBuf,
        uid: u32,
        gid: u32,
        home: PathBuf,
    },
}

impl ProbeRunner {
    /// The `systemd-run` argument list for `tool`.
    pub(crate) fn systemd_argv(
        unit: &str,
        uid: u32,
        gid: u32,
        home: &Path,
        tool: &Tool,
        limit: Duration,
    ) -> Vec<String> {
        [
            "--wait".to_owned(),
            "--pipe".to_owned(),
            "--quiet".to_owned(),
            "--collect".to_owned(),
            format!("--unit={unit}"),
            format!("--uid={uid}"),
            format!("--gid={gid}"),
            "--property=ProtectSystem=strict".to_owned(),
            "--property=ProtectHome=read-only".to_owned(),
            "--property=PrivateNetwork=yes".to_owned(),
            "--property=PrivateTmp=yes".to_owned(),
            "--property=NoNewPrivileges=yes".to_owned(),
            "--property=CapabilityBoundingSet=".to_owned(),
            "--property=KillMode=control-group".to_owned(),
            format!("--property=RuntimeMaxSec={}", limit.as_secs() + 5),
            format!("--setenv=PATH={}", probe_path(home)),
            format!("--setenv=HOME={}", home.display()),
            "--".to_owned(),
            "/bin/sh".to_owned(),
        ]
        .into_iter()
        .chain(probe_args(tool))
        .collect()
    }

    pub(crate) async fn run(&self, tool: Tool, limit: Duration) -> ProbeOutcome {
        match self {
            Self::Local { home } => {
                let mut command = Command::new("/bin/sh");
                command
                    .args(probe_args(&tool))
                    .env_clear()
                    .env("PATH", probe_path(home))
                    .env("HOME", home);
                spawn_capped(command, limit).await
            }
            Self::Systemd {
                systemd_run,
                systemctl,
                uid,
                gid,
                home,
            } => {
                let ctl = Ctl::new(systemctl);
                if !ctl.is_absolute() || !systemd_run.is_absolute() {
                    return ProbeOutcome::SpawnFailed;
                }
                let unit = probe_unit();
                let mut command = Command::new(systemd_run);
                command
                    .args(Self::systemd_argv(&unit, *uid, *gid, home, &tool, limit))
                    .env_clear();
                let outcome = spawn_capped(command, limit).await;
                if outcome == ProbeOutcome::TimedOut {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = ctl.run(&["kill", "--kill-whom=all", "--signal=SIGKILL", &unit]);
                        let _ = ctl.run(&["stop", &unit]);
                    })
                    .await;
                }
                outcome
            }
        }
    }
}

async fn spawn_capped(mut command: Command, limit: Duration) -> ProbeOutcome {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    match command.spawn() {
        Ok(child) => read_capped(child, limit).await,
        Err(_) => ProbeOutcome::SpawnFailed,
    }
}

/// Files and directories the system facts read.
#[derive(Debug, Clone)]
pub(crate) struct Sources {
    pub(crate) meminfo: PathBuf,
    pub(crate) os_release: PathBuf,
    pub(crate) kernel: PathBuf,
    pub(crate) jobs_dir: PathBuf,
    pub(crate) home: PathBuf,
}

impl Sources {
    pub(crate) fn system(jobs_dir: PathBuf, home: PathBuf) -> Self {
        Self {
            meminfo: PathBuf::from("/proc/meminfo"),
            os_release: PathBuf::from("/etc/os-release"),
            kernel: PathBuf::from("/proc/sys/kernel/osrelease"),
            jobs_dir,
            home,
        }
    }
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|text| clean_fact_text(text.trim()))
        .unwrap_or_default()
}

fn mem_total_bytes(meminfo: &str) -> u64 {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kib| kib.parse::<u64>().ok())
        .map_or(0, |kib| kib.saturating_mul(1024))
}

fn pretty_name(os_release: &str) -> String {
    os_release
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map(|value| clean_fact_text(value.trim().trim_matches('"')))
        .unwrap_or_default()
}

fn free_bytes(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

fn clipped(text: &str) -> String {
    clean_fact_text(text).chars().take(MAX_FACT_TEXT).collect()
}

/// Everything but the toolchain.
pub(crate) fn system_facts(
    sources: &Sources,
    image: &str,
    job_slots: u32,
    login_names: Vec<String>,
) -> BoxFacts {
    BoxFacts {
        fleetd_version: env!("CARGO_PKG_VERSION").to_owned(),
        fleetd_build: option_env!("FLEETD_BUILD").map(clipped).unwrap_or_default(),
        image_digest: clipped(image),
        os: pretty_name(&std::fs::read_to_string(&sources.os_release).unwrap_or_default()),
        kernel: read_text(&sources.kernel),
        cpu_count: std::thread::available_parallelism()
            .map_or(0, |n| u32::try_from(n.get()).unwrap_or(u32::MAX)),
        memory_total_bytes: mem_total_bytes(
            &std::fs::read_to_string(&sources.meminfo).unwrap_or_default(),
        ),
        jobs_disk_free_bytes: free_bytes(&sources.jobs_dir),
        home_disk_free_bytes: free_bytes(&sources.home),
        job_slots,
        login_names,
        tools: Vec::new(),
    }
}

/// Why a reporter could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FactsError {
    /// The server URL is not an endpoint.
    InvalidUrl,
}

impl fmt::Display for FactsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the server URL is not valid")
    }
}

impl std::error::Error for FactsError {}

/// Collects the snapshot and reports it.
pub struct FactsReporter {
    channel: Channel,
    token: Token,
    runner: ProbeRunner,
    sources: Sources,
    image: String,
    job_slots: u32,
    logins_root: Option<PathBuf>,
    period: Duration,
}

impl fmt::Debug for FactsReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FactsReporter").finish_non_exhaustive()
    }
}

impl FactsReporter {
    pub(crate) fn new(
        url: &str,
        token: &Token,
        runner: ProbeRunner,
        sources: Sources,
    ) -> Result<Self, FactsError> {
        let endpoint = endpoint(url, None).map_err(|_| FactsError::InvalidUrl)?;
        Ok(Self {
            channel: endpoint.connect_lazy(),
            token: token.clone(),
            runner,
            sources,
            image: String::new(),
            job_slots: 1,
            logins_root: None,
            period: FACTS_PERIOD,
        })
    }

    /// Sets the image reference the snapshot carries.
    #[must_use]
    pub fn with_image(mut self, image: String) -> Self {
        self.image = image;
        self
    }

    /// Sets the job slot count the snapshot carries, 1 by default.
    #[must_use]
    pub const fn with_job_slots(mut self, slots: u32) -> Self {
        self.job_slots = slots;
        self
    }

    /// Sets the logins root whose directory names the snapshot lists.
    #[must_use]
    pub fn with_logins_root(mut self, root: Option<PathBuf>) -> Self {
        self.logins_root = root;
        self
    }

    /// Replaces the time between snapshots, [`FACTS_PERIOD`] by default.
    #[must_use]
    pub const fn with_period(mut self, period: Duration) -> Self {
        self.period = period;
        self
    }

    async fn collect(&self) -> BoxFacts {
        let logins = self
            .logins_root
            .as_deref()
            .map(crate::login::directory_names)
            .unwrap_or_default();
        let mut facts = system_facts(&self.sources, &self.image, self.job_slots, logins);
        facts.tools = toolchain(|tool| self.runner.run(tool, PROBE_TIMEOUT)).await;
        facts
    }

    /// Reports one snapshot now and then one per period until `shutdown` resolves.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        loop {
            let reported = tokio::select! {
                () = &mut shutdown => return,
                reported = self.report() => reported,
            };
            let wait = if reported {
                self.period
            } else {
                RETRY_DELAY.min(self.period)
            };
            tokio::select! {
                () = &mut shutdown => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Collects and reports one snapshot. Returns whether the server accepted it.
    pub async fn report(&self) -> bool {
        let Ok(authorization) = self.token.header() else {
            tracing::warn!("box facts report failed: token is not usable");
            return false;
        };
        let facts = self.collect().await;
        let mut request = Request::new(ReportBoxFactsRequest { facts: Some(facts) });
        request
            .metadata_mut()
            .insert("authorization", authorization);
        let mut client = FleetBoxFactsClient::new(self.channel.clone());
        match tokio::time::timeout(REQUEST_TIMEOUT, client.report_box_facts(request)).await {
            Ok(Ok(_)) => return true,
            Ok(Err(status)) => tracing::warn!(code = ?status.code(), "box facts report failed"),
            Err(_) => tracing::warn!("box facts report failed: timed out"),
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Tool {
        TOOLS
            .into_iter()
            .find(|t| t.name == name)
            .expect("known tool")
    }

    fn ran(code: i32, output: &str) -> ProbeOutcome {
        ProbeOutcome::Exit {
            code: Some(code),
            output: output.as_bytes().to_vec(),
        }
    }

    fn of<'a>(facts: &'a [ToolFact], name: &str) -> &'a ToolFact {
        facts.iter().find(|f| f.name == name).expect("reported")
    }

    #[tokio::test]
    async fn the_toolchain_reports_present_missing_timed_out_and_capped_tools() {
        let long = "x".repeat(PROBE_OUTPUT_CAP);
        let facts = toolchain(|tool| {
            let outcome = match tool.name {
                "cargo" => ran(0, "/home/user/.cargo/bin/cargo\ncargo 1.90.0 (abc 2025)\n"),
                "mise" => ProbeOutcome::TimedOut,
                "docker" => ran(NOT_FOUND_CODE, ""),
                "claude" => ran(0, &format!("/usr/bin/claude\n{long}")),
                "git" => ran(1, "/usr/bin/git\n"),
                "node" => ProbeOutcome::SpawnFailed,
                _ => ran(0, "/usr/bin/t\nt 1\n"),
            };
            std::future::ready(outcome)
        })
        .await;
        assert_eq!(facts.len(), TOOLS.len());
        let cargo = of(&facts, "cargo");
        assert_eq!(cargo.state, i32::from(ToolState::Present));
        assert_eq!(cargo.path, "/home/user/.cargo/bin/cargo");
        assert_eq!(cargo.version, "cargo 1.90.0 (abc 2025)");
        assert_eq!(of(&facts, "mise").state, i32::from(ToolState::TimedOut));
        let docker = of(&facts, "docker");
        assert_eq!(docker.state, i32::from(ToolState::Missing));
        assert_eq!((docker.path.len(), docker.version.len()), (0, 0));
        let claude = of(&facts, "claude");
        assert_eq!(claude.state, i32::from(ToolState::Present));
        assert_eq!(claude.version.len(), MAX_FACT_TEXT);
        let git = of(&facts, "git");
        assert_eq!(git.state, i32::from(ToolState::Failed));
        assert_eq!(git.path, "/usr/bin/git");
        assert_eq!(of(&facts, "node").state, i32::from(ToolState::Failed));
    }

    #[test]
    fn a_control_character_in_the_output_is_dropped() {
        let fact = tool_fact(&tool("cargo"), &ran(0, "/bin/cargo\ncargo \u{1b}[31m1.0\n"));
        assert_eq!(fact.version, "cargo [31m1.0");
    }

    #[test]
    fn the_probe_script_takes_the_name_and_flags_as_arguments() {
        let args = probe_args(&tool("cargo-nextest"));
        assert_eq!(args[0], "-c");
        assert_eq!(args[1], PROBE_SCRIPT);
        assert_eq!(&args[2..], ["sh", "cargo-nextest", "nextest", "--version"]);
        assert!(!PROBE_SCRIPT.contains("cargo"));
    }

    #[test]
    fn the_systemd_argv_runs_as_the_account_with_only_path_and_home() {
        let argv = ProbeRunner::systemd_argv(
            "fleet-facts-probe-1-0.service",
            1001,
            1002,
            Path::new("/home/user"),
            &tool("cargo"),
            PROBE_TIMEOUT,
        );
        for want in [
            "--uid=1001",
            "--gid=1002",
            "--property=PrivateNetwork=yes",
            "--property=NoNewPrivileges=yes",
            "--setenv=HOME=/home/user",
            "--setenv=PATH=/home/user/.cargo/bin:/home/user/.local/bin:/usr/local/bin:/usr/bin:/bin",
        ] {
            assert!(argv.iter().any(|arg| arg == want), "{want}");
        }
        assert_eq!(
            argv.iter().filter(|a| a.starts_with("--setenv=")).count(),
            2
        );
    }

    #[tokio::test]
    async fn the_local_runner_finds_a_tool_on_the_probe_path_and_reports_a_missing_one() {
        let runner = ProbeRunner::Local {
            home: PathBuf::from("/nonexistent-home"),
        };
        let git = runner.run(tool("git"), PROBE_TIMEOUT).await;
        let fact = tool_fact(&tool("git"), &git);
        assert_eq!(fact.state, i32::from(ToolState::Present), "{git:?}");
        assert!(fact.version.starts_with("git version"));
        let missing = Tool {
            name: "no-such-fleet-tool",
            args: VERSION,
        };
        assert_eq!(
            tool_fact(&missing, &runner.run(missing, PROBE_TIMEOUT).await).state,
            i32::from(ToolState::Missing)
        );
    }

    #[test]
    fn system_facts_read_memory_os_kernel_and_disk() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let write = |name: &str, body: &str| -> std::io::Result<PathBuf> {
            let path = dir.path().join(name);
            std::fs::write(&path, body)?;
            Ok(path)
        };
        let sources = Sources {
            meminfo: write("meminfo", "MemTotal:       2048 kB\nMemFree: 1 kB\n")?,
            os_release: write(
                "os-release",
                "NAME=\"Debian\"\nPRETTY_NAME=\"Debian GNU/Linux 13\"\n",
            )?,
            kernel: write("osrelease", "6.8.0-test\n")?,
            jobs_dir: dir.path().to_path_buf(),
            home: dir.path().join("missing"),
        };
        let facts = system_facts(&sources, "repo@sha256:abc", 3, vec!["work".to_owned()]);
        assert_eq!(facts.memory_total_bytes, 2048 * 1024);
        assert_eq!(facts.os, "Debian GNU/Linux 13");
        assert_eq!(facts.kernel, "6.8.0-test");
        assert_eq!(facts.image_digest, "repo@sha256:abc");
        assert!(facts.jobs_disk_free_bytes.is_some());
        assert_eq!(facts.home_disk_free_bytes, None);
        assert_eq!(facts.job_slots, 3);
        assert_eq!(facts.login_names, ["work"]);
        Ok(())
    }
}
