//! Push and pull request step against a local bare origin and a fake `gh`. Own test binary
//! because it spawns children.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::future::{Future, ready};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use fleet_core::Redactor;
use fleet_core::host::{HostKind, HostName};
use fleet_forge::contract::Case;
use fleet_forge::fake::{Fake as ForgeFake, Shape};
use fleet_forge::{Http, HttpError, HttpRequest, HttpResponse, Method, RepoRef};
use fleet_proto::MAX_CI_LOG_BYTES;
use fleet_proto::PRECONDITION_APP_MINT_CAP;
use fleet_proto::is_ci_log;
use fleet_proto::v1::fleet_worker_server::{FleetWorker, FleetWorkerServer};
use fleet_proto::v1::{BoxLogLevel, BoxLogUnit};
use fleet_proto::v1::{CiState, Job, JobState, ReportJobReply, ReportJobRequest};
use fleet_proto::v1::{
    ClaimJobReply, ClaimJobRequest, GetJobCredentialsReply, GetJobCredentialsRequest,
    GetJobTranscriptReply, GetJobTranscriptRequest, GetProfileBlobReply, GetProfileBlobRequest,
    GitIdentity, JobCredential,
};
use fleetd::AgentLauncher;
use fleetd::box_log::BoxLogBuffer;
use fleetd::box_log::journal::RawEntry;
use fleetd::broker::{
    Broker, Denial, ExecError, GhExecutor, Limits, MAX_BODY_BYTES, MAX_TITLE_CHARS, MirrorGit,
    Response,
};
use fleetd::cred::{CredentialBook, CredentialClient, ERR_MINT_CAP};
use fleetd::forge::{Forges, HostPolicy, JobForge};
use fleetd::phase::Clock;
use fleetd::poller::Shutdown;
use fleetd::publish::{PublishGh, PublishGit};
use fleetd::runner::{AgentOutcome, AgentRunner, FinishOutcome, Reporter, RunConfig};
use fleetd::workspace::{RepoPolicy, Workspace};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tonic::Status;

use crate::bounded as common;
use crate::logs;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const GH: &str = r#"#!/bin/sh
root="$GIT_DIR/../.."
if [ "$1" = pr ] && [ "$2" = checks ]; then
  env > "$root/checks.env"
  printf '%s\n' "$@" > "$root/checks.args"
  echo . >> "$root/checks.calls"
  n=$(wc -l < "$root/checks.calls")
  mode=pass
  [ -f "$root/ci" ] && mode=$(cat "$root/ci")
  [ "$mode" = flip ] && { if [ "$n" -lt 3 ]; then mode=pending; else mode=pass; fi; }
  case "$mode" in
  pass) echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"build"},{"bucket":"skipping","link":"","name":"docs"}]'; exit 0 ;;
  fail) echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"build"},{"bucket":"fail","link":"https://example.invalid/actions/runs/9/job/42","name":"test"}]'; exit 1 ;;
  pending) echo '[{"bucket":"pending","link":"https://example.invalid/actions/runs/9/job/41","name":"build"}]'; exit 8 ;;
  mixed) echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"build"},{"bucket":"pending","link":"https://example.invalid/actions/runs/9/job/43","name":"slow"}]'; exit 8 ;;
  empty) echo '[]'; exit 0 ;;
  alt) if [ $((n % 2)) -eq 1 ]; then echo '[{"bucket":"pass","link":"","name":"a"}]'; exit 0; fi; echo '[{"bucket":"pending","link":"","name":"a"}]'; exit 8 ;;
  partial) if [ "$n" -lt 2 ]; then echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"lint"}]'; exit 0; fi; echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"lint"},{"bucket":"fail","link":"https://example.invalid/actions/runs/9/job/42","name":"test"}]'; exit 1 ;;
  unipass) printf '%s\n' '[{"bucket":"pass","link":"https://example.invalid/caf\u00e9","name":"build"}]'; exit 0 ;;
  unipend) printf '%s\n' '[{"bucket":"pending","link":"https://example.invalid/a\u200bb","name":"build"}]'; exit 8 ;;
  bigout) printf '%s\n' '[{"bucket":"pass","link":"","name":"build"}]'; head -c 70000 /dev/zero | tr '\0' ' '; exit 0 ;;
  passbad) echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"build"}]'; exit 3 ;;
  flipfail) if [ "$n" -lt 3 ]; then echo '[{"bucket":"pending","link":"https://example.invalid/actions/runs/9/job/41","name":"build"}]'; exit 8; fi; echo '[{"bucket":"fail","link":"https://example.invalid/actions/runs/9/job/42","name":"test"}]'; exit 1 ;;
  linkerr) if [ "$n" -lt 2 ]; then echo '[{"bucket":"pending","link":"https://example.invalid/actions/runs/9/job/41","name":"build"}]'; exit 8; fi; echo 'not json'; exit 1 ;;
  passnolink) if [ "$n" -lt 2 ]; then echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"build"}]'; exit 0; fi; echo '[{"bucket":"pass","link":"","name":"build"}]'; exit 0 ;;
  none) echo "no checks reported on the 'swarm/job1' branch" >&2; exit 1 ;;
  junk) echo 'not json'; exit 0 ;;
  esac
  exit 0
fi
if [ "$1" = run ] && [ "$2" = view ]; then
  printf '%s\n' "$@" > "$root/run.args"
  [ -f "$root/slowlog" ] && sleep 20
  [ -f "$root/runfail" ] && { echo leaked-log; exit 1; }
  if [ -f "$root/hugelog" ]; then
    head -c 1000000 /dev/zero | tr '\0' a
    echo
    echo TAIL-MARK
    exit 0
  fi
  if [ -f "$root/biglog" ]; then
    head -c 30000 /dev/zero | tr '\0' a
    echo
    echo TAIL-MARK
    exit 0
  fi
  printf 'step one\n\033[31mred hunter2-hunter2\033[0m\nerror: it broke\r\n'
  exit 0
fi
if [ "$1" = pr ] && [ "$2" = list ]; then
  printf '%s\n' "$@" > "$root/list.args"
  [ -f "$root/existing" ] && cat "$root/existing"
  exit 0
fi
[ "$1" = pr ] && [ "$2" = create ] && echo . >> "$root/create.calls"
env > "$root/gh.env"
printf '%s\n' "$@" > "$root/gh.args"
if [ -f "$HOME/.config/gh/config.yml" ] || [ -f "$GH_CONFIG_DIR/config.yml" ]; then env > "$root/gh.sawconfig"; fi
case "$(cat "$root/mode")" in
ok) echo "created"; echo "https://example.invalid/pr/7"; exit 0 ;;
fail) echo "boom hunter2-hunter2 detail" >&2; exit 1 ;;
long) head -c 2000 /dev/zero | tr '\0' x >&2; echo " END hunter2-hunter2" >&2; exit 1 ;;
esac
"#;

const GIT: &str = r#"#!/bin/sh
sub=
for a in "$@"; do
  case "$a" in
  -c | core.* | credential.* | http.* | commit.* | gc.* | maintenance.* | filter.*) ;;
  *) sub=$a; break ;;
  esac
done
root="${GIT_DIR:-$PWD}/.."
env > "$root/git-$sub.env"
printf '%s\n' "$@" > "$root/git-$sub.args"
if [ "$sub" = rev-list ] && [ -e "$root/emptycount" ]; then exit 0; fi
if [ "$sub" = push ]; then echo . >> "$root/push.calls"; fi
if [ "$sub" = push ] && [ -e "$root/hold" ]; then
  i=0
  while [ ! -e "$root/release" ] && [ "$i" -lt 600 ]; do sleep 0.05; i=$((i + 1)); done
fi
exec git "$@"
"#;

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Ok,
    Stale,
    Cancel,
    StaleInCi,
    CancelInCi,
    RejectCi,
    RejectTerminal,
}

struct Fake(mpsc::UnboundedSender<ReportJobRequest>, Reply);

impl Reporter for Fake {
    fn job_layers(
        &self,
        _request: fleet_proto::v1::GetJobLayersRequest,
    ) -> impl Future<Output = Result<fleet_proto::v1::GetJobLayersReply, Status>> + Send {
        ready(Ok(fleet_proto::v1::GetJobLayersReply::default()))
    }
    fn report(
        &self,
        request: ReportJobRequest,
    ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
        let renewal = request.chunks.is_empty() && request.terminal_state.is_none();
        let in_ci = request.ci.is_some();
        let ends = request.terminal_state.is_some();
        let _ = self.0.send(request);
        match self.1 {
            Reply::RejectCi if ends && in_ci => {
                ready(Err(Status::invalid_argument("invalid job telemetry")))
            }
            Reply::RejectTerminal if ends => {
                ready(Err(Status::invalid_argument("invalid job telemetry")))
            }
            Reply::Stale if renewal => ready(Err(Status::failed_precondition("stale"))),
            Reply::StaleInCi if in_ci => ready(Err(Status::failed_precondition("stale"))),
            Reply::Cancel if renewal => ready(Ok(ReportJobReply {
                cancel_requested: true,
                ..ReportJobReply::default()
            })),
            Reply::CancelInCi if in_ci => ready(Ok(ReportJobReply {
                cancel_requested: true,
                ..ReportJobReply::default()
            })),
            _ => ready(Ok(ReportJobReply::default())),
        }
    }
}

fn gh() -> &'static Path {
    static DIR: OnceLock<(TempDir, PathBuf)> = OnceLock::new();
    let (_, path) = DIR.get_or_init(|| {
        let dir = TempDir::new().unwrap_or_else(|_| std::process::abort());
        let path = dir.path().join("gh");
        std::fs::write(&path, GH).unwrap_or_else(|_| std::process::abort());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|_| std::process::abort());
        (dir, path)
    });
    path
}

const CLAUDE: &str = r#"#!/bin/sh
case "${2#*:}" in
write) echo agent > new.txt ;;
slow) sleep 0.6; echo agent > new.txt ;;
commit) echo agent > new.txt; git add -A; git commit -q -m "feat: by the agent" ;;
secret) echo "key hunter2-hunter2" > leak.txt ;;
trap)
  echo agent > new.txt
  printf '* filter=evil\n' > .gitattributes
  git config filter.evil.clean "touch '$FLEET_TEST_MARKS/filter'; cat"
  git config core.fsmonitor "touch '$FLEET_TEST_MARKS/fsmonitor'"
  hooks=$(git rev-parse --git-path hooks)
  mkdir -p "$hooks"
  printf '#!/bin/sh\ntouch "%s/hook"\n' "$FLEET_TEST_MARKS" > "$hooks/pre-commit"
  printf '#!/bin/sh\ntouch "%s/hook"\n' "$FLEET_TEST_MARKS" > "$hooks/commit-msg"
  chmod +x "$hooks/pre-commit" "$hooks/commit-msg"
  ;;
esac
exit 0
"#;

fn claude() -> &'static Path {
    static DIR: OnceLock<(TempDir, PathBuf)> = OnceLock::new();
    let (_, path) = DIR.get_or_init(|| {
        let dir = TempDir::new().unwrap_or_else(|_| std::process::abort());
        let path = dir.path().join("claude");
        std::fs::write(&path, CLAUDE).unwrap_or_else(|_| std::process::abort());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|_| std::process::abort());
        (dir, path)
    });
    path
}

fn git_wrapper() -> &'static Path {
    static DIR: OnceLock<(TempDir, PathBuf)> = OnceLock::new();
    let (_, path) = DIR.get_or_init(|| {
        let dir = TempDir::new().unwrap_or_else(|_| std::process::abort());
        let path = dir.path().join("git");
        std::fs::write(&path, GIT).unwrap_or_else(|_| std::process::abort());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|_| std::process::abort());
        (dir, path)
    });
    path
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()?;
    assert!(out.status.success());
    Ok(String::from_utf8(out.stdout)?)
}

struct Rig {
    dir: TempDir,
    origin: PathBuf,
    worktree: PathBuf,
}

async fn rig(mode: &str) -> Result<Rig, Box<dyn std::error::Error>> {
    rig_at(mode, false).await
}

fn relative_jobs_root(dir: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let mut relative = PathBuf::new();
    for _ in std::env::current_dir()?.components().skip(1) {
        relative.push("..");
    }
    relative.push(dir.strip_prefix("/")?);
    relative.push("work");
    assert!(relative.is_relative());
    Ok(relative)
}

fn template() -> &'static Path {
    static DIR: OnceLock<(TempDir, PathBuf)> = OnceLock::new();
    let (_, path) = DIR.get_or_init(|| {
        let dir = TempDir::new().unwrap_or_else(|_| std::process::abort());
        let root = dir.path().to_path_buf();
        seed_template(&root).unwrap_or_else(|_| std::process::abort());
        (dir, root)
    });
    path
}

fn seed_template(root: &Path) -> TestResult {
    let origin = root.join("origin.git");
    let seed = root.join("seed");
    std::fs::create_dir(&origin)?;
    std::fs::create_dir(&seed)?;
    git(&origin, &["init", "--bare", "--quiet", "-b", "main"])?;
    git(&seed, &["init", "--quiet", "-b", "main"])?;
    std::fs::write(seed.join("a.txt"), "a")?;
    git(&seed, &["add", "."])?;
    git(&seed, &["commit", "--quiet", "-m", "seed"])?;
    git(
        &seed,
        &["push", "--quiet", &origin.to_string_lossy(), "main"],
    )?;
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> TestResult {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

async fn rig_at(mode: &str, relative: bool) -> Result<Rig, Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let origin = dir.path().join("origin.git");
    copy_tree(&template().join("origin.git"), &origin)?;
    copy_tree(&template().join("seed"), &dir.path().join("seed"))?;
    std::fs::write(dir.path().join("mode"), mode)?;
    let root = if relative {
        let raw = relative_jobs_root(dir.path())?
            .to_string_lossy()
            .into_owned();
        fleetd::Config::resolve(None, &|name| {
            (name == "FLEETD_JOBS_DIR").then(|| raw.clone())
        })?
        .jobs_dir
    } else {
        dir.path().join("work")
    };
    let checkout = Workspace::new(&root)
        .with_policy(test_policy())
        .prepare("job1", &origin.to_string_lossy(), "main")
        .await?;
    Ok(Rig {
        dir,
        origin,
        worktree: checkout.path,
    })
}

fn agent(rig: &Rig) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    agent_with(rig, PathBuf::from(env!("CARGO_BIN_EXE_fleetd")))
}

fn test_policy() -> RepoPolicy {
    RepoPolicy::new(["github.com"]).with_file_repos()
}

fn agent_with(
    rig: &Rig,
    askpass_bin: PathBuf,
) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    agent_with_policy(rig, askpass_bin, test_policy())
}

fn agent_with_policy(
    rig: &Rig,
    askpass_bin: PathBuf,
    policy: RepoPolicy,
) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    agent_build(rig, askpass_bin, policy, Duration::from_secs(30))
}

fn agent_paced(
    rig: &Rig,
    askpass_bin: PathBuf,
    report_interval: Duration,
) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    agent_build(rig, askpass_bin, test_policy(), report_interval)
}

fn agent_replying(
    rig: &Rig,
    reply: Reply,
) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    agent_assemble(
        rig,
        PathBuf::from(env!("CARGO_BIN_EXE_fleetd")),
        test_policy(),
        Duration::from_millis(100),
        reply,
    )
}

fn agent_build(
    rig: &Rig,
    askpass_bin: PathBuf,
    policy: RepoPolicy,
    report_interval: Duration,
) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    agent_assemble(rig, askpass_bin, policy, report_interval, Reply::Ok)
}

fn agent_assemble(
    rig: &Rig,
    askpass_bin: PathBuf,
    policy: RepoPolicy,
    report_interval: Duration,
    reply: Reply,
) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    agent_final(
        rig,
        askpass_bin,
        policy,
        report_interval,
        reply,
        Duration::from_secs(30),
    )
}

fn agent_waiting(
    rig: &Rig,
    report_interval: Duration,
    reply: Reply,
    ci_deadline: Duration,
) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    agent_final(
        rig,
        PathBuf::from(env!("CARGO_BIN_EXE_fleetd")),
        test_policy(),
        report_interval,
        reply,
        ci_deadline,
    )
}

fn agent_final(
    rig: &Rig,
    askpass_bin: PathBuf,
    policy: RepoPolicy,
    report_interval: Duration,
    reply: Reply,
    ci_deadline: Duration,
) -> (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut config = RunConfig::new("/bin/echo", false);
    config.ci_deadline = ci_deadline;
    config.ci_poll_initial = Duration::from_millis(20);
    config.ci_poll_cap = Duration::from_millis(50);
    config.ci_log_budget = Duration::from_secs(2);
    config.repo_policy = policy;
    config.report_interval = report_interval;
    gh().clone_into(&mut config.gh_bin);
    git_wrapper().clone_into(&mut config.git_bin);
    config.askpass_bin = askpass_bin;
    let mut env: Vec<(OsString, OsString)> = vec![
        ("HOME".into(), rig.dir.path().into()),
        ("GH_TOKEN".into(), "not-a-real-gh-value".into()),
        ("GITHUB_TOKEN".into(), "not-a-real-github-value".into()),
        ("GH_ENTERPRISE_TOKEN".into(), "not-a-real-ent-value".into()),
        ("XDG_CONFIG_HOME".into(), rig.dir.path().join("xdg").into()),
        ("GH_CONFIG_DIR".into(), rig.dir.path().join("ghreal").into()),
        ("SSH_AUTH_SOCK".into(), "/not/a/sock".into()),
        ("GIT_SSH".into(), "/not/ssh".into()),
        ("GIT_SSH_COMMAND".into(), "/not/ssh".into()),
        ("GIT_PROXY_COMMAND".into(), "/not/proxy".into()),
        ("GIT_EXEC_PATH".into(), "/not/exec".into()),
        ("GIT_TEMPLATE_DIR".into(), "/not/tpl".into()),
        ("GIT_CONFIG_COUNT".into(), "1".into()),
        ("LD_PRELOAD".into(), "/not/lib.so".into()),
        ("DYLD_INSERT_LIBRARIES".into(), "/not/lib.dylib".into()),
        ("GIT_ASKPASS".into(), "/not/a/real/askpass".into()),
        ("FLEET_TOKEN".into(), "not-a-real-fleet-value".into()),
        ("KEPT_VALUE".into(), "kept".into()),
        ("GH_HOST".into(), "evil.invalid".into()),
    ];
    env.extend(std::env::var_os("PATH").map(|path| ("PATH".into(), path)));
    config.base_env = env;
    if let Ok(path) = std::fs::read_to_string(rig.dir.path().join("ghbin")) {
        config.gh_bin = path.into();
    }
    if let Ok(text) = std::fs::read_to_string(rig.dir.path().join("poll")) {
        let ms: Vec<u64> = text
            .split_whitespace()
            .filter_map(|n| n.parse().ok())
            .collect();
        if let [initial, cap] = ms[..] {
            config.ci_poll_initial = Duration::from_millis(initial);
            config.ci_poll_cap = Duration::from_millis(cap);
        }
    }
    (
        AgentRunner::new(config, Fake(tx, reply), Redactor::new(["hunter2-hunter2"])),
        rx,
    )
}

fn job(rig: &Rig, open_pr: bool) -> Job {
    Job {
        repo: rig.origin.to_string_lossy().into_owned(),
        job_id: "job1".into(),
        attempt: 1,
        r#box: "boxa".into(),
        base_ref: "main".into(),
        open_pr,
        ..Job::default()
    }
}

fn commit(rig: &Rig) -> TestResult {
    std::fs::write(rig.worktree.join("b.txt"), "b")?;
    git(&rig.worktree, &["add", "."])?;
    git(&rig.worktree, &["commit", "--quiet", "-m", "work"])?;
    Ok(())
}

fn drain(rx: &mut mpsc::UnboundedReceiver<ReportJobRequest>) -> Vec<ReportJobRequest> {
    let mut all = Vec::new();
    while let Ok(request) = rx.try_recv() {
        all.push(request);
    }
    all
}

fn pushed(rig: &Rig) -> Result<bool, Box<dyn std::error::Error>> {
    Ok(!git(&rig.origin, &["branch", "--list", "swarm/job1"])?
        .trim()
        .is_empty())
}

#[tokio::test]
async fn a_relative_jobs_dir_still_finishes_and_pushes() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig_at("ok", true).await?;
        assert!(rig.worktree.is_absolute());
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, false), &rig.worktree, shutdown)
            .await?;
        assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
        assert!(pushed(&rig)?);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn finish_pushes_and_opens_pr() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, mut rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/job1".into()),
                pr_url: Some("https://example.invalid/pr/7".into()),
            }
        );
        assert!(pushed(&rig)?);
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Succeeded.into()));
        assert_eq!(last.branch.as_deref(), Some("swarm/job1"));
        assert_eq!(last.pr_url.as_deref(), Some("https://example.invalid/pr/7"));
        let args = std::fs::read_to_string(rig.dir.path().join("gh.args"))?;
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "pr",
                "create",
                "--repo",
                &rig.origin.to_string_lossy(),
                "--head",
                "swarm/job1",
                "--base",
                "main",
                "--title",
                "work",
                "--body",
                "Fleet job job1",
            ]
        );
        let env = std::fs::read_to_string(rig.dir.path().join("gh.env"))?;
        assert!(env.contains("GH_TOKEN=not-a-real-gh-value"));
        assert!(!env.contains("FLEET_TOKEN"));
        assert!(!env.contains("KEPT_VALUE"));
        assert!(!env.contains("GIT_ASKPASS"));
        Ok(())
    }))
    .await
}

fn recorded(rig: &Rig, sub: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(std::fs::read_to_string(
        rig.dir.path().join("work").join(format!("git-{sub}.env")),
    )?)
}

#[tokio::test]
async fn only_the_push_gets_the_askpass_and_no_helper_runs_with_tokens_in_the_agent_repo()
-> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let push = recorded(&rig, "push")?;
        assert!(push.contains(&format!("GIT_ASKPASS={}\n", env!("CARGO_BIN_EXE_fleetd"))));
        assert!(push.contains("FLEETD_ASKPASS=1\n"));
        assert!(!push.contains("/not/a/real/askpass"));
        assert!(push.contains("GH_TOKEN=not-a-real-gh-value\n"));
        let args = std::fs::read_to_string(rig.dir.path().join("work").join("git-push.args"))?;
        assert!(!args.contains("not-a-real-gh-value"));
        assert!(args.contains("push"));
        assert!(!push.contains("GITHUB_TOKEN"));
        assert!(!push.contains("GH_ENTERPRISE_TOKEN"));
        assert!(push.contains("GIT_CONFIG_GLOBAL=/dev/null"));
        assert!(push.contains("GIT_CONFIG_NOSYSTEM=1"));
        for sub in ["init", "fetch", "rev-list", "log"] {
            let env = recorded(&rig, sub)?;
            assert!(!env.contains("GH_TOKEN"), "{sub}");
            assert!(!env.contains("GIT_ASKPASS"), "{sub}");
            assert!(!env.contains("FLEET_TOKEN"), "{sub}");
            assert!(env.contains("GIT_CONFIG_GLOBAL=/dev/null"), "{sub}");
        }
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn planted_agent_config_neither_runs_nor_redirects_the_push() -> TestResult {
    common::bounded(Box::pin(async {
    let rig = rig("ok").await?;
    commit(&rig)?;
    let marker = rig.dir.path().join("marker");
    let hook = format!("sh -c 'echo run >> {}'", marker.display());
    let origin = rig.origin.to_string_lossy().into_owned();
    let hooks = rig.dir.path().join("hooks");
    std::fs::create_dir(&hooks)?;
    let pre_push = hooks.join("pre-push");
    std::fs::write(
        &pre_push,
        format!("#!/bin/sh\necho run >> {}\n", marker.display()),
    )?;
    std::fs::set_permissions(&pre_push, std::fs::Permissions::from_mode(0o755))?;
    let redirected = rig.dir.path().join("redirected/");
    let plant = |dir: &Path| -> TestResult {
        git(dir, &["config", "core.sshCommand", &hook])?;
        git(dir, &["config", "credential.helper", &format!("!{hook}")])?;
        git(dir, &["config", "core.fsmonitor", &hook])?;
        git(dir, &["config", "core.hooksPath", &hooks.to_string_lossy()])?;
        git(dir, &["config", "remote.origin.pushurl", &hook])?;
        git(
            dir,
            &[
                "config",
                &format!("url.{}.insteadOf", redirected.display()),
                &origin,
            ],
        )?;
        Ok(())
    };
    plant(&rig.worktree)?;
    std::fs::write(
        rig.dir.path().join(".gitconfig"),
        format!(
            "[url \"{}\"]\n\tinsteadOf = {origin}\n[core]\n\tsshCommand = {hook}\n\thooksPath = {}\n",
            redirected.display(),
            hooks.display()
        ),
    )?;
    let (agent, _rx) = agent(&rig);
    let (_trigger, shutdown) = Shutdown::channel();
    let outcome = agent
        .finish(&job(&rig, false), &rig.worktree, shutdown)
        .await?;
    assert_eq!(
        outcome,
        FinishOutcome::Succeeded {
            branch: Some("swarm/job1".into()),
            pr_url: None,
        }
    );
    assert!(pushed(&rig)?);
    assert!(!marker.exists());
    assert!(!redirected.exists());
    Ok(())
    }))
    .await
}

#[tokio::test]
async fn an_empty_commit_count_fails_instead_of_meaning_zero() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        std::fs::write(rig.dir.path().join("work").join("emptycount"), "")?;
        let (agent, mut rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Failed {
                error: "job commits could not be inspected"
            }
        );
        assert!(!pushed(&rig)?);
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Failed.into()));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn no_changes_succeeds() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("fail").await?;
        let (agent, mut rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: None,
                pr_url: None,
            }
        );
        assert!(!pushed(&rig)?);
        assert!(!rig.dir.path().join("gh.args").exists());
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Succeeded.into()));
        assert_eq!(last.branch, None);
        assert_eq!(last.pr_url, None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_without_a_pr_only_pushes() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("fail").await?;
        commit(&rig)?;
        let (agent, mut rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, false), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/job1".into()),
                pr_url: None,
            }
        );
        assert!(pushed(&rig)?);
        assert!(!rig.dir.path().join("gh.args").exists());
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.pr_url, None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn the_lease_is_renewed_while_the_push_runs() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        std::fs::write(rig.dir.path().join("work").join("hold"), "")?;
        let (agent, mut rx) = agent_paced(
            &rig,
            PathBuf::from(env!("CARGO_BIN_EXE_fleetd")),
            Duration::from_millis(100),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        let release = rig.dir.path().join("work").join("release");
        let releaser = async {
            let mut renewals = 0;
            while renewals < 3 {
                let report = rx.recv().await.ok_or("reports ended")?;
                if report.chunks.is_empty() && report.terminal_state.is_none() {
                    renewals += 1;
                }
            }
            std::fs::write(&release, "")?;
            Ok::<_, Box<dyn std::error::Error>>(renewals)
        };
        let spec = job(&rig, true);
        let (finished, renewals) =
            tokio::join!(agent.finish(&spec, &rig.worktree, shutdown), releaser);
        finished?;
        assert!(renewals? >= 3);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_lost_lease_skips_the_push_and_the_terminal_report() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        std::fs::write(rig.dir.path().join("work").join("hold"), "")?;
        let (agent, mut rx) = agent_replying(&rig, Reply::Stale);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(outcome, FinishOutcome::Lost);
        assert!(!pushed(&rig)?);
        assert!(drain(&mut rx).iter().all(|r| r.terminal_state.is_none()));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_cancel_reply_stops_the_push_and_reports_cancelled() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        std::fs::write(rig.dir.path().join("work").join("hold"), "")?;
        let (agent, mut rx) = agent_replying(&rig, Reply::Cancel);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(outcome, FinishOutcome::Cancelled);
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Cancelled.into()));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn finish_continues_the_chunk_numbers_of_the_run() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("fail").await?;
        let (agent, mut rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let ran = agent
            .run(&job(&rig, true), &rig.worktree, shutdown.clone())
            .await?;
        assert_eq!(ran, AgentOutcome::Succeeded);
        commit(&rig)?;
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let seqs: Vec<u64> = drain(&mut rx)
            .iter()
            .flat_map(|r| r.chunks.iter().map(|c| c.seq))
            .collect();
        assert_eq!(seqs, [1, 2]);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_gh_failure_reports_a_fixed_error() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("fail").await?;
        commit(&rig)?;
        let (agent, mut rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Failed {
                error: "pull request could not be opened"
            }
        );
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Failed.into()));
        assert_eq!(
            last.error.as_deref(),
            Some("pull request could not be opened")
        );
        assert_eq!(last.pr_url, None);
        let text: String = reports
            .iter()
            .flat_map(|r| r.chunks.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(text.contains("boom [REDACTED] detail"));
        assert!(!text.contains("hunter2"));
        Ok(())
    }))
    .await
}

fn keys(env: &str) -> std::collections::BTreeSet<String> {
    env.lines()
        .filter_map(|l| l.split_once('=').map(|(k, _)| k.to_owned()))
        .filter(|k| !matches!(k.as_str(), "PWD" | "SHLVL" | "_" | "OLDPWD"))
        .collect()
}

fn set(names: &[&str]) -> std::collections::BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[tokio::test]
async fn credentialed_children_get_only_their_credential_and_scratch_dirs() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let common = [
            "PATH",
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "GIT_DIR",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_NOSYSTEM",
            "GIT_TERMINAL_PROMPT",
            "GH_PROMPT_DISABLED",
            "GIT_ALLOW_PROTOCOL",
        ];
        let mut push = set(&common);
        push.insert("GIT_ASKPASS".into());
        push.insert("FLEETD_ASKPASS".into());
        push.insert("GH_TOKEN".into());
        push.insert("FLEETD_ASKPASS_HOST".into());
        assert_eq!(keys(&recorded(&rig, "push")?), push);
        for sub in ["init", "fetch", "rev-list", "log"] {
            assert_eq!(keys(&recorded(&rig, sub)?), set(&common), "{sub}");
        }
        let mut gh = set(&common);
        gh.remove("GIT_ALLOW_PROTOCOL");
        gh.extend(
            [
                "GH_TOKEN",
                "GH_HOST",
                "GH_CONFIG_DIR",
                "GH_NO_UPDATE_NOTIFIER",
                "GH_BROWSER",
                "GH_EDITOR",
                "GH_PAGER",
                "PAGER",
            ]
            .map(String::from),
        );
        let env = std::fs::read_to_string(rig.dir.path().join("gh.env"))?;
        let mut seen = keys(&env);
        seen.remove("GIT_ALLOW_PROTOCOL");
        assert_eq!(seen, gh);
        let real = rig.dir.path().to_string_lossy().into_owned();
        for line in env
            .lines()
            .filter(|l| l.starts_with("HOME=") || l.starts_with("GH_CONFIG_DIR="))
        {
            assert!(line.contains(".finish-job1"), "{line}");
        }
        assert!(!env.contains(&format!("HOME={real}\n")));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn planted_real_home_config_is_never_read_by_gh_or_push() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let marker = rig.dir.path().join("marker");
        let hook = format!("sh -c 'echo run >> {}'", marker.display());
        let ssh = rig.dir.path().join(".ssh");
        std::fs::create_dir(&ssh)?;
        std::fs::write(
            ssh.join("config"),
            format!("Host *\n\tProxyCommand {hook}\n\tLocalCommand {hook}\n"),
        )?;
        for dir in [
            rig.dir.path().join(".config/gh"),
            rig.dir.path().join("xdg/gh"),
            rig.dir.path().join("ghreal"),
        ] {
            std::fs::create_dir_all(&dir)?;
            std::fs::write(
                dir.join("config.yml"),
                format!("http_unix_socket: /nonexistent\nbrowser: {hook}\neditor: {hook}\n"),
            )?;
        }
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
        assert!(!marker.exists());
        assert!(!rig.dir.path().join("gh.sawconfig").exists());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_title_over_the_limit_is_cut_at_a_char_boundary() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        std::fs::write(rig.worktree.join("b.txt"), "b")?;
        git(&rig.worktree, &["add", "."])?;
        let subject = "é".repeat(300);
        git(&rig.worktree, &["commit", "--quiet", "-m", &subject])?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let args = std::fs::read_to_string(rig.dir.path().join("gh.args"))?;
        let title = args.lines().nth(9).ok_or("no title")?;
        assert_eq!(title, "é".repeat(256));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn an_askpass_path_with_quotes_and_substitutions_is_passed_verbatim() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let odd = rig.dir.path().join("it's $(touch pwned) x");
        std::fs::create_dir(&odd)?;
        let bin = odd.join("askpass");
        std::fs::write(&bin, "#!/bin/sh\necho ran\n")?;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
        let (agent, _rx) = agent_with(&rig, bin);
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let push = recorded(&rig, "push")?;
        let line = push
            .lines()
            .find_map(|line| line.strip_prefix("GIT_ASKPASS="))
            .ok_or("no askpass")?;
        let probe = TempDir::new()?;
        assert_eq!(line, odd.join("askpass").to_str().ok_or("path")?);
        let out = Command::new(line)
            .arg("prompt")
            .current_dir(probe.path())
            .output()?;
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout)?, "ran\n");
        assert!(!probe.path().join("pwned").exists());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_repo_outside_the_policy_never_reaches_a_push() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let policy = RepoPolicy::new(["github.com"]);
        let (agent, mut rx) =
            agent_with_policy(&rig, PathBuf::from(env!("CARGO_BIN_EXE_fleetd")), policy);
        for repo in [
            "https://attacker.example/x.git",
            "https://github.com@attacker.example/x.git",
            "https://github.com:8443/x.git",
            "http://github.com/x.git",
            "ssh://github.com/x.git",
            "git://github.com/x.git",
            "file:///tmp/x.git",
            "/tmp/x.git",
        ] {
            let (_trigger, shutdown) = Shutdown::channel();
            let mut bad = job(&rig, true);
            repo.clone_into(&mut bad.repo);
            let outcome = agent.finish(&bad, &rig.worktree, shutdown).await?;
            assert_eq!(
                outcome,
                FinishOutcome::Failed {
                    error: "git push failed"
                },
                "{repo}"
            );
            let reports = drain(&mut rx);
            let last = reports.last().ok_or("no report")?;
            assert_eq!(last.terminal_state, Some(JobState::Failed.into()));
        }
        assert!(!rig.dir.path().join("work").join("git-push.env").exists());
        assert!(!rig.dir.path().join("gh.env").exists());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn the_push_disables_redirect_following() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, false), &rig.worktree, shutdown)
            .await?;
        let args = std::fs::read_to_string(rig.dir.path().join("work").join("git-push.args"))?;
        let lines: Vec<&str> = args.lines().collect();
        assert!(
            lines
                .windows(2)
                .any(|w| w == ["-c", "http.followRedirects=false"]),
            "{args}"
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn the_push_allows_only_https_and_names_the_token_host() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let policy = RepoPolicy::new(["origin.test", "git.example"])
            .with_token_host(Some("origin.test".to_owned()));
        let (agent, _rx) =
            agent_with_policy(&rig, PathBuf::from(env!("CARGO_BIN_EXE_fleetd")), policy);
        let (_trigger, shutdown) = Shutdown::channel();
        let mut remote = job(&rig, false);
        "https://origin.test/x.git".clone_into(&mut remote.repo);
        let outcome = agent.finish(&remote, &rig.worktree, shutdown).await?;
        assert!(matches!(outcome, FinishOutcome::Failed { .. }));
        let push = recorded(&rig, "push")?;
        assert!(push.contains("GIT_ALLOW_PROTOCOL=https\n"), "{push}");
        assert!(push.contains("FLEETD_ASKPASS_HOST=origin.test\n"), "{push}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_second_repo_host_never_receives_the_token_host_credential() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let policy = RepoPolicy::new(["github.com", "gitlab.com"]);
        let (agent, _rx) =
            agent_with_policy(&rig, PathBuf::from(env!("CARGO_BIN_EXE_fleetd")), policy);
        let (_trigger, shutdown) = Shutdown::channel();
        let mut remote = job(&rig, false);
        "https://gitlab.com/o/x.git".clone_into(&mut remote.repo);
        agent.finish(&remote, &rig.worktree, shutdown).await?;
        let push = recorded(&rig, "push")?;
        assert!(push.contains("FLEETD_ASKPASS_HOST=github.com\n"), "{push}");
        assert!(!push.contains("gitlab.com"), "{push}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn the_test_policy_adds_the_file_transport_to_the_push() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, false), &rig.worktree, shutdown)
            .await?;
        let push = recorded(&rig, "push")?;
        assert!(push.contains("GIT_ALLOW_PROTOCOL=file:https\n"), "{push}");
        assert!(push.contains("FLEETD_ASKPASS_HOST=github.com\n"), "{push}");
        Ok(())
    }))
    .await
}

fn claude_agent(
    rig: &Rig,
) -> Result<
    (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>),
    Box<dyn std::error::Error>,
> {
    let marks = rig.dir.path().join("marks");
    std::fs::create_dir_all(&marks)?;
    let (tx, rx) = mpsc::unbounded_channel();
    let mut config = RunConfig::new(claude(), false);
    config.ci_poll_initial = Duration::from_millis(20);
    config.ci_poll_cap = Duration::from_millis(50);
    config.repo_policy = test_policy();
    gh().clone_into(&mut config.gh_bin);
    git_wrapper().clone_into(&mut config.git_bin);
    config.askpass_bin = PathBuf::from(env!("CARGO_BIN_EXE_fleetd"));
    config.jobs_dir = Some(rig.dir.path().join("work"));
    config.env_passthrough = vec!["FLEET_TEST_MARKS".into()];
    let mut env: Vec<(OsString, OsString)> = vec![
        ("HOME".into(), rig.dir.path().into()),
        ("FLEET_TEST_MARKS".into(), marks.into()),
    ];
    env.extend(std::env::var_os("PATH").map(|path| ("PATH".into(), path)));
    config.base_env = env;
    Ok((
        AgentRunner::new(
            config,
            Fake(tx, Reply::Ok),
            Redactor::new(["hunter2-hunter2"]),
        ),
        rx,
    ))
}

async fn run_then_finish(
    rig: &Rig,
    agent: &AgentRunner<Fake>,
    prompt: &str,
) -> Result<FinishOutcome, Box<dyn std::error::Error>> {
    let (_trigger, shutdown) = Shutdown::channel();
    let mut job = job(rig, true);
    job.prompt = prompt.to_owned();
    let ran = agent.run(&job, &rig.worktree, shutdown.clone()).await?;
    assert_eq!(ran, AgentOutcome::Succeeded);
    Ok(agent.finish(&job, &rig.worktree, shutdown).await?)
}

fn ahead(rig: &Rig) -> Result<String, Box<dyn std::error::Error>> {
    Ok(
        git(&rig.origin, &["rev-list", "--count", "main..swarm/job1"])?
            .trim()
            .to_owned(),
    )
}

#[tokio::test]
async fn uncommitted_agent_work_is_committed_once_and_published() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        let (agent, _rx) = claude_agent(&rig)?;
        let outcome = run_then_finish(&rig, &agent, "x:write").await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/job1".into()),
                pr_url: Some("https://example.invalid/pr/7".into()),
            }
        );
        assert_eq!(ahead(&rig)?, "1");
        let log = git(&rig.origin, &["log", "-1", "--format=%s|%an|%ae|%cn", "swarm/job1"])?;
        assert_eq!(
            log.trim(),
            "chore: uncommitted job changes (fleet job job1)|Fleet Job|fleet-job@fleet.invalid|Fleet Job"
        );
        assert_eq!(git(&rig.origin, &["show", "swarm/job1:new.txt"])?, "agent\n");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn work_the_agent_committed_gets_no_extra_commit() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        let (agent, _rx) = claude_agent(&rig)?;
        let outcome = run_then_finish(&rig, &agent, "x:commit").await?;
        assert!(matches!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some(_),
                ..
            }
        ));
        assert_eq!(ahead(&rig)?, "1");
        let subject = git(&rig.origin, &["log", "-1", "--format=%s", "swarm/job1"])?;
        assert_eq!(subject.trim(), "feat: by the agent");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_clean_tree_with_no_commits_succeeds_with_a_no_changes_note() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("fail").await?;
        let (agent, mut rx) = claude_agent(&rig)?;
        let (logs, _guard) = logs::capture_logs();
        let outcome = run_then_finish(&rig, &agent, "x:none").await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: None,
                pr_url: None,
            }
        );
        assert!(!pushed(&rig)?);
        assert_eq!(
            git(&rig.worktree, &["rev-list", "--count", "origin/main..HEAD"])?.trim(),
            "0"
        );
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Succeeded.into()));
        let text: String = reports
            .iter()
            .flat_map(|r| r.chunks.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(text.contains("no_changes"), "{text}");
        assert!(logs.text().contains("no changes"), "[{}]", logs.text());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_with_changes_carries_no_no_changes_note() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        let (agent, mut rx) = claude_agent(&rig)?;
        run_then_finish(&rig, &agent, "x:write").await?;
        let text: String = drain(&mut rx)
            .iter()
            .flat_map(|r| r.chunks.iter().map(|c| c.text.clone()))
            .collect();
        assert!(!text.contains("no_changes"));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn planted_hooks_filters_and_fsmonitor_do_not_run_during_the_fallback() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        let (agent, _rx) = claude_agent(&rig)?;
        let outcome = run_then_finish(&rig, &agent, "x:trap").await?;
        assert!(matches!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some(_),
                ..
            }
        ));
        let marks: Vec<_> = std::fs::read_dir(rig.dir.path().join("marks"))?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<Result<_, _>>()?;
        assert!(marks.is_empty(), "ran: {marks:?}");
        assert_eq!(ahead(&rig)?, "1");
        assert_eq!(
            git(&rig.origin, &["show", "swarm/job1:new.txt"])?,
            "agent\n"
        );
        assert!(git(&rig.origin, &["show", "swarm/job1:.gitattributes"])?.contains("filter=evil"));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_staged_secret_fails_the_job_and_nothing_is_committed() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        let (agent, mut rx) = claude_agent(&rig)?;
        let outcome = run_then_finish(&rig, &agent, "x:secret").await?;
        assert_eq!(
            outcome,
            FinishOutcome::Failed {
                error: "uncommitted changes held a secret value"
            }
        );
        assert!(!pushed(&rig)?);
        assert_eq!(
            git(&rig.worktree, &["rev-list", "--count", "origin/main..HEAD"])?.trim(),
            "0"
        );
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Failed.into()));
        assert_eq!(
            last.error.as_deref(),
            Some("uncommitted changes held a secret value")
        );
        let text: String = reports
            .iter()
            .flat_map(|r| r.chunks.iter().map(|c| c.text.as_str()))
            .collect();
        assert!(!text.contains("hunter2"));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_publish_failure_logs_a_redacted_stderr_tail_of_at_most_512_bytes() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("long").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let (logs, _guard) = logs::capture_logs();
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let out = logs.text();
        assert!(out.contains("job publish step failed"), "{out}");
        assert!(out.contains("END [REDACTED]"), "{out}");
        assert!(!out.contains("hunter2"), "{out}");
        let line = out
            .lines()
            .find(|l| l.contains("job publish step failed"))
            .ok_or("no log line")?;
        let tail = line.split_once("stderr_tail=").ok_or("no tail")?.1;
        let tail_xs = tail.matches('x').count();
        assert!((400..=512).contains(&tail_xs), "{tail_xs}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn every_terminal_report_from_finish_carries_a_summary() -> TestResult {
    common::bounded(Box::pin(async {
        let ok = rig("ok").await?;
        commit(&ok)?;
        let (runner, mut rx) = agent(&ok);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = runner
            .finish(&job(&ok, true), &ok.worktree, shutdown)
            .await?;
        assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Succeeded.into()));
        assert!(last.summary.as_ref().is_some_and(|s| !s.complete));

        let bad = rig("fail").await?;
        commit(&bad)?;
        let (runner, mut rx) = agent(&bad);
        let (_trigger, shutdown) = Shutdown::channel();
        runner
            .finish(&job(&bad, true), &bad.worktree, shutdown)
            .await?;
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Failed.into()));
        assert!(last.summary.is_some());

        let stopped = rig("ok").await?;
        commit(&stopped)?;
        std::fs::write(stopped.dir.path().join("work").join("hold"), "")?;
        let (agent, mut rx) = agent_replying(&stopped, Reply::Cancel);
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&stopped, true), &stopped.worktree, shutdown)
            .await?;
        let reports = drain(&mut rx);
        let last = reports.last().ok_or("no report")?;
        assert_eq!(last.terminal_state, Some(JobState::Cancelled.into()));
        assert!(last.summary.is_some());
        Ok(())
    }))
    .await
}

#[derive(Debug)]
struct ScriptClock(Mutex<VecDeque<u64>>);

impl ScriptClock {
    fn new(millis: &[u64]) -> Arc<Self> {
        Arc::new(Self(Mutex::new(millis.iter().copied().collect())))
    }
}

impl Clock for ScriptClock {
    fn now(&self) -> Duration {
        let mut queue = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let next = if queue.len() > 1 {
            queue.pop_front()
        } else {
            queue.front().copied()
        };
        Duration::from_millis(next.unwrap_or_default())
    }
}

async fn timed_finish(
    mode: &str,
    open_pr: bool,
    changed: bool,
    clock: &[u64],
) -> Result<fleet_proto::v1::JobSummary, Box<dyn std::error::Error>> {
    let rig = rig(mode).await?;
    if changed {
        commit(&rig)?;
    }
    let (agent, mut rx) = agent(&rig);
    let agent = agent.with_clock(ScriptClock::new(clock));
    let (_trigger, shutdown) = Shutdown::channel();
    agent
        .finish(&job(&rig, open_pr), &rig.worktree, shutdown)
        .await?;
    let reports = drain(&mut rx);
    let last = reports.last().ok_or("no report")?;
    Ok(last.summary.clone().ok_or("no summary")?)
}

#[tokio::test]
async fn the_push_and_pr_phases_are_timed_by_the_injected_clock() -> TestResult {
    common::bounded(Box::pin(async {
        let summary = timed_finish("ok", true, true, &[0, 40, 50, 150]).await?;
        assert_eq!(summary.push_ms, Some(40));
        assert_eq!(summary.pr_ms, Some(100));
        assert_eq!(summary.clone_ms, None);
        assert_eq!(summary.queue_wait_ms, None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_without_a_pr_has_a_push_time_and_no_pr_time() -> TestResult {
    common::bounded(Box::pin(async {
        let summary = timed_finish("fail", false, true, &[5, 12]).await?;
        assert_eq!(summary.push_ms, Some(7));
        assert_eq!(summary.pr_ms, None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_with_no_changes_runs_neither_phase() -> TestResult {
    common::bounded(Box::pin(async {
        let summary = timed_finish("fail", true, false, &[5, 12, 20, 90]).await?;
        assert_eq!(summary.push_ms, None);
        assert_eq!(summary.pr_ms, None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_failed_pr_step_still_reports_the_time_both_phases_took() -> TestResult {
    common::bounded(Box::pin(async {
        let summary = timed_finish("fail", true, true, &[0, 3, 3, 33]).await?;
        assert_eq!(summary.push_ms, Some(3));
        assert_eq!(summary.pr_ms, Some(30));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_phase_time_is_capped_at_the_server_maximum() -> TestResult {
    common::bounded(Box::pin(async {
        let over = fleet_proto::MAX_PHASE_MS * 3;
        let summary = timed_finish("ok", false, true, &[0, over]).await?;
        assert_eq!(summary.push_ms, Some(fleet_proto::MAX_PHASE_MS));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_failed_prepare_carries_the_daemon_log_tail() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        let buffer = Arc::new(BoxLogBuffer::new(&Redactor::default()));
        buffer.push(RawEntry {
            unit: BoxLogUnit::Fleetd,
            job: None,
            level: BoxLogLevel::Warn,
            message: "job workspace could not be prepared: clone refused".to_owned(),
            cursor: None,
        });
        let (agent, mut rx) = agent(&rig);
        let agent = agent.with_failure_tail(Some(buffer));
        let work = job(&rig, true);
        agent
            .fail_job(&work, "workspace could not be prepared")
            .await;
        let reports = drain(&mut rx);
        let tail = reports
            .last()
            .and_then(|r| r.failure_log.as_ref())
            .ok_or("no failure log")?;
        assert_eq!(tail.unit, i32::from(BoxLogUnit::Fleetd));
        assert_eq!(tail.lines.len(), 1);
        assert!(tail.lines[0].text.contains("clone refused"));
        assert!(
            reports
                .iter()
                .all(|r| r.terminal_state.is_some() || r.failure_log.is_none())
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn the_clone_time_reaches_the_summary_of_a_failed_prepare_and_of_finish() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        let (agent, mut rx) = agent(&rig);
        let agent = agent.with_clock(ScriptClock::new(&[10, 35]));
        let work = job(&rig, true);
        agent.timed_clone(&work, async {}).await;
        agent
            .fail_job(&work, "workspace could not be prepared")
            .await;
        let reports = drain(&mut rx);
        let summary = reports
            .last()
            .and_then(|r| r.summary.as_ref())
            .ok_or("no summary")?;
        assert_eq!(summary.clone_ms, Some(25));
        assert_eq!(summary.push_ms, None);
        assert_eq!(summary.pr_ms, None);

        let (agent, mut rx) = self::agent(&rig);
        let agent = agent.with_clock(ScriptClock::new(&[100, 160]));
        agent.timed_clone(&work, async {}).await;
        let (_trigger, shutdown) = Shutdown::channel();
        agent.finish(&work, &rig.worktree, shutdown).await?;
        let reports = drain(&mut rx);
        let summary = reports
            .last()
            .and_then(|r| r.summary.as_ref())
            .ok_or("no summary")?;
        assert_eq!(summary.clone_ms, Some(60));
        assert_eq!(summary.push_ms, None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_sha_base_job_pushes_its_commits_and_opens_no_pr() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("fail").await?;
        let sha = git(&rig.worktree, &["rev-parse", "HEAD"])?
            .trim()
            .to_owned();
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let mut pinned = job(&rig, false);
        pinned.base_ref = sha;
        let outcome = agent.finish(&pinned, &rig.worktree, shutdown).await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/job1".into()),
                pr_url: None,
            }
        );
        assert!(pushed(&rig)?);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_sha_base_job_with_no_commits_succeeds_without_a_push() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("fail").await?;
        let sha = git(&rig.worktree, &["rev-parse", "HEAD"])?
            .trim()
            .to_owned();
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let mut pinned = job(&rig, false);
        pinned.base_ref = sha;
        let outcome = agent.finish(&pinned, &rig.worktree, shutdown).await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: None,
                pr_url: None,
            }
        );
        assert!(!pushed(&rig)?);
        Ok(())
    }))
    .await
}

const CI_PR: &str = "https://example.invalid/pr/7";
const CI_LINK: &str = "https://example.invalid/actions/runs/9/job/";

fn set_ci(rig: &Rig, mode: &str) -> TestResult {
    std::fs::write(rig.dir.path().join("ci"), mode)?;
    Ok(())
}

fn polls(rig: &Rig) -> usize {
    std::fs::read_to_string(rig.dir.path().join("checks.calls"))
        .map_or(0, |text| text.lines().count())
}

fn ci_of(request: &ReportJobRequest) -> Option<(i32, Option<String>)> {
    request.ci.as_ref().map(|ci| (ci.state, ci.url.clone()))
}

async fn finished_with(
    mode: &str,
    deadline: Duration,
) -> Result<(Rig, FinishOutcome, Vec<ReportJobRequest>), Box<dyn std::error::Error>> {
    let rig = rig("ok").await?;
    commit(&rig)?;
    set_ci(&rig, mode)?;
    let (agent, mut rx) = agent_waiting(&rig, Duration::from_millis(100), Reply::Ok, deadline);
    let (_trigger, shutdown) = Shutdown::channel();
    let outcome = agent
        .finish(&job(&rig, true), &rig.worktree, shutdown)
        .await?;
    let reports = drain(&mut rx);
    Ok((rig, outcome, reports))
}

fn terminal(reports: &[ReportJobRequest]) -> Result<&ReportJobRequest, Box<dyn std::error::Error>> {
    Ok(reports
        .last()
        .filter(|r| r.terminal_state.is_some())
        .ok_or("no terminal report")?)
}

#[tokio::test]
async fn pending_checks_are_reported_until_they_pass() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, outcome, reports) = finished_with("flip", Duration::from_secs(30)).await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/job1".into()),
                pr_url: Some(CI_PR.into())
            }
        );
        let pending: Vec<_> = reports
            .iter()
            .filter(|r| {
                r.ci.as_ref()
                    .is_some_and(|ci| ci.state == CiState::Pending as i32)
            })
            .collect();
        assert_eq!(pending.len(), 3);
        assert!(pending.iter().all(|r| r.terminal_state.is_none()));
        let last = terminal(&reports)?;
        assert_eq!(last.terminal_state, Some(JobState::Succeeded.into()));
        assert_eq!(last.pr_url.as_deref(), Some(CI_PR));
        assert_eq!(
            ci_of(last),
            Some((CiState::Success as i32, Some(format!("{CI_LINK}41"))))
        );
        assert_eq!(polls(&rig), 4);
        let args = std::fs::read_to_string(rig.dir.path().join("checks.args"))?;
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            ["pr", "checks", CI_PR, "--json", "bucket,link"]
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn passing_checks_end_success_on_the_second_settled_poll() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, _, reports) = finished_with("pass", Duration::from_secs(30)).await?;
        assert_eq!(polls(&rig), 2);
        let early = reports
            .iter()
            .filter(|r| r.ci.is_some() && r.terminal_state.is_none())
            .count();
        assert_eq!(early, 1);
        let last = terminal(&reports)?;
        assert_eq!(
            last.ci.as_ref().map(|ci| ci.state),
            Some(CiState::Success as i32)
        );
        assert_eq!(last.ci.as_ref().and_then(|ci| ci.failure_log.clone()), None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_failed_check_ends_failure_with_the_redacted_log() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, outcome, reports) = finished_with("fail", Duration::from_secs(30)).await?;
        assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
        let last = terminal(&reports)?;
        assert_eq!(last.terminal_state, Some(JobState::Succeeded.into()));
        let ci = last.ci.as_ref().ok_or("no ci")?;
        assert_eq!(ci.state, CiState::Failure as i32);
        assert_eq!(ci.url.as_deref(), Some(format!("{CI_LINK}42").as_str()));
        let log = ci.failure_log.as_deref().ok_or("no log")?;
        assert_eq!(log, "step one\n[31mred [REDACTED][0m\nerror: it broke");
        assert!(is_ci_log(log));
        let args = std::fs::read_to_string(rig.dir.path().join("run.args"))?;
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "run",
                "view",
                "--job",
                "42",
                "--repo",
                &rig.origin.to_string_lossy(),
                "--log-failed"
            ]
        );
        assert_eq!(polls(&rig), 1);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_long_failure_log_keeps_its_tail_within_the_cap() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "fail")?;
        std::fs::write(rig.dir.path().join("biglog"), "")?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_millis(100),
            Reply::Ok,
            Duration::from_secs(30),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let reports = drain(&mut rx);
        let log = terminal(&reports)?
            .ci
            .as_ref()
            .and_then(|ci| ci.failure_log.clone())
            .ok_or("no log")?;
        assert!(log.len() <= MAX_CI_LOG_BYTES);
        assert!(log.ends_with("TAIL-MARK"));
        assert!(is_ci_log(&log));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_failure_seen_before_the_deadline_stays_failure_when_the_log_is_slow() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "flipfail")?;
        std::fs::write(rig.dir.path().join("slowlog"), "")?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_millis(100),
            Reply::Ok,
            Duration::from_millis(400),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let reports = drain(&mut rx);
        let last = terminal(&reports)?;
        assert_eq!(
            ci_of(last),
            Some((CiState::Failure as i32, Some(format!("{CI_LINK}42"))))
        );
        assert_eq!(last.ci.as_ref().and_then(|ci| ci.failure_log.clone()), None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_gh_error_after_a_link_keeps_the_link_through_the_timeout() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, _, reports) = finished_with("linkerr", Duration::from_millis(400)).await?;
        assert!(polls(&rig) >= 3);
        let pending: Vec<_> = reports
            .iter()
            .filter_map(|r| r.ci.as_ref())
            .filter(|ci| ci.state == CiState::Pending as i32)
            .collect();
        assert!(pending.len() >= 2);
        assert!(
            pending
                .iter()
                .all(|ci| ci.url.as_deref() == Some(format!("{CI_LINK}41").as_str()))
        );
        assert_eq!(
            ci_of(terminal(&reports)?),
            Some((CiState::Timeout as i32, Some(format!("{CI_LINK}41"))))
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_passing_poll_without_a_link_keeps_the_first_link_on_success() -> TestResult {
    common::bounded(Box::pin(async {
        let (_, _, reports) = finished_with("passnolink", Duration::from_secs(30)).await?;
        assert_eq!(
            ci_of(terminal(&reports)?),
            Some((CiState::Success as i32, Some(format!("{CI_LINK}41"))))
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn checks_still_pending_at_the_deadline_end_timeout() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, outcome, reports) = finished_with("pending", Duration::from_millis(400)).await?;
        assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
        let last = terminal(&reports)?;
        assert_eq!(last.terminal_state, Some(JobState::Succeeded.into()));
        assert_eq!(
            ci_of(last),
            Some((CiState::Timeout as i32, Some(format!("{CI_LINK}41"))))
        );
        assert!(polls(&rig) >= 2);
        let pending = reports
            .iter()
            .filter(|r| {
                r.ci.as_ref()
                    .is_some_and(|ci| ci.state == CiState::Pending as i32)
            })
            .count();
        assert!(pending >= 2);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_pending_check_blocks_success_until_the_deadline() -> TestResult {
    common::bounded(Box::pin(async {
        let (_, _, reports) = finished_with("mixed", Duration::from_millis(300)).await?;
        let last = terminal(&reports)?;
        assert_eq!(
            last.ci.as_ref().map(|ci| ci.state),
            Some(CiState::Timeout as i32)
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn no_checks_at_the_deadline_end_timeout_without_a_url() -> TestResult {
    common::bounded(Box::pin(async {
        let wait = Duration::from_millis(300);
        let (none, empty, junk) = tokio::join!(
            finished_with("none", wait),
            finished_with("empty", wait),
            finished_with("junk", wait)
        );
        for (mode, run) in [("none", none), ("empty", empty), ("junk", junk)] {
            let (rig, _, reports) = run?;
            let last = terminal(&reports)?;
            assert_eq!(ci_of(last), Some((CiState::Timeout as i32, None)), "{mode}");
            assert!(polls(&rig) >= 2, "{mode}");
        }
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_without_a_pr_never_polls_checks() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_millis(100),
            Reply::Ok,
            Duration::from_secs(30),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, false), &rig.worktree, shutdown)
            .await?;
        assert_eq!(polls(&rig), 0);
        assert!(drain(&mut rx).iter().all(|r| r.ci.is_none()));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn the_lease_is_renewed_through_a_wait_longer_than_the_report_interval() -> TestResult {
    common::bounded(Box::pin(async {
        let (_, _, reports) = finished_with("pending", Duration::from_millis(1200)).await?;
        let renewals = reports
            .iter()
            .filter(|r| r.chunks.is_empty() && r.ci.is_none() && r.terminal_state.is_none())
            .count();
        assert!(renewals >= 5, "{renewals}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_lost_lease_during_the_wait_sends_no_terminal_report() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "pending")?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_secs(30),
            Reply::StaleInCi,
            Duration::from_secs(30),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(outcome, FinishOutcome::Lost);
        assert!(drain(&mut rx).iter().all(|r| r.terminal_state.is_none()));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_cancel_during_the_wait_reports_cancelled_with_no_ci_state() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "pending")?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_secs(30),
            Reply::CancelInCi,
            Duration::from_secs(30),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(outcome, FinishOutcome::Cancelled);
        let reports = drain(&mut rx);
        let last = terminal(&reports)?;
        assert_eq!(last.terminal_state, Some(JobState::Cancelled.into()));
        assert!(last.ci.is_none());
        assert_eq!(last.pr_url.as_deref(), Some(CI_PR));
        assert_eq!(last.branch.as_deref(), Some("swarm/job1"));
        Ok(())
    }))
    .await
}

const APP_TOKEN: &str = "ghs_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
const START_MS: u64 = 1_700_000_000_000;
const MINUTE_MS: u64 = 60_000;

#[derive(Debug)]
struct SteppedClock(AtomicU64);

impl fleetd::cred::Clock for SteppedClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct MintStub(AtomicUsize);

fn stub_credential(kind: &str, value: &str, expires_at_ms: Option<u64>) -> JobCredential {
    JobCredential {
        kind: kind.into(),
        shape: "static_secret".into(),
        value: value.into(),
        expires_at_ms,
        git_identity: expires_at_ms.map(|_| GitIdentity {
            name: "fleet-bot[bot]".into(),
            email: "123456+fleet-bot[bot]@users.noreply.github.com".into(),
        }),
    }
}

#[tonic::async_trait]
impl FleetWorker for MintStub {
    async fn claim_job(
        &self,
        _: tonic::Request<ClaimJobRequest>,
    ) -> Result<tonic::Response<ClaimJobReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_profile_blob(
        &self,
        _: tonic::Request<GetProfileBlobRequest>,
    ) -> Result<tonic::Response<GetProfileBlobReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_job_layers(
        &self,
        _: tonic::Request<fleet_proto::v1::GetJobLayersRequest>,
    ) -> Result<tonic::Response<fleet_proto::v1::GetJobLayersReply>, Status> {
        Ok(tonic::Response::new(
            fleet_proto::v1::GetJobLayersReply::default(),
        ))
    }

    async fn get_job_transcript(
        &self,
        _: tonic::Request<GetJobTranscriptRequest>,
    ) -> Result<tonic::Response<GetJobTranscriptReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_job_environment(
        &self,
        _: tonic::Request<fleet_proto::v1::GetJobEnvironmentRequest>,
    ) -> Result<tonic::Response<fleet_proto::v1::GetJobEnvironmentReply>, Status> {
        Err(Status::unimplemented("get_job_environment"))
    }

    async fn get_job_credentials(
        &self,
        _: tonic::Request<GetJobCredentialsRequest>,
    ) -> Result<tonic::Response<GetJobCredentialsReply>, Status> {
        if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
            return Err(Status::failed_precondition(PRECONDITION_APP_MINT_CAP));
        }
        Ok(tonic::Response::new(GetJobCredentialsReply {
            credentials: vec![stub_credential(
                "github_installation_token",
                APP_TOKEN,
                Some(START_MS + 30 * MINUTE_MS),
            )],
            hosts: Vec::new(),
        }))
    }

    async fn report_job(
        &self,
        _: tonic::Request<ReportJobRequest>,
    ) -> Result<tonic::Response<ReportJobReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn report_shell_log(
        &self,
        _: tonic::Request<fleet_proto::v1::ReportShellLogRequest>,
    ) -> Result<tonic::Response<fleet_proto::v1::ReportShellLogReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn report_timing(
        &self,
        _: tonic::Request<fleet_proto::v1::ReportTimingRequest>,
    ) -> Result<tonic::Response<fleet_proto::v1::ReportTimingReply>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

const FORGEJO_HOST: &str = "git.example.org";
const FORGEJO_REPO: &str = "https://git.example.org/o/x.git";
const FORGEJO_PAT: &str = "0123456789abcdef0123456789abcdef01234567";

struct HostStub(fleet_proto::v1::JobHostCredential);

fn forgejo_entry(host: &str) -> fleet_proto::v1::JobHostCredential {
    fleet_proto::v1::JobHostCredential {
        host: host.into(),
        host_kind: "forgejo".into(),
        allow_private: false,
        approved_ips: Vec::new(),
        credential: Some(JobCredential {
            kind: "forgejo_pat".into(),
            shape: "static_secret".into(),
            value: FORGEJO_PAT.into(),
            expires_at_ms: None,
            git_identity: None,
        }),
    }
}

async fn forgejo_agent(
    rig: &Rig,
    host: &str,
) -> Result<
    (AgentRunner<Fake>, mpsc::UnboundedReceiver<ReportJobRequest>),
    Box<dyn std::error::Error>,
> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetWorkerServer::new(HostStub(forgejo_entry(host))))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    let book = Arc::new(CredentialBook::new(CredentialClient::new(
        fleetd::poller::channel(&url)?,
        "cred-test-token-0123456789",
    )?));
    book.fetch("job1", 1, "boxa").await?;
    let (agent, rx) = agent_with_policy(
        rig,
        PathBuf::from(env!("CARGO_BIN_EXE_fleetd")),
        RepoPolicy::new(["github.com"]),
    );
    Ok((agent.with_credentials(book), rx))
}

#[tonic::async_trait]
impl FleetWorker for HostStub {
    async fn claim_job(
        &self,
        _: tonic::Request<ClaimJobRequest>,
    ) -> Result<tonic::Response<ClaimJobReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_profile_blob(
        &self,
        _: tonic::Request<GetProfileBlobRequest>,
    ) -> Result<tonic::Response<GetProfileBlobReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_job_layers(
        &self,
        _: tonic::Request<fleet_proto::v1::GetJobLayersRequest>,
    ) -> Result<tonic::Response<fleet_proto::v1::GetJobLayersReply>, Status> {
        Ok(tonic::Response::new(
            fleet_proto::v1::GetJobLayersReply::default(),
        ))
    }

    async fn get_job_transcript(
        &self,
        _: tonic::Request<GetJobTranscriptRequest>,
    ) -> Result<tonic::Response<GetJobTranscriptReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_job_environment(
        &self,
        _: tonic::Request<fleet_proto::v1::GetJobEnvironmentRequest>,
    ) -> Result<tonic::Response<fleet_proto::v1::GetJobEnvironmentReply>, Status> {
        Err(Status::unimplemented("get_job_environment"))
    }

    async fn get_job_credentials(
        &self,
        _: tonic::Request<GetJobCredentialsRequest>,
    ) -> Result<tonic::Response<GetJobCredentialsReply>, Status> {
        Ok(tonic::Response::new(GetJobCredentialsReply {
            credentials: Vec::new(),
            hosts: vec![self.0.clone()],
        }))
    }

    async fn report_job(
        &self,
        _: tonic::Request<ReportJobRequest>,
    ) -> Result<tonic::Response<ReportJobReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn report_shell_log(
        &self,
        _: tonic::Request<fleet_proto::v1::ReportShellLogRequest>,
    ) -> Result<tonic::Response<fleet_proto::v1::ReportShellLogReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn report_timing(
        &self,
        _: tonic::Request<fleet_proto::v1::ReportTimingRequest>,
    ) -> Result<tonic::Response<fleet_proto::v1::ReportTimingReply>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

#[tokio::test]
async fn a_token_refresh_refused_during_the_wait_fails_the_job_with_its_reason() -> TestResult {
    common::bounded(Box::pin(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetWorkerServer::new(MintStub(AtomicUsize::new(0))))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let clock = Arc::new(SteppedClock(AtomicU64::new(START_MS)));
        let book = Arc::new(
            CredentialBook::new(CredentialClient::new(
                fleetd::poller::channel(&url)?,
                "cred-test-token-0123456789",
            )?)
            .with_clock(clock.clone()),
        );
        book.fetch("job1", 1, "boxa").await?;
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "pending")?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_secs(30),
            Reply::Ok,
            Duration::from_secs(30),
        );
        let agent = agent.with_credentials(book);
        let watched = rig.dir.path().to_path_buf();
        tokio::spawn(async move {
            while !watched.join("checks.calls").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            clock.0.store(START_MS + 25 * MINUTE_MS, Ordering::SeqCst);
        });
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Failed {
                error: ERR_MINT_CAP
            }
        );
        let reports = drain(&mut rx);
        let last = terminal(&reports)?;
        assert_eq!(last.terminal_state, Some(JobState::Failed.into()));
        assert_eq!(last.error.as_deref(), Some(ERR_MINT_CAP));
        assert_ne!(
            last.error.as_deref(),
            Some("agent stopped by daemon shutdown")
        );
        assert_eq!(last.pr_url.as_deref(), Some(CI_PR));
        assert!(last.ci.is_none());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_shutdown_during_the_wait_fails_the_job_with_no_ci_state() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "pending")?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_secs(30),
            Reply::Ok,
            Duration::from_secs(30),
        );
        let (trigger, shutdown) = Shutdown::channel();
        let calls = rig.dir.path().join("checks.calls");
        let stop = tokio::spawn(async move {
            while !calls.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let _ = trigger.send(true);
        });
        let outcome = agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await;
        stop.await?;
        assert!(outcome.is_err());
        let reports = drain(&mut rx);
        let last = terminal(&reports)?;
        assert_eq!(last.terminal_state, Some(JobState::Failed.into()));
        assert!(last.ci.is_none());
        assert_eq!(last.pr_url.as_deref(), Some(CI_PR));
        assert_eq!(last.branch.as_deref(), Some("swarm/job1"));
        Ok(())
    }))
    .await
}

async fn finish_env(policy: RepoPolicy) -> Result<(String, String), Box<dyn std::error::Error>> {
    let rig = rig("ok").await?;
    commit(&rig)?;
    let (agent, _rx) = agent_with_policy(&rig, PathBuf::from(env!("CARGO_BIN_EXE_fleetd")), policy);
    let (_trigger, shutdown) = Shutdown::channel();
    agent
        .finish(&job(&rig, true), &rig.worktree, shutdown)
        .await?;
    let gh = std::fs::read_to_string(rig.dir.path().join("gh.env"))?;
    Ok((recorded(&rig, "push")?, gh))
}

#[tokio::test]
async fn gh_host_is_the_token_host_and_never_the_inherited_one() -> TestResult {
    common::bounded(Box::pin(async {
        let (_, gh) = finish_env(test_policy()).await?;
        assert!(gh.contains("GH_HOST=github.com\n"), "{gh}");
        assert!(!gh.contains("evil.invalid"), "{gh}");
        assert!(!gh.contains("GH_ENTERPRISE_TOKEN"), "{gh}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn an_enterprise_token_host_gets_the_enterprise_token_and_its_own_host() -> TestResult {
    common::bounded(Box::pin(async {
        let policy = RepoPolicy::new(["github.com", "ghe.example"])
            .with_token_host(Some("ghe.example".into()))
            .with_file_repos();
        let (push, gh) = finish_env(policy).await?;
        assert!(gh.contains("GH_HOST=ghe.example\n"), "{gh}");
        assert!(
            gh.contains("GH_ENTERPRISE_TOKEN=not-a-real-ent-value\n"),
            "{gh}"
        );
        assert!(!gh.contains("evil.invalid"), "{gh}");
        assert!(push.contains("GH_TOKEN=not-a-real-gh-value\n"), "{push}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn with_no_token_host_no_helper_holds_a_token_or_a_gh_host() -> TestResult {
    common::bounded(Box::pin(async {
        let policy = RepoPolicy::new(["ghe.example"]).with_file_repos();
        let (push, gh) = finish_env(policy).await?;
        for (name, env) in [("push", push), ("gh", gh)] {
            for key in ["GH_TOKEN", "GH_ENTERPRISE_TOKEN", "GH_HOST", "evil.invalid"] {
                assert!(!env.contains(key), "{name} {key}");
            }
        }
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn the_checks_command_runs_with_only_the_gh_credentials() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, _, _) = finished_with("pass", Duration::from_secs(30)).await?;
        let env = std::fs::read_to_string(rig.dir.path().join("checks.env"))?;
        assert!(keys(&env).contains("GH_TOKEN"));
        assert!(!env.contains("FLEET_TOKEN"));
        assert!(!env.contains("KEPT_VALUE"));
        assert!(!env.contains("GITHUB_TOKEN"));
        assert!(!env.contains("LD_PRELOAD"));
        Ok(())
    }))
    .await
}

async fn finished_in(
    rig: &Rig,
    deadline: Duration,
) -> Result<Vec<ReportJobRequest>, Box<dyn std::error::Error>> {
    let (agent, mut rx) = agent_waiting(rig, Duration::from_millis(100), Reply::Ok, deadline);
    let (_trigger, shutdown) = Shutdown::channel();
    agent
        .finish(&job(rig, true), &rig.worktree, shutdown)
        .await?;
    Ok(drain(&mut rx))
}

#[tokio::test]
async fn the_poll_wait_doubles_toward_its_cap() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "pending")?;
        std::fs::write(rig.dir.path().join("poll"), "30 1000")?;
        let reports = finished_in(&rig, Duration::from_millis(500)).await?;
        assert_eq!(
            terminal(&reports)?.ci.as_ref().map(|ci| ci.state),
            Some(CiState::Timeout as i32)
        );
        let n = polls(&rig);
        assert!((2..=9).contains(&n), "{n}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_gh_that_cannot_start_never_reads_as_success() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let wrapper = rig.dir.path().join("gh-wrap");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nif [ \"$1\" = pr ] && [ \"$2\" = checks ]; then\n  rm -f \"$0\"\n  echo '[{{\"bucket\":\"pending\",\"link\":\"\",\"name\":\"n\"}}]'\n  exit 8\nfi\nexec {} \"$@\"\n",
                gh().display()
            ),
        )?;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
        std::fs::write(rig.dir.path().join("ghbin"), wrapper.to_string_lossy().as_bytes())?;
        let reports = finished_in(&rig, Duration::from_millis(400)).await?;
        assert!(!wrapper.exists());
        assert_eq!(ci_of(terminal(&reports)?), Some((CiState::Timeout as i32, None)));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_failed_log_fetch_keeps_the_failure_and_drops_the_log() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "fail")?;
        std::fs::write(rig.dir.path().join("runfail"), "")?;
        let reports = finished_in(&rig, Duration::from_secs(30)).await?;
        let ci = terminal(&reports)?.ci.as_ref().ok_or("no ci")?;
        assert_eq!(ci.state, CiState::Failure as i32);
        assert_eq!(ci.failure_log, None);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn an_all_pass_answer_from_a_failing_gh_is_not_success() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, _, reports) = finished_with("passbad", Duration::from_millis(300)).await?;
        assert_eq!(
            ci_of(terminal(&reports)?),
            Some((CiState::Timeout as i32, None))
        );
        assert!(polls(&rig) >= 2);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_first_poll_that_lists_one_passing_check_never_reads_as_success() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, _, reports) = finished_with("partial", Duration::from_secs(30)).await?;
        assert_eq!(
            ci_of(terminal(&reports)?),
            Some((CiState::Failure as i32, Some(format!("{CI_LINK}42"))))
        );
        assert_eq!(polls(&rig), 2);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_non_ascii_pass_link_is_dropped_so_the_terminal_report_stays_valid() -> TestResult {
    common::bounded(Box::pin(async {
        let (_, _, reports) = finished_with("unipass", Duration::from_secs(30)).await?;
        assert_eq!(
            ci_of(terminal(&reports)?),
            Some((CiState::Success as i32, None))
        );
        assert!(
            reports
                .iter()
                .filter_map(|r| r.ci.as_ref())
                .all(|ci| ci.url.is_none())
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_non_ascii_link_never_becomes_the_deadline_url() -> TestResult {
    common::bounded(Box::pin(async {
        let (_, _, reports) = finished_with("unipend", Duration::from_millis(300)).await?;
        assert_eq!(
            ci_of(terminal(&reports)?),
            Some((CiState::Timeout as i32, None))
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_rejected_ci_field_is_dropped_and_the_terminal_report_resent_once() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "pass")?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_millis(100),
            Reply::RejectCi,
            Duration::from_secs(30),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let reports = drain(&mut rx);
        let ends: Vec<_> = reports
            .iter()
            .filter(|r| r.terminal_state.is_some())
            .collect();
        assert_eq!(ends.len(), 2);
        assert!(ends[0].ci.is_some());
        let resent = ends[1];
        assert!(resent.ci.is_none());
        assert_eq!(resent.terminal_state, Some(JobState::Succeeded.into()));
        assert_eq!(resent.pr_url.as_deref(), Some(CI_PR));
        assert_eq!(resent.branch.as_deref(), Some("swarm/job1"));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_terminal_report_without_a_ci_field_is_never_resent() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "pass")?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_millis(100),
            Reply::RejectTerminal,
            Duration::from_secs(30),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        agent
            .finish(&job(&rig, true), &rig.worktree, shutdown)
            .await?;
        let ends = drain(&mut rx)
            .iter()
            .filter(|r| r.terminal_state.is_some())
            .count();
        assert_eq!(ends, 2);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_huge_failed_log_yields_its_last_bytes() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        set_ci(&rig, "fail")?;
        std::fs::write(rig.dir.path().join("hugelog"), "")?;
        let reports = finished_in(&rig, Duration::from_secs(30)).await?;
        let log = terminal(&reports)?
            .ci
            .as_ref()
            .and_then(|ci| ci.failure_log.clone())
            .ok_or("no log")?;
        assert!(log.len() >= MAX_CI_LOG_BYTES - 1 && log.len() <= MAX_CI_LOG_BYTES);
        assert!(log.ends_with("\nTAIL-MARK"));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_checks_answer_cut_by_the_capture_limit_never_reads_as_success() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, _, reports) = finished_with("bigout", Duration::from_millis(400)).await?;
        assert_eq!(
            ci_of(terminal(&reports)?),
            Some((CiState::Timeout as i32, None))
        );
        assert!(polls(&rig) >= 2);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn passing_polls_must_be_consecutive() -> TestResult {
    common::bounded(Box::pin(async {
        let (rig, _, reports) = finished_with("alt", Duration::from_millis(600)).await?;
        assert_eq!(
            terminal(&reports)?.ci.as_ref().map(|ci| ci.state),
            Some(CiState::Timeout as i32)
        );
        assert!(polls(&rig) >= 4);
        Ok(())
    }))
    .await
}

async fn fix_rig() -> Result<Rig, Box<dyn std::error::Error>> {
    let mut rig = rig("ok").await?;
    git(&rig.origin, &["branch", "swarm/root1", "main"])?;
    let checkout = Workspace::new(rig.dir.path().join("work"))
        .with_policy(test_policy())
        .prepare("job1", &rig.origin.to_string_lossy(), "swarm/root1")
        .await?;
    rig.worktree = checkout.path;
    Ok(rig)
}

fn fix_job(rig: &Rig) -> Job {
    Job {
        parent_job_id: Some("root1".into()),
        ci_retry_attempt: 1,
        base_ref: "swarm/root1".into(),
        pr_url: Some(CI_PR.into()),
        open_pr: true,
        ..job(rig, true)
    }
}

fn origin_has(rig: &Rig, branch: &str) -> Result<bool, Box<dyn std::error::Error>> {
    Ok(!git(&rig.origin, &["branch", "--list", branch])?
        .trim()
        .is_empty())
}

#[tokio::test]
async fn a_fix_job_pushes_to_the_parent_branch_and_follows_the_existing_pull_request() -> TestResult
{
    common::bounded(Box::pin(async {
        let rig = fix_rig().await?;
        commit(&rig)?;
        let before = git(&rig.origin, &["rev-parse", "main"])?;
        let (agent, mut rx) = agent_waiting(
            &rig,
            Duration::from_millis(100),
            Reply::Ok,
            Duration::from_secs(30),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&fix_job(&rig), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/root1".into()),
                pr_url: Some(CI_PR.into()),
            }
        );
        assert!(!origin_has(&rig, "swarm/job1")?);
        let log = git(&rig.origin, &["log", "--format=%s", "swarm/root1"])?;
        assert_eq!(log.lines().collect::<Vec<_>>(), ["work", "seed"]);
        assert_eq!(git(&rig.origin, &["rev-parse", "main"])?, before);
        assert!(!rig.dir.path().join("gh.args").exists());
        let args = std::fs::read_to_string(rig.dir.path().join("checks.args"))?;
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            ["pr", "checks", CI_PR, "--json", "bucket,link"]
        );
        let reports = drain(&mut rx);
        let last = terminal(&reports)?;
        assert_eq!(last.branch.as_deref(), Some("swarm/root1"));
        assert_eq!(last.pr_url.as_deref(), Some(CI_PR));
        assert_eq!(
            last.ci.as_ref().map(|ci| ci.state),
            Some(CiState::Success as i32)
        );
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_fix_job_that_made_no_commit_pushes_nothing_and_has_no_ci() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = fix_rig().await?;
        let (agent, mut rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&fix_job(&rig), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: None,
                pr_url: None,
            }
        );
        assert!(!rig.dir.path().join("checks.args").exists());
        assert!(terminal(&drain(&mut rx))?.ci.is_none());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_fix_job_never_pushes_outside_the_swarm_namespace() -> TestResult {
    common::bounded(Box::pin(async {
        for target in ["main", "swarm/a/b", "swarm/", "swarm/../main", "-main"] {
            let rig = fix_rig().await?;
            commit(&rig)?;
            let before = git(&rig.origin, &["rev-parse", "main"])?;
            let (agent, _rx) = agent(&rig);
            let (_trigger, shutdown) = Shutdown::channel();
            let mut aimed = fix_job(&rig);
            aimed.base_ref = target.into();
            let outcome = agent.finish(&aimed, &rig.worktree, shutdown).await?;
            assert!(
                matches!(outcome, FinishOutcome::Failed { .. }),
                "{target}: {outcome:?}"
            );
            assert_eq!(git(&rig.origin, &["rev-parse", "main"])?, before);
            assert!(!origin_has(&rig, "swarm/job1")?);
        }
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_fix_job_never_rewrites_a_branch_that_moved_ahead() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = fix_rig().await?;
        commit(&rig)?;
        let seed = rig.dir.path().join("seed");
        std::fs::write(seed.join("c.txt"), "c")?;
        git(&seed, &["add", "."])?;
        git(&seed, &["commit", "--quiet", "-m", "someone else"])?;
        git(
            &seed,
            &[
                "push",
                "--quiet",
                &rig.origin.to_string_lossy(),
                "HEAD:refs/heads/swarm/root1",
            ],
        )?;
        let moved = git(&rig.origin, &["rev-parse", "swarm/root1"])?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let outcome = agent
            .finish(&fix_job(&rig), &rig.worktree, shutdown)
            .await?;
        assert_eq!(
            outcome,
            FinishOutcome::Failed {
                error: "git push failed"
            }
        );
        assert_eq!(git(&rig.origin, &["rev-parse", "swarm/root1"])?, moved);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_fix_job_with_a_bad_pull_request_url_pushes_and_skips_the_ci_watch() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = fix_rig().await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let (_trigger, shutdown) = Shutdown::channel();
        let mut odd = fix_job(&rig);
        odd.pr_url = Some("http://example.invalid/pr/7".into());
        let outcome = agent.finish(&odd, &rig.worktree, shutdown).await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/root1".into()),
                pr_url: None,
            }
        );
        assert!(!rig.dir.path().join("checks.args").exists());
        Ok(())
    }))
    .await
}

/// Checks executor that refuses every call; no brokered test reads checks.
#[derive(Clone)]
struct NoChecks;

impl GhExecutor for NoChecks {
    fn pr_create(
        &self,
        _: &fleetd::broker::PushTarget,
        _: &str,
        _: &str,
    ) -> impl Future<Output = Result<String, ExecError>> + Send {
        ready(Err(ExecError))
    }

    fn pr_checks(
        &self,
        _: &fleetd::broker::PushTarget,
        _: &str,
    ) -> impl Future<Output = Result<String, ExecError>> + Send {
        ready(Err(ExecError))
    }
}

type Brokered = Broker<PublishGit<Fake, Recording>, PublishGh<Fake, NoChecks, Recording>>;

const PR: &str = "https://example.invalid/pr/7";
const FORGE_PR: &str = "https://github.com/octo/widgets/pull/7";

#[derive(Clone)]
struct Recording(ForgeFake, Arc<Mutex<Vec<HttpRequest>>>);

impl Http for Recording {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, HttpError>> + Send {
        self.1
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.clone());
        self.0.send(request)
    }
}

impl Recording {
    fn posts(&self) -> Vec<HttpRequest> {
        self.1
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|r| r.method == Method::Post)
            .cloned()
            .collect()
    }
}

fn recording(case: Case) -> Result<Recording, Box<dyn std::error::Error>> {
    let fake = ForgeFake::new(Shape::GitHub);
    fake.arm(case)?;
    Ok(Recording(fake, Arc::new(Mutex::new(Vec::new()))))
}

fn job_forge(http: Recording) -> Result<JobForge<Recording>, Box<dyn std::error::Error>> {
    let host = HostName::normalise("github.com")?;
    let repo = RepoRef::new(host.clone(), "octo", "widgets")?;
    let forges = Forges::new(vec![HostPolicy::new(host, HostKind::Github, Vec::new())]);
    Ok(JobForge::new(
        forges,
        http,
        repo,
        "main",
        ForgeFake::TOKEN.to_owned(),
    ))
}
const FIXED_FAILURE: &str = r#"{"status":"denied","error":"failed","message":"operation failed"}"#;

fn brokered(
    rig: &Rig,
    spec: &Job,
    runner: &Arc<AgentRunner<Fake>>,
) -> Result<Brokered, Box<dyn std::error::Error>> {
    brokered_with(rig, spec, runner, recording(Case::CreatePrOk)?, true)
}

fn brokered_with(
    rig: &Rig,
    spec: &Job,
    runner: &Arc<AgentRunner<Fake>>,
    http: Recording,
    forge: bool,
) -> Result<Brokered, Box<dyn std::error::Error>> {
    let workspace = Workspace::new(rig.dir.path().join("work")).with_policy(test_policy());
    let git = PublishGit::new(
        Arc::clone(runner),
        spec.clone(),
        rig.worktree.clone(),
        MirrorGit::new(workspace, spec),
        if forge {
            Some(job_forge(http.clone())?)
        } else {
            None
        },
    );
    let gh = PublishGh::new(
        Arc::clone(runner),
        spec.clone(),
        NoChecks,
        if forge { Some(job_forge(http)?) } else { None },
    );
    let broker = Broker::new(
        AgentLauncher::Systemd,
        spec,
        git,
        gh,
        Redactor::new(["hunter2-hunter2"]),
    )?;
    Ok(broker.with_limits(Limits {
        push_interval: Duration::ZERO,
        ..Limits::default()
    }))
}

fn calls(rig: &Rig, name: &str) -> usize {
    [rig.dir.path().join("work"), rig.dir.path().to_path_buf()]
        .iter()
        .find_map(|dir| std::fs::read_to_string(dir.join(name)).ok())
        .map_or(0, |text| text.lines().count())
}

fn done(output: &str) -> Response {
    Response::Done {
        output: output.to_owned(),
    }
}

fn wire(reply: &Response) -> Result<String, Box<dyn std::error::Error>> {
    let text = serde_json::to_string(reply)?;
    for secret in [
        "not-a-real-gh-value",
        "hunter2-hunter2",
        "not-a-real-fleet-value",
    ] {
        assert!(!text.contains(secret), "{text}");
    }
    Ok(text)
}

fn tip(dir: &Path, name: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(git(dir, &["rev-parse", name])?.trim().to_owned())
}

fn reject_hook(rig: &Rig) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let hooks = rig.origin.join("hooks");
    std::fs::create_dir_all(&hooks)?;
    let hook = hooks.join("pre-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\necho 'denied hunter2-hunter2 not-a-real-gh-value' >&2\nexit 1\n",
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    Ok(hook)
}

async fn finish_ok(
    agent: &AgentRunner<Fake>,
    rig: &Rig,
    spec: &Job,
) -> Result<FinishOutcome, Box<dyn std::error::Error>> {
    let (_trigger, shutdown) = Shutdown::channel();
    Ok(agent.finish(spec, &rig.worktree, shutdown).await?)
}

#[tokio::test]
async fn a_broker_push_publishes_the_bound_branch_fast_forward_only() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let broker = brokered(&rig, &spec, &agent)?;
        assert_eq!(
            broker.handle(fleetd::broker::Request::Push {}).await,
            done("pushed")
        );
        assert_eq!(tip(&rig.origin, "swarm/job1")?, tip(&rig.worktree, "HEAD")?);
        let args = recorded_args(&rig, "push")?;
        assert_eq!(
            args.last().map(String::as_str),
            Some("refs/heads/swarm/job1:refs/heads/swarm/job1")
        );
        assert!(
            !args
                .iter()
                .any(|a| a.contains("force") || a.starts_with('+')),
            "{args:?}"
        );
        assert_eq!(calls(&rig, "push.calls"), 1);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_broker_push_runs_the_hardened_argv_and_env() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let broker = brokered(&rig, &spec, &agent)?;
        assert_eq!(
            broker.handle(fleetd::broker::Request::Push {}).await,
            done("pushed")
        );
        let args = recorded_args(&rig, "push")?;
        let expected: Vec<String> = [
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=",
            "-c",
            "http.followRedirects=false",
            "-c",
            "credential.helper=",
            "push",
            "--quiet",
            "--no-verify",
            "--",
            spec.repo.as_str(),
            "refs/heads/swarm/job1:refs/heads/swarm/job1",
        ]
        .iter()
        .map(|a| (*a).to_owned())
        .collect();
        assert_eq!(args, expected);
        let env = recorded(&rig, "push")?;
        assert!(env.contains("GIT_ALLOW_PROTOCOL=file:https\n"), "{env}");
        assert!(
            env.contains(&format!("GIT_ASKPASS={}\n", env!("CARGO_BIN_EXE_fleetd"))),
            "{env}"
        );
        assert!(env.contains("FLEETD_ASKPASS=1\n"), "{env}");
        assert!(env.contains("FLEETD_ASKPASS_HOST=github.com\n"), "{env}");
        Ok(())
    }))
    .await
}

fn recorded_args(rig: &Rig, sub: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(
        std::fs::read_to_string(rig.dir.path().join("work").join(format!("git-{sub}.args")))?
            .lines()
            .map(str::to_owned)
            .collect(),
    )
}

#[tokio::test]
async fn a_repeat_broker_push_and_a_push_after_finish_run_no_second_git_push() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let broker = brokered(&rig, &spec, &agent)?;
        let push = || broker.handle(fleetd::broker::Request::Push {});
        assert_eq!(push().await, done("pushed"));
        assert_eq!(push().await, done("already published"));
        assert_eq!(calls(&rig, "push.calls"), 1);

        let rig2 = self::rig("ok").await?;
        commit(&rig2)?;
        let (agent2, _rx2) = self::agent(&rig2);
        let agent2 = Arc::new(agent2);
        let spec2 = job(&rig2, false);
        let broker2 = brokered(&rig2, &spec2, &agent2)?;
        finish_ok(&agent2, &rig2, &spec2).await?;
        assert_eq!(
            broker2.handle(fleetd::broker::Request::Push {}).await,
            done("already published")
        );
        assert_eq!(calls(&rig2, "push.calls"), 1);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn finish_skips_the_head_the_broker_pushed_and_publishes_later_commits() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let broker = brokered(&rig, &spec, &agent)?;
        broker.handle(fleetd::broker::Request::Push {}).await;
        finish_ok(&agent, &rig, &spec).await?;
        assert_eq!(calls(&rig, "push.calls"), 1);

        let rig = self::rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = self::agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let broker = brokered(&rig, &spec, &agent)?;
        broker.handle(fleetd::broker::Request::Push {}).await;
        std::fs::write(rig.worktree.join("c.txt"), "c")?;
        git(&rig.worktree, &["add", "."])?;
        git(&rig.worktree, &["commit", "--quiet", "-m", "later"])?;
        let outcome = finish_ok(&agent, &rig, &spec).await?;
        assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
        assert_eq!(calls(&rig, "push.calls"), 2);
        assert_eq!(tip(&rig.origin, "swarm/job1")?, tip(&rig.worktree, "HEAD")?);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_concurrent_broker_push_and_finish_run_git_one_at_a_time() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        std::fs::write(rig.dir.path().join("work").join("hold"), "")?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let broker = brokered(&rig, &spec, &agent)?;
        let started = rig.dir.path().join("work").join("git-push.args");
        let release = rig.dir.path().join("work").join("release");
        let releaser = async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            std::fs::write(&release, "")
        };
        let (reply, finished, freed) = tokio::join!(
            broker.handle(fleetd::broker::Request::Push {}),
            finish_ok(&agent, &rig, &spec),
            releaser
        );
        freed?;
        assert_eq!(reply, done("pushed"));
        assert!(matches!(finished?, FinishOutcome::Succeeded { .. }));
        assert_eq!(calls(&rig, "push.calls"), 1);
        assert_eq!(tip(&rig.origin, "swarm/job1")?, tip(&rig.worktree, "HEAD")?);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_remote_that_refuses_the_push_gives_a_fixed_error_with_no_stderr() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        reject_hook(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let broker = brokered(&rig, &spec, &agent)?;
        let reply = broker.handle(fleetd::broker::Request::Push {}).await;
        assert_eq!(wire(&reply)?, FIXED_FAILURE);
        assert!(!pushed(&rig)?);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_non_fast_forward_push_is_refused_and_leaves_the_remote_branch() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let other = rig.dir.path().join("other");
        git(
            rig.dir.path(),
            &["clone", "--quiet", &rig.origin.to_string_lossy(), "other"],
        )?;
        std::fs::write(other.join("z.txt"), "z")?;
        git(&other, &["add", "."])?;
        git(&other, &["commit", "--quiet", "-m", "theirs"])?;
        git(
            &other,
            &["push", "--quiet", "origin", "HEAD:refs/heads/swarm/job1"],
        )?;
        let theirs = tip(&rig.origin, "swarm/job1")?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let broker = brokered(&rig, &spec, &agent)?;
        let reply = broker.handle(fleetd::broker::Request::Push {}).await;
        assert_eq!(wire(&reply)?, FIXED_FAILURE);
        assert_eq!(tip(&rig.origin, "swarm/job1")?, theirs);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn an_unreachable_remote_gives_the_fixed_error() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let broker = brokered(&rig, &spec, &agent)?;
        std::fs::rename(&rig.origin, rig.dir.path().join("gone.git"))?;
        let reply = broker.handle(fleetd::broker::Request::Push {}).await;
        assert_eq!(wire(&reply)?, FIXED_FAILURE);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_failed_broker_push_leaves_the_finish_step_to_publish() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let hook = reject_hook(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let broker = brokered(&rig, &spec, &agent)?;
        let reply = broker.handle(fleetd::broker::Request::Push {}).await;
        assert_eq!(wire(&reply)?, FIXED_FAILURE);
        std::fs::remove_file(hook)?;
        let outcome = finish_ok(&agent, &rig, &spec).await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/job1".into()),
                pr_url: Some(PR.into()),
            }
        );
        assert!(pushed(&rig)?);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn hostile_frames_never_reach_git_or_gh() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let broker = brokered(&rig, &spec, &agent)?;
        let long_title = format!(
            r#"{{"op":"pr_create","title":"{}","body":"b"}}"#,
            "t".repeat(MAX_TITLE_CHARS + 1)
        );
        let long_body = format!(
            r#"{{"op":"pr_create","title":"t","body":"{}"}}"#,
            "b".repeat(MAX_BODY_BYTES + 1)
        );
        for frame in [
            r#"{"op":"push","branch":"main"}"#.to_owned(),
            r#"{"op":"push","refspec":"+HEAD:refs/heads/main"}"#.to_owned(),
            r#"{"op":"push","force":true}"#.to_owned(),
            r#"{"op":"push","extra":"x"}"#.to_owned(),
            r#"{"op":"pr_create","title":"t","body":"b","base":"main"}"#.to_owned(),
            r#"["push"]"#.to_owned(),
            long_title,
            long_body,
        ] {
            let reply = broker.handle_frame(frame.as_bytes()).await;
            assert_eq!(
                reply,
                Response::Denied {
                    error: Denial::InvalidRequest,
                    message: Denial::InvalidRequest.message()
                }
            );
        }
        assert_eq!(calls(&rig, "push.calls"), 0);
        assert_eq!(calls(&rig, "create.calls"), 0);
        assert!(!pushed(&rig)?);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn pr_create_opens_once_and_a_repeat_returns_the_same_url() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let http = recording(Case::CreatePrOk)?;
        let broker = brokered_with(&rig, &spec, &agent, http.clone(), true)?;
        let create = |title: &str| fleetd::broker::Request::PrCreate {
            title: title.to_owned(),
            body: "agent body".to_owned(),
        };
        assert_eq!(
            wire(&broker.handle(create("first")).await)?,
            FIXED_FAILURE,
            "a branch that is not pushed gets no pull request"
        );
        assert_eq!(http.posts().len(), 0);
        assert_eq!(calls(&rig, "create.calls"), 0);
        broker.handle(fleetd::broker::Request::Push {}).await;
        let broker = brokered_with(&rig, &spec, &agent, http.clone(), true)?;
        assert_eq!(broker.handle(create("agent title")).await, done(FORGE_PR));
        assert_eq!(broker.handle(create("other title")).await, done(FORGE_PR));
        assert_eq!(calls(&rig, "create.calls"), 0);
        let posts = http.posts();
        assert_eq!(posts.len(), 1);
        let sent: serde_json::Value = serde_json::from_slice(&posts[0].body)?;
        assert_eq!(sent["title"], "agent title");
        assert_eq!(sent["body"], "agent body");
        assert_eq!(sent["head"], "swarm/job1");
        assert_eq!(sent["base"], "main");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn pr_create_returns_an_existing_open_pull_request_without_creating() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let http = recording(Case::CreatePrExists)?;
        let broker = brokered_with(&rig, &spec, &agent, http, true)?;
        broker.handle(fleetd::broker::Request::Push {}).await;
        let reply = broker
            .handle(fleetd::broker::Request::PrCreate {
                title: "t".into(),
                body: "b".into(),
            })
            .await;
        assert_eq!(reply, done(FORGE_PR));
        assert_eq!(calls(&rig, "create.calls"), 0);
        assert_eq!(calls(&rig, "list.calls"), 0);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn finish_reuses_the_pull_request_the_broker_opened() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let broker = brokered(&rig, &spec, &agent)?;
        broker.handle(fleetd::broker::Request::Push {}).await;
        broker
            .handle(fleetd::broker::Request::PrCreate {
                title: "t".into(),
                body: "b".into(),
            })
            .await;
        let outcome = finish_ok(&agent, &rig, &spec).await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/job1".into()),
                pr_url: Some(FORGE_PR.into()),
            }
        );
        assert_eq!(calls(&rig, "create.calls"), 0);
        assert_eq!(calls(&rig, "push.calls"), 1);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_failed_broker_pr_create_leaves_finish_to_find_or_open_the_pull_request() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let http = recording(Case::CreatePrRejected)?;
        let broker = brokered_with(&rig, &spec, &agent, http, true)?;
        broker.handle(fleetd::broker::Request::Push {}).await;
        let reply = broker
            .handle(fleetd::broker::Request::PrCreate {
                title: "t".into(),
                body: "b".into(),
            })
            .await;
        assert_eq!(wire(&reply)?, FIXED_FAILURE);
        std::fs::write(
            rig.dir.path().join("existing"),
            "https://example.invalid/pr/3\n",
        )?;
        let outcome = finish_ok(&agent, &rig, &spec).await?;
        assert_eq!(
            outcome,
            FinishOutcome::Succeeded {
                branch: Some("swarm/job1".into()),
                pr_url: Some("https://example.invalid/pr/3".into()),
            }
        );
        assert_eq!(calls(&rig, "create.calls"), 0);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_with_open_pr_off_gets_no_broker_pull_request() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let http = recording(Case::CreatePrOk)?;
        let broker = brokered_with(&rig, &spec, &agent, http.clone(), true)?;
        broker.handle(fleetd::broker::Request::Push {}).await;
        let reply = broker
            .handle(fleetd::broker::Request::PrCreate {
                title: "t".into(),
                body: "b".into(),
            })
            .await;
        assert_eq!(wire(&reply)?, FIXED_FAILURE);
        assert_eq!(http.posts().len(), 0);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_with_no_forge_gets_the_fixed_error_for_push_and_pr_create() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, true);
        let http = recording(Case::CreatePrOk)?;
        let broker = brokered_with(&rig, &spec, &agent, http.clone(), false)?;
        let push = broker.handle(fleetd::broker::Request::Push {}).await;
        assert_eq!(wire(&push)?, FIXED_FAILURE);
        let pr = broker
            .handle(fleetd::broker::Request::PrCreate {
                title: "t".into(),
                body: "b".into(),
            })
            .await;
        assert_eq!(wire(&pr)?, FIXED_FAILURE);
        assert_eq!(calls(&rig, "push.calls"), 0);
        assert_eq!(http.posts().len(), 0);
        Ok(())
    }))
    .await
}

mod timing_e2e {
    use std::future::{Future, pending};
    use std::io;
    use std::num::NonZeroU16;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::process::ExitStatus;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    use fleet_core::{PLACEHOLDER, Redactor};
    use fleet_proto::v1::{
        EnvironmentOnFail, EnvironmentScriptSpec, GetJobEnvironmentReply, ReportJobRequest,
        ReportTimingRequest,
    };
    use fleetd::bg_command::{BgConfig, LogFetch, PueueClient, PueueError};
    use fleetd::env_setup::{ERR_SETUP, EnvSetup, SetupLauncher, StepProc, StepRun};
    use fleetd::envd::{EnvDelivery, MountCheck, Owner, ReleasedEnvironment};
    use fleetd::now_ms;
    use fleetd::otel::{BearerToken, Limits, OtelReceiver, SOCKET_NAME};
    use fleetd::poller::{Shutdown, TimingOutcome, TimingReportError};
    use fleetd::runner::{
        AgentOutcome, AgentProc, AgentRunner, AgentSpec, DirectLauncher, FinishOutcome, Launched,
        Launcher, PueueBg, RunConfig, TelemetryCapture, TimingSink, TimingWiring,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    use tokio::sync::mpsc;

    use super::{
        Fake, Reply, Rig, TestResult, claude, common, gh, git_wrapper, job, rig, test_policy,
    };

    const TOKEN: &str = "0123456789abcdefTOKEN";
    const SECRET: &str = "hunter2-hunter2";

    type SinkFuture<'a> =
        Pin<Box<dyn Future<Output = Result<TimingOutcome, TimingReportError>> + Send + 'a>>;

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Store,
        Fail,
        Hang,
    }

    #[derive(Debug)]
    struct Capturing {
        mode: Mode,
        seen: Mutex<Vec<ReportTimingRequest>>,
    }

    impl std::fmt::Debug for Mode {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Mode")
        }
    }

    impl TimingSink for Capturing {
        fn send(&self, request: ReportTimingRequest) -> SinkFuture<'_> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request);
            let mode = self.mode;
            Box::pin(async move {
                match mode {
                    Mode::Store => Ok(TimingOutcome::Acked { attempts: 1 }),
                    Mode::Fail => Err(TimingReportError::EmptyJobId),
                    Mode::Hang => pending().await,
                }
            })
        }
    }

    fn civil(days: i64) -> (i64, i64, i64) {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        (year, month, day)
    }

    fn rfc3339(ms: u64) -> String {
        let ms = i64::try_from(ms).unwrap_or(0);
        let secs = ms / 1000;
        let (year, month, day) = civil(secs / 86_400);
        let rest = secs % 86_400;
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}000+00:00",
            rest / 3600,
            rest % 3600 / 60,
            rest % 60,
            ms % 1000
        )
    }

    struct PueueState {
        created: u64,
        calls: AtomicUsize,
    }

    #[derive(Clone)]
    struct Pueue(Arc<PueueState>);

    impl PueueClient for Pueue {
        fn status_json(&self) -> impl Future<Output = Result<String, PueueError>> + Send {
            let n = self.0.calls.fetch_add(1, Ordering::SeqCst);
            let start = rfc3339(self.0.created);
            let status = if n == 0 {
                String::new()
            } else {
                format!(
                    r#""1":{{"id":1,"created_at":"{start}","original_command":"make {SECRET}","command":"make {SECRET}","path":"/w","envs":{{}},"group":"default","dependencies":[],"priority":0,"label":null,"status":{{"Running":{{"enqueued_at":"{start}","start":"{start}"}}}}}}"#
                )
            };
            std::future::ready(Ok(format!(r#"{{"tasks":{{{status}}},"groups":{{}}}}"#)))
        }

        fn log(
            &self,
            _id: u64,
            max_bytes: usize,
        ) -> impl Future<Output = Result<LogFetch, PueueError>> + Send {
            std::future::ready(Ok(LogFetch::checked(
                format!("compiling with {SECRET}\ndone\n").into_bytes(),
                max_bytes,
            )))
        }
    }

    struct Holding {
        inner: Box<dyn AgentProc>,
        _receiver: OtelReceiver,
    }

    impl AgentProc for Holding {
        fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
            self.inner.wait()
        }

        fn terminate(&mut self) {
            self.inner.terminate();
        }

        fn kill(&mut self) {
            self.inner.kill();
        }
    }

    #[derive(Debug)]
    struct Posting {
        dir: PathBuf,
        body: String,
    }

    async fn post(path: PathBuf, body: String) -> io::Result<()> {
        let raw = format!(
            "POST /v1/logs HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut stream = UnixStream::connect(path).await?;
        stream.write_all(raw.as_bytes()).await?;
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.map(|_| ())
    }

    impl Launcher for Posting {
        fn launch(&self, spec: AgentSpec) -> io::Result<Launched> {
            let mut launched = DirectLauncher.launch(spec)?;
            let token = BearerToken::new(TOKEN).map_err(io::Error::other)?;
            let limits = Limits {
                max_body: 1 << 20,
                max_connections: 4,
                queue: 8,
                request_timeout: Duration::from_secs(5),
            };
            let (receiver, bodies) =
                OtelReceiver::bind(&self.dir.join(SOCKET_NAME), token, None, limits)?;
            tokio::spawn(post(receiver.path().to_path_buf(), self.body.clone()));
            launched.telemetry = Some(TelemetryCapture {
                port: NonZeroU16::new(4318).ok_or_else(|| io::Error::other("port"))?,
                token: TOKEN.to_owned(),
                bodies,
            });
            launched.proc = Box::new(Holding {
                inner: launched.proc,
                _receiver: receiver,
            });
            Ok(launched)
        }
    }

    fn attr(key: &str, value: &str) -> serde_json::Value {
        serde_json::json!({"key": key, "value": {"stringValue": value}})
    }

    fn otlp() -> String {
        let api = serde_json::json!({"timeUnixNano": "1", "attributes": [
            attr("event.name", "claude_code.api_request"), attr("duration_ms", "300")]});
        let tool = serde_json::json!({"timeUnixNano": "2", "attributes": [
            attr("event.name", "claude_code.tool_result"), attr("tool_use_id", "toolu_1"),
            attr("tool_name", "Bash"), attr("duration_ms", "40"), attr("success", "true"),
            attr("command", &format!("echo {SECRET}"))]});
        serde_json::json!({"resourceLogs": [{"resource": {"attributes": []},
            "scopeLogs": [{"scope": {"name": "x"}, "logRecords": [api, tool]}]}]})
        .to_string()
    }

    type Rigged = (
        AgentRunner<Fake>,
        mpsc::UnboundedReceiver<ReportJobRequest>,
        Arc<Capturing>,
    );

    fn runner(rig: &Rig, mode: Mode) -> Rigged {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut config = RunConfig::new(claude(), false);
        config.ci_poll_initial = Duration::from_millis(20);
        config.ci_poll_cap = Duration::from_millis(50);
        config.repo_policy = test_policy();
        gh().clone_into(&mut config.gh_bin);
        git_wrapper().clone_into(&mut config.git_bin);
        config.askpass_bin = PathBuf::from(env!("CARGO_BIN_EXE_fleetd"));
        config.jobs_dir = Some(rig.dir.path().join("work"));
        config.base_env = vec![("HOME".into(), rig.dir.path().into())];
        config
            .base_env
            .extend(std::env::var_os("PATH").map(|path| ("PATH".into(), path)));
        let sink = Arc::new(Capturing {
            mode,
            seen: Mutex::new(Vec::new()),
        });
        let pueue = Pueue(Arc::new(PueueState {
            created: now_ms(),
            calls: AtomicUsize::new(0),
        }));
        let bg = BgConfig {
            interval: Duration::from_millis(20),
            deadline: Duration::from_secs(30),
            call_timeout: Duration::from_secs(1),
        };
        let wiring = TimingWiring::new(sink.clone())
            .with_bg(Arc::new(PueueBg::new(pueue, bg)))
            .with_flush(Duration::from_millis(300), Duration::from_secs(5))
            .with_send_timeout(Duration::from_millis(500));
        let launcher = Posting {
            dir: rig.dir.path().to_path_buf(),
            body: otlp(),
        };
        let runner = AgentRunner::new(config, Fake(tx, Reply::Ok), Redactor::new([SECRET]))
            .with_launcher(Arc::new(launcher))
            .with_timing(wiring);
        (runner, rx, sink)
    }

    async fn run_job(
        rig: &Rig,
        runner: &AgentRunner<Fake>,
    ) -> Result<FinishOutcome, Box<dyn std::error::Error>> {
        let (_trigger, shutdown) = Shutdown::channel();
        let mut job = job(rig, false);
        "x:slow".clone_into(&mut job.prompt);
        let ran = runner.run(&job, &rig.worktree, shutdown.clone()).await?;
        assert_eq!(ran, AgentOutcome::Succeeded);
        Ok(runner.finish(&job, &rig.worktree, shutdown).await?)
    }

    fn transcript(rx: &mut mpsc::UnboundedReceiver<ReportJobRequest>) -> String {
        let mut text = String::new();
        while let Ok(request) = rx.try_recv() {
            for chunk in &request.chunks {
                text.push_str(&chunk.text);
            }
        }
        text
    }

    #[tokio::test]
    async fn a_job_reports_parts_that_sum_to_wall_with_the_redacted_command_and_log() -> TestResult
    {
        common::bounded(Box::pin(async {
            let rig = rig("ok").await?;
            let (runner, mut rx, sink) = runner(&rig, Mode::Store);
            let outcome = run_job(&rig, &runner).await?;
            assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
            let request = {
                let seen = sink.seen.lock().unwrap_or_else(PoisonError::into_inner);
                assert_eq!(seen.len(), 1);
                seen[0].clone()
            };
            assert_eq!(request.job_id, "job1");
            assert_eq!(request.attempt, 1);
            assert_eq!(request.r#box, "boxa");
            let summary = request.summary.ok_or("summary")?;
            assert!(summary.wall_ms > 0);
            assert!(summary.shell_ms > 100, "{request:?}");
            assert_eq!(
                summary.api_wait_ms
                    + summary.tool_ms
                    + summary.shell_ms
                    + summary.idle_ms
                    + summary.overhead_ms,
                summary.wall_ms
            );
            assert!(request.spans.iter().all(|s| s.end_ms <= summary.wall_ms));
            let fg = request
                .shell_commands
                .iter()
                .find(|c| !c.background)
                .ok_or("foreground command")?;
            assert!(fg.command.contains(PLACEHOLDER), "{}", fg.command);
            assert!(!fg.command.contains(SECRET));
            let bg = request
                .shell_commands
                .iter()
                .find(|c| c.background)
                .ok_or("background command")?;
            assert!(bg.command.contains(PLACEHOLDER), "{}", bg.command);
            assert!(bg.log.contains(PLACEHOLDER), "{}", bg.log);
            assert!(!bg.log.contains(SECRET));
            assert!(bg.started_ms <= summary.wall_ms);
            assert!(bg.ended_ms.ok_or("ended")? < summary.wall_ms);
            assert!(bg.duration_ms > 100, "{}", bg.duration_ms);
            assert_eq!(bg.ended_by.as_deref(), Some("job_exit"));
            assert!(!transcript(&mut rx).contains("timing note"));
            Ok(())
        }))
        .await
    }

    #[derive(Debug)]
    struct SleepLauncher {
        run_for: Duration,
        pass: bool,
    }

    impl SetupLauncher for SleepLauncher {
        fn start(&self, _: &StepRun<'_>) -> io::Result<StepProc> {
            let run_for = self.run_for;
            let pass = self.pass;
            Ok(StepProc {
                output: Box::pin(tokio::io::empty()),
                exit: Box::pin(async move {
                    tokio::time::sleep(run_for).await;
                    Ok(pass)
                }),
                kill: Box::new(|| {}),
            })
        }
    }

    #[derive(Debug)]
    struct Tmpfs;

    impl MountCheck for Tmpfs {
        fn is_tmpfs(&self, _: std::os::fd::BorrowedFd<'_>) -> io::Result<bool> {
            Ok(true)
        }
    }

    fn with_setup_step(
        rig: &Rig,
        runner: AgentRunner<Fake>,
        launcher: SleepLauncher,
    ) -> Result<AgentRunner<Fake>, Box<dyn std::error::Error>> {
        with_setup_hooked(rig, runner, launcher, None)
    }

    fn with_setup_hooked(
        rig: &Rig,
        runner: AgentRunner<Fake>,
        launcher: SleepLauncher,
        egress: Option<fleetd::env_setup::EgressHook>,
    ) -> Result<AgentRunner<Fake>, Box<dyn std::error::Error>> {
        let root = rig.dir.path().join("setup-run");
        std::fs::create_dir(&root)?;
        let delivery = Arc::new(EnvDelivery::new(
            &root,
            Owner {
                uid: None,
                gid: None,
            },
            Arc::new(Tmpfs),
        )?);
        delivery.hold(
            "job1",
            ReleasedEnvironment::from_reply(GetJobEnvironmentReply {
                scripts: vec![EnvironmentScriptSpec {
                    name: "install-deps".to_owned(),
                    body: "#!/bin/sh\ntrue\n".to_owned(),
                    on_fail: EnvironmentOnFail::Abort.into(),
                    timeout_s: Some(30),
                }],
                ..GetJobEnvironmentReply::default()
            }),
        );
        let mut setup = EnvSetup::new(
            Arc::new(launcher),
            delivery,
            rig.dir.path().join("setup-work"),
        );
        if let Some(hook) = egress {
            setup = setup.with_egress(hook);
        }
        Ok(runner.with_setup(Arc::new(setup)))
    }

    #[tokio::test]
    async fn environment_setup_time_lands_in_overhead_and_the_parts_still_sum_to_wall() -> TestResult
    {
        common::bounded(Box::pin(async {
            let rig = rig("ok").await?;
            let (runner, _rx, sink) = runner(&rig, Mode::Store);
            let runner = with_setup_step(
                &rig,
                runner,
                SleepLauncher {
                    run_for: Duration::from_millis(700),
                    pass: true,
                },
            )?;
            let outcome = run_job(&rig, &runner).await?;
            assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
            let request = {
                let seen = sink.seen.lock().unwrap_or_else(PoisonError::into_inner);
                assert_eq!(seen.len(), 1);
                seen[0].clone()
            };
            let summary = request.summary.ok_or("summary")?;
            assert!(summary.overhead_ms >= 700, "{summary:?}");
            assert_eq!(
                summary.api_wait_ms
                    + summary.tool_ms
                    + summary.shell_ms
                    + summary.idle_ms
                    + summary.overhead_ms,
                summary.wall_ms
            );
            Ok(())
        }))
        .await
    }

    #[tokio::test]
    async fn a_failed_setup_step_fails_the_job_in_the_setup_phase_naming_the_step() -> TestResult {
        common::bounded(Box::pin(async {
            let rig = rig("ok").await?;
            let (runner, mut rx, _sink) = runner(&rig, Mode::Store);
            let runner = with_setup_step(
                &rig,
                runner,
                SleepLauncher {
                    run_for: Duration::from_millis(10),
                    pass: false,
                },
            )?;
            let (_trigger, shutdown) = Shutdown::channel();
            let mut job = job(&rig, false);
            "x:slow".clone_into(&mut job.prompt);
            let ran = runner.run(&job, &rig.worktree, shutdown).await?;
            assert!(matches!(ran, AgentOutcome::Failed { .. }), "{ran:?}");
            let mut terminal = None;
            let mut text = String::new();
            while let Ok(request) = rx.try_recv() {
                for event in &request.events {
                    text.push_str(event.detail.as_deref().unwrap_or_default());
                }
                if request.terminal_state.is_some() {
                    terminal = Some(request);
                }
            }
            let terminal = terminal.ok_or("terminal report")?;
            assert_eq!(terminal.phase, "SETUP");
            assert_eq!(terminal.error.as_deref(), Some(ERR_SETUP));
            assert!(text.contains("install-deps"), "{text}");
            Ok(())
        }))
        .await
    }

    #[tokio::test]
    async fn the_model_hosts_are_the_last_host_set_after_setup_on_success_and_failure() -> TestResult
    {
        for pass in [true, false] {
            common::bounded(Box::pin(async move {
                let rig = rig("ok").await?;
                let (runner, _rx, _sink) = runner(&rig, Mode::Store);
                let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
                let end = fleetd::runner::JobEnd::new().on_hosts({
                    let calls = Arc::clone(&calls);
                    move |_, hosts| {
                        calls
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(hosts.iter().map(|h| (*h).to_owned()).collect());
                    }
                });
                let hook: fleetd::env_setup::EgressHook = {
                    let end = end.clone();
                    Arc::new(move |job_id, _| end.set_hosts(job_id, &["declared.example"]))
                };
                let runner = with_setup_hooked(
                    &rig,
                    runner.with_job_end(end),
                    SleepLauncher {
                        run_for: Duration::from_millis(10),
                        pass,
                    },
                    Some(hook),
                )?;
                let (_trigger, shutdown) = Shutdown::channel();
                let job = job(&rig, false);
                let _ = runner.run(&job, &rig.worktree, shutdown).await?;
                let model = vec!["api.anthropic.com".to_owned()];
                let declared = vec!["declared.example".to_owned()];
                assert_eq!(
                    *calls.lock().unwrap_or_else(PoisonError::into_inner),
                    [model.clone(), declared, model],
                    "pass={pass}"
                );
                Ok(())
            }))
            .await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_failing_sink_leaves_the_job_succeeded_and_records_a_note() -> TestResult {
        common::bounded(Box::pin(async {
            let rig = rig("ok").await?;
            let (runner, mut rx, sink) = runner(&rig, Mode::Fail);
            let outcome = run_job(&rig, &runner).await?;
            assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
            assert_eq!(
                sink.seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len(),
                1
            );
            assert!(transcript(&mut rx).contains("timing note: "));
            Ok(())
        }))
        .await
    }

    #[tokio::test]
    async fn a_hanging_sink_is_cut_at_the_send_timeout_and_the_job_still_succeeds() -> TestResult {
        common::bounded(Box::pin(async {
            let rig = rig("ok").await?;
            let (runner, mut rx, _sink) = runner(&rig, Mode::Hang);
            let outcome = run_job(&rig, &runner).await?;
            assert!(matches!(outcome, FinishOutcome::Succeeded { .. }));
            assert!(transcript(&mut rx).contains("timing note: "));
            Ok(())
        }))
        .await
    }
}

#[tokio::test]
async fn a_broker_fetch_refreshes_the_mirror_through_the_forge_and_fails_closed_without_one()
-> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent(&rig);
        let agent = Arc::new(agent);
        let spec = job(&rig, false);
        let without = brokered_with(&rig, &spec, &agent, recording(Case::CreatePrOk)?, false)?;
        let reply = without.handle(fleetd::broker::Request::Fetch {}).await;
        assert_eq!(wire(&reply)?, FIXED_FAILURE);
        let with = brokered(&rig, &spec, &agent)?;
        let reply = with.handle(fleetd::broker::Request::Fetch {}).await;
        assert_eq!(reply, done("fetched"));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_forgejo_job_pushes_to_its_host_with_that_hosts_token_only() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = forgejo_agent(&rig, FORGEJO_HOST).await?;
        let (_trigger, shutdown) = Shutdown::channel();
        let mut remote = job(&rig, false);
        FORGEJO_REPO.clone_into(&mut remote.repo);
        agent.finish(&remote, &rig.worktree, shutdown).await?;
        let push = recorded(&rig, "push")?;
        assert!(
            push.contains(&format!("FLEETD_ASKPASS_HOST={FORGEJO_HOST}\n")),
            "{push}"
        );
        assert!(
            push.contains(&format!("GH_TOKEN={FORGEJO_PAT}\n")),
            "{push}"
        );
        assert!(push.contains("GIT_ALLOW_PROTOCOL=https\n"), "{push}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_forgejo_job_never_pushes_to_another_host() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, mut rx) = forgejo_agent(&rig, FORGEJO_HOST).await?;
        for repo in [
            "https://github.com/o/x.git",
            "https://other.example.org/o/x.git",
            "https://git.example.org.evil.example/o/x.git",
            "https://git.example.org@evil.example/o/x.git",
            "https://git.example.org./o/x.git",
            "https://git.example.org:8443/o/x.git",
        ] {
            let (_trigger, shutdown) = Shutdown::channel();
            let mut bad = job(&rig, false);
            repo.clone_into(&mut bad.repo);
            let outcome = agent.finish(&bad, &rig.worktree, shutdown).await?;
            assert_eq!(
                outcome,
                FinishOutcome::Failed {
                    error: "git push failed"
                },
                "{repo}"
            );
            drain(&mut rx);
        }
        assert!(!rig.dir.path().join("work").join("git-push.env").exists());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_github_job_never_pushes_to_a_forgejo_host() -> TestResult {
    common::bounded(Box::pin(async {
        let rig = rig("ok").await?;
        commit(&rig)?;
        let (agent, _rx) = agent_with_policy(
            &rig,
            PathBuf::from(env!("CARGO_BIN_EXE_fleetd")),
            RepoPolicy::new(["github.com"]),
        );
        let (_trigger, shutdown) = Shutdown::channel();
        let mut remote = job(&rig, false);
        FORGEJO_REPO.clone_into(&mut remote.repo);
        let outcome = agent.finish(&remote, &rig.worktree, shutdown).await?;
        assert_eq!(
            outcome,
            FinishOutcome::Failed {
                error: "git push failed"
            }
        );
        assert!(!rig.dir.path().join("work").join("git-push.env").exists());
        Ok(())
    }))
    .await
}
