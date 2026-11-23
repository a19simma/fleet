//! The daemon claims a job from a fake `FleetWorker`, runs a fake agent in a real git repo
//! served over `file://`, and reports `SUCCEEDED` with a pull request url. Own test binary
//! because it spawns children and binds sockets.

use std::fmt::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_core::Profile;
use fleet_proto::v1::fleet_worker_server::{FleetWorker, FleetWorkerServer};
use fleet_proto::v1::{
    CiState, ClaimJobReply, ClaimJobRequest, GetProfileBlobReply, GetProfileBlobRequest, Job,
    JobState, ProfileRef, ReportJobReply, ReportJobRequest,
};
use fleetd::{Config, forward_hook, run_with_env};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

use crate::bounded as common;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TOKEN: &str = "daemon-test-token-0123456789";
const PR_URL: &str = "https://example.invalid/pr/9";

const AGENT: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo '2.0.0 (Claude Code)'; exit 0; }
case "$PWD" in */jobs/*) ;; *) exit 0 ;; esac
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"adding the file"}]}}'
echo fake-agent-output > hello.txt
git add hello.txt
git -c user.name=t -c user.email=t@example.invalid commit -q -m "add hello.txt"
"#;

const ARGV_AGENT: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo '2.0.0 (Claude Code)'; exit 0; }
case "$PWD" in */jobs/*) ;; *) exit 0 ;; esac
printf '%s\n' "$@" > hello.txt
git add hello.txt
git -c user.name=t -c user.email=t@example.invalid commit -q -m "add hello.txt"
"#;

const BLOCKING_AGENT: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo '2.0.0 (Claude Code)'; exit 0; }
case "$PWD" in */jobs/*) ;; *) exit 0 ;; esac
mkdir ../.finish-job1
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}'
exec tail -f /dev/null
"#;

const GH: &str = r#"#!/bin/sh
if [ "$1" = pr ] && [ "$2" = checks ]; then
  echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"build"}]'
  exit 0
fi
echo created
echo https://example.invalid/pr/9
"#;

struct Stub(Arc<Worker>);

struct Worker {
    job: Mutex<Option<Job>>,
    repeat: bool,
    claims: AtomicUsize,
    reports: mpsc::UnboundedSender<(String, ReportJobRequest)>,
    blob: Option<GetProfileBlobReply>,
    blob_requests: Mutex<Vec<(String, GetProfileBlobRequest)>>,
    credentials: Vec<fleet_proto::v1::JobCredential>,
}

struct Served {
    reference: ProfileRef,
    content: Vec<u8>,
    tools_granted: bool,
}

fn served(profile: &Profile, content: Vec<u8>) -> Served {
    Served {
        reference: ProfileRef {
            name: "p".into(),
            version: 1,
            hash: profile.hash().to_string(),
        },
        content,
        tools_granted: false,
    }
}

fn bearer(metadata: &tonic::metadata::MetadataMap) -> String {
    metadata
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

#[tonic::async_trait]
impl FleetWorker for Stub {
    async fn claim_job(
        &self,
        request: Request<ClaimJobRequest>,
    ) -> Result<Response<ClaimJobReply>, Status> {
        if bearer(request.metadata()) != format!("Bearer {TOKEN}") {
            return Err(Status::unauthenticated("bad token"));
        }
        self.0.claims.fetch_add(1, Ordering::SeqCst);
        let mut slot = self.0.job.lock().unwrap_or_else(PoisonError::into_inner);
        let job = if self.0.repeat {
            slot.clone()
        } else {
            slot.take()
        };
        drop(slot);
        let job = job.map(|mut job| {
            job.r#box = request.into_inner().r#box;
            job
        });
        Ok(Response::new(ClaimJobReply {
            lease_s: 60,
            next_in_s: if job.is_some() { 0 } else { 60 },
            job,
        }))
    }

    async fn get_profile_blob(
        &self,
        request: Request<GetProfileBlobRequest>,
    ) -> Result<Response<GetProfileBlobReply>, Status> {
        let auth = bearer(request.metadata());
        self.0
            .blob_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((auth, request.into_inner()));
        self.0
            .blob
            .clone()
            .map(Response::new)
            .ok_or_else(|| Status::unimplemented("unused"))
    }

    async fn get_job_layers(
        &self,
        _request: Request<fleet_proto::v1::GetJobLayersRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobLayersReply>, Status> {
        Ok(Response::new(fleet_proto::v1::GetJobLayersReply::default()))
    }

    async fn get_job_transcript(
        &self,
        _request: Request<fleet_proto::v1::GetJobTranscriptRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobTranscriptReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_job_environment(
        &self,
        _: Request<fleet_proto::v1::GetJobEnvironmentRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobEnvironmentReply>, Status> {
        Err(Status::unimplemented("get_job_environment"))
    }

    async fn get_job_credentials(
        &self,
        _request: Request<fleet_proto::v1::GetJobCredentialsRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobCredentialsReply>, Status> {
        Ok(Response::new(fleet_proto::v1::GetJobCredentialsReply {
            credentials: self.0.credentials.clone(),
            hosts: Vec::new(),
        }))
    }

    async fn report_job(
        &self,
        request: Request<ReportJobRequest>,
    ) -> Result<Response<ReportJobReply>, Status> {
        let auth = bearer(request.metadata());
        let _ = self.0.reports.send((auth, request.into_inner()));
        Ok(Response::new(ReportJobReply::default()))
    }

    async fn report_shell_log(
        &self,
        _: Request<fleet_proto::v1::ReportShellLogRequest>,
    ) -> Result<Response<fleet_proto::v1::ReportShellLogReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn report_timing(
        &self,
        _: Request<fleet_proto::v1::ReportTimingRequest>,
    ) -> Result<Response<fleet_proto::v1::ReportTimingReply>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

fn credential(kind: &str, value: &str) -> fleet_proto::v1::JobCredential {
    fleet_proto::v1::JobCredential {
        kind: kind.into(),
        shape: "static_secret".into(),
        value: value.into(),
        expires_at_ms: None,
        git_identity: None,
    }
}

fn pat_credentials() -> Vec<fleet_proto::v1::JobCredential> {
    vec![credential("github_pat", "holder-pat-0123456789abcdef")]
}

fn script(dir: &Path, name: &str, body: &str) -> Result<PathBuf, std::io::Error> {
    let path = dir.join(name);
    std::fs::write(&path, body)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    Ok(path)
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

struct Launched {
    inbox: mpsc::UnboundedReceiver<(String, ReportJobRequest)>,
    stop: oneshot::Sender<()>,
    daemon: tokio::task::JoinHandle<Result<(), fleetd::Error>>,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    origin: PathBuf,
    box_name: String,
    worker: Arc<Worker>,
}

async fn launch(dir: &TempDir, agent: &str) -> Result<Launched, Box<dyn std::error::Error>> {
    launch_with(dir, agent, None).await
}

async fn launch_with(
    dir: &TempDir,
    agent: &str,
    repo: Option<String>,
) -> Result<Launched, Box<dyn std::error::Error>> {
    launch_cfg(dir, agent, repo, "").await
}

async fn launch_cfg(
    dir: &TempDir,
    agent: &str,
    repo: Option<String>,
    extra: &str,
) -> Result<Launched, Box<dyn std::error::Error>> {
    launch_full(dir, agent, repo, extra, None).await
}

async fn launch_full(
    dir: &TempDir,
    agent: &str,
    repo: Option<String>,
    extra: &str,
    profile: Option<Served>,
) -> Result<Launched, Box<dyn std::error::Error>> {
    let forge = Forge {
        gh: GH,
        credentials: pat_credentials(),
        token_host: false,
    };
    launch_all(dir, agent, forge, repo, extra, profile).await
}

struct Forge<'a> {
    gh: &'a str,
    credentials: Vec<fleet_proto::v1::JobCredential>,
    token_host: bool,
}

/// Creates a bare `origin.git` holding one commit on `main` and an empty `bin` directory.
fn seed_origin(dir: &TempDir) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let origin = dir.path().join("origin.git");
    let seed = dir.path().join("seed");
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
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin)?;
    Ok((origin, bin))
}

async fn launch_all(
    dir: &TempDir,
    agent: &str,
    forge: Forge<'_>,
    repo: Option<String>,
    extra: &str,
    profile: Option<Served>,
) -> Result<Launched, Box<dyn std::error::Error>> {
    let Forge {
        gh: gh_script,
        credentials,
        token_host,
    } = forge;
    let (origin, bin) = seed_origin(dir)?;
    let claude = script(&bin, "claude", agent)?;
    let gh = script(&bin, "gh", gh_script)?;

    let (reports, inbox) = mpsc::unbounded_channel();
    let worker = Arc::new(Worker {
        job: Mutex::new(Some(Job {
            job_id: "job1".into(),
            prompt: "add hello.txt".into(),
            repo: repo
                .clone()
                .unwrap_or_else(|| format!("file://{}", origin.display())),
            base_ref: "main".into(),
            open_pr: true,
            attempt: 1,
            claude_login: "work".into(),
            profile: profile.as_ref().map(|served| served.reference.clone()),
            profile_tools_granted: profile.as_ref().is_some_and(|served| served.tools_granted),
            ..Job::default()
        })),
        reports,
        repeat: repo.is_some(),
        claims: AtomicUsize::new(0),
        blob: profile.map(|served| GetProfileBlobReply {
            profile: Some(served.reference),
            content: served.content,
            catalog: Vec::new(),
        }),
        blob_requests: Mutex::new(Vec::new()),
        credentials,
    });
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetWorkerServer::new(Stub(Arc::clone(&worker))))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );

    let box_name = format!("box-{}", 7);
    let file = format!(
        "http_port = 0\nsocket_path = {:?}\ndb_path = {:?}\njobs_dir = {:?}\nbox_name = {box_name:?}\nclaude_bin = {:?}\ngh_bin = {:?}\nsecrets_file = {:?}\n{extra}",
        dir.path().join("fleetd.sock").to_string_lossy(),
        dir.path().join("queue.db").to_string_lossy(),
        dir.path().join("jobs").to_string_lossy(),
        claude.to_string_lossy(),
        gh.to_string_lossy(),
        dir.path().join("secrets.env").to_string_lossy(),
    );
    std::fs::write(dir.path().join("secrets.env"), "")?;
    let logins = dir.path().join("logins");
    let work = logins.join("work");
    std::fs::create_dir_all(&work)?;
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o770))?;
    let owner = std::fs::metadata(&work)?;
    let logins_env = logins.to_string_lossy().into_owned();
    let mut config = Config::resolve(Some(&file), &|_| None)?;
    config.login.access = Some(fleetd::login::LoginAccess {
        uid: owner.uid(),
        gid: owner.gid(),
    });
    config.allow_file_repos = true;
    config.repo_hosts.clear();
    if token_host {
        config.repo_hosts.push("github.com".into());
    }
    let env = move |name: &str| match name {
        "FLEET_SERVER_URL" => Some(url.clone()),
        "FLEET_TOKEN" => Some(TOKEN.to_owned()),
        "FLEETD_LOGINS_DIR" => Some(logins_env.clone()),
        _ => None,
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let daemon = tokio::spawn(async move {
        run_with_env(config, &env, async {
            let _ = stopped.await;
        })
        .await
    });
    Ok(Launched {
        inbox,
        stop,
        daemon,
        server,
        origin,
        box_name,
        worker,
    })
}

#[tokio::test]
async fn the_daemon_runs_a_claimed_job_to_a_pushed_branch_and_a_pull_request() -> TestResult {
    common::bounded(Box::pin(async {
        let dir = TempDir::new()?;
        let Launched {
            mut inbox,
            stop,
            daemon,
            server,
            origin,
            box_name,
            ..
        } = launch(&dir, AGENT).await?;

        let terminal = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some((auth, report)) = inbox.recv().await {
                assert_eq!(auth, format!("Bearer {TOKEN}"));
                if report.terminal_state.is_some() {
                    return Some(report);
                }
            }
            None
        })
        .await?
        .ok_or("no terminal report")?;
        assert_eq!(terminal.job_id, "job1");
        assert_eq!(terminal.r#box, box_name);
        assert_eq!(terminal.attempt, 1);
        assert_eq!(terminal.terminal_state, Some(JobState::Succeeded.into()));
        assert_eq!(terminal.pr_url.as_deref(), Some(PR_URL));
        assert_eq!(
            terminal.ci.as_ref().map(|ci| ci.state),
            Some(CiState::Success.into())
        );
        assert_eq!(terminal.branch.as_deref(), Some("swarm/job1"));
        assert_eq!(
            git(&origin, &["show", "swarm/job1:hello.txt"])?.trim(),
            "fake-agent-output"
        );

        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(30), daemon).await???;
        server.abort();
        assert!(!dir.path().join("jobs").join("job1").exists());
        assert!(!dir.path().join("jobs").join(".finish-job1").exists());
        assert!(dir.path().join("jobs").join(".cache").is_dir());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn the_configured_caps_reach_the_agent_argv() -> TestResult {
    common::bounded(Box::pin(async {
        let dir = TempDir::new()?;
        let Launched {
            mut inbox,
            stop,
            daemon,
            server,
            origin,
            ..
        } = launch_cfg(
            &dir,
            ARGV_AGENT,
            None,
            "max_turns = 7\nmax_budget_usd = 1.5\n",
        )
        .await?;
        let terminal = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some((_, report)) = inbox.recv().await {
                if report.terminal_state.is_some() {
                    return Some(report);
                }
            }
            None
        })
        .await?
        .ok_or("no terminal report")?;
        assert_eq!(terminal.terminal_state, Some(JobState::Succeeded.into()));
        let argv = git(&origin, &["show", "swarm/job1:hello.txt"])?;
        assert!(argv.contains("--max-turns\n7\n--max-budget-usd\n1.5\n"));
        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(30), daemon).await???;
        server.abort();
        Ok(())
    }))
    .await
}

async fn terminal_of(
    inbox: &mut mpsc::UnboundedReceiver<(String, ReportJobRequest)>,
) -> Result<ReportJobRequest, Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some((_, report)) = inbox.recv().await {
            if report.terminal_state.is_some() {
                return Some(report);
            }
        }
        None
    })
    .await?
    .ok_or_else(|| "no terminal report".into())
}

#[tokio::test]
async fn a_profile_job_runs_with_the_fetched_profile_over_the_wire() -> TestResult {
    common::bounded(Box::pin(async {
        let dir = TempDir::new()?;
        let profile = Profile {
            prompt_prefix: Some("PRE ".into()),
            model: Some("opus".into()),
            max_turns: Some(3),
            ..Profile::default()
        };
        let Launched {
            mut inbox,
            stop,
            daemon,
            server,
            origin,
            box_name,
            worker,
        } = launch_full(
            &dir,
            ARGV_AGENT,
            None,
            "max_turns = 7\n",
            Some(served(&profile, profile.canonical_json())),
        )
        .await?;
        let terminal = terminal_of(&mut inbox).await?;
        assert_eq!(terminal.terminal_state, Some(JobState::Succeeded.into()));
        let argv = git(&origin, &["show", "swarm/job1:hello.txt"])?;
        assert!(argv.contains("PRE add hello.txt\n"), "{argv}");
        assert!(argv.contains("--model\nopus\n"), "{argv}");
        assert!(argv.contains("--permission-mode\ndontAsk\n"), "{argv}");
        assert!(argv.contains("--max-turns\n3\n"), "{argv}");
        let asked = worker
            .blob_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0, format!("Bearer {TOKEN}"));
        assert_eq!(asked[0].1.job_id, "job1");
        assert_eq!(asked[0].1.attempt, 1);
        assert_eq!(asked[0].1.r#box, box_name);
        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(30), daemon).await???;
        server.abort();
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_tampered_profile_blob_fails_the_job_and_the_agent_never_runs() -> TestResult {
    common::bounded(Box::pin(async {
        let dir = TempDir::new()?;
        let profile = Profile {
            model: Some("opus".into()),
            ..Profile::default()
        };
        let tampered = Profile {
            model: Some("haiku".into()),
            ..Profile::default()
        };
        let Launched {
            mut inbox,
            stop,
            daemon,
            server,
            origin,
            ..
        } = launch_full(
            &dir,
            AGENT,
            None,
            "",
            Some(served(&profile, tampered.canonical_json())),
        )
        .await?;
        let terminal = terminal_of(&mut inbox).await?;
        assert_eq!(terminal.terminal_state, Some(JobState::Failed.into()));
        assert_eq!(
            terminal.error.as_deref(),
            Some("profile invalid: profile hash does not match the job")
        );
        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(30), daemon).await???;
        server.abort();
        let branches = git(&origin, &["branch", "--list", "swarm/*"])?;
        assert_eq!(branches.trim(), "");
        Ok(())
    }))
    .await
}

async fn allowlisted_run(
    model: &str,
) -> Result<(bool, Option<String>), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let ran = dir.path().join("agent-ran");
    let agent = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '2.0.0 (Claude Code)'; exit 0; }}\ntouch '{}'\n",
        ran.display()
    );
    let profile = Profile {
        model: Some(model.into()),
        ..Profile::default()
    };
    let Launched {
        mut inbox,
        stop,
        daemon,
        server,
        ..
    } = launch_full(
        &dir,
        &agent,
        None,
        "model_allowlist = [\"opus\"]\n",
        Some(served(&profile, profile.canonical_json())),
    )
    .await?;
    let terminal = terminal_of(&mut inbox).await?;
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), daemon).await???;
    server.abort();
    Ok((ran.exists(), terminal.error))
}

#[tokio::test]
async fn a_model_outside_the_config_allowlist_spawns_no_agent() -> TestResult {
    common::bounded(Box::pin(async {
        let (ran, error) = allowlisted_run("haiku").await?;
        assert_eq!(
            error.as_deref(),
            Some("profile invalid: profile model is not in the box allowlist")
        );
        assert!(!ran);
        Ok(())
    }))
    .await
}

async fn tools_run(
    granted: bool,
) -> Result<(bool, Option<String>, bool, String), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let ran = dir.path().join("agent-ran");
    let agent = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '2.0.0 (Claude Code)'; exit 0; }}\ntouch '{}'\n",
        ran.display()
    );
    let profile = Profile {
        tools: vec![fleet_core::tools::ToolSpec::new("jq", "1.7.1")?],
        ..Profile::default()
    };
    let mut blob = served(&profile, profile.canonical_json());
    blob.tools_granted = granted;
    let Launched {
        mut inbox,
        stop,
        daemon,
        server,
        origin,
        ..
    } = launch_full(&dir, &agent, None, "", Some(blob)).await?;
    let terminal = terminal_of(&mut inbox).await?;
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), daemon).await???;
    server.abort();
    let branches = git(&origin, &["branch", "--list", "swarm/*"])?;
    let workdir = dir.path().join("jobs").join("job1").exists();
    Ok((ran.exists(), terminal.error, workdir, branches))
}

#[tokio::test]
async fn unstamped_profile_tools_spawn_no_agent_and_create_no_workdir() -> TestResult {
    common::bounded(Box::pin(async {
        let (ran, error, workdir, branches) = tools_run(false).await?;
        assert_eq!(error.as_deref(), Some(fleetd::floor::TOOLS_DENIED_REASON));
        assert!(!ran);
        assert!(!workdir);
        assert_eq!(branches.trim(), "");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn stamped_profile_tools_are_not_refused_by_the_stamp_check() -> TestResult {
    common::bounded(Box::pin(async {
        let (_, error, _, _) = tools_run(true).await?;
        assert_ne!(error.as_deref(), Some(fleetd::floor::TOOLS_DENIED_REASON));
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_model_on_the_config_allowlist_spawns_the_agent() -> TestResult {
    common::bounded(Box::pin(async {
        let (ran, error) = allowlisted_run("opus").await?;
        assert_ne!(
            error.as_deref(),
            Some("profile invalid: profile model is not in the box allowlist")
        );
        assert!(ran);
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_job_cut_short_by_shutdown_still_loses_its_worktree_and_scratch() -> TestResult {
    common::bounded(Box::pin(async {
        let dir = TempDir::new()?;
        let Launched {
            mut inbox,
            stop,
            daemon,
            server,
            ..
        } = launch(&dir, BLOCKING_AGENT).await?;

        tokio::time::timeout(Duration::from_secs(60), inbox.recv())
            .await?
            .ok_or("no report")?;
        let jobs = dir.path().join("jobs");
        assert!(jobs.join("job1").is_dir());
        assert!(jobs.join(".finish-job1").is_dir());

        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(30), daemon).await???;
        server.abort();
        assert!(!jobs.join("job1").exists());
        assert!(!jobs.join(".finish-job1").exists());
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_failed_prepare_backs_the_poller_off() -> TestResult {
    common::bounded(Box::pin(async {
        let dir = TempDir::new()?;
        let missing = format!("file://{}", dir.path().join("missing.git").display());
        let Launched {
            mut inbox,
            stop,
            daemon,
            server,
            worker,
            ..
        } = launch_with(&dir, AGENT, Some(missing)).await?;

        let failed = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some((_, report)) = inbox.recv().await {
                if report.terminal_state.is_some() {
                    return Some(report);
                }
            }
            None
        })
        .await?
        .ok_or("no terminal report")?;
        assert_eq!(failed.terminal_state, Some(JobState::Failed.into()));
        assert_eq!(
            failed.error.as_deref(),
            Some("workspace could not be prepared")
        );

        tokio::time::sleep(Duration::from_secs(2)).await;
        let claims = worker.claims.load(Ordering::SeqCst);
        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(30), daemon).await???;
        server.abort();
        assert!(claims <= 8, "claims: {claims}");
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_tool_hook_posted_to_the_daemon_socket_reaches_the_running_jobs_telemetry() -> TestResult
{
    common::bounded(Box::pin(async {
        let dir = TempDir::new()?;
        let marker = dir.path().join("hook-delivered");
        let agent = format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 2.0.0; exit 0; }}\necho '{{\"type\":\"assistant\",\"message\":{{\"id\":\"m1\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"toolu_a\",\"name\":\"Bash\",\"input\":{{\"command\":\"false\"}}}}]}}}}'\nwhile [ ! -e {marker:?} ]; do sleep 0.05; done\necho '{{\"type\":\"user\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_a\",\"content\":\"x\"}}]}}}}'\n"
        );
        let Launched {
            mut inbox,
            stop,
            daemon,
            server,
            ..
        } = launch(&dir, &agent).await?;

        tokio::time::timeout(Duration::from_secs(60), async {
            while let Some((_, report)) = inbox.recv().await {
                if report.chunks.iter().any(|chunk| chunk.text.contains("tool_use")) {
                    return Some(());
                }
            }
            None
        })
        .await?
        .ok_or("agent never started")?;

        let file = format!(
            "http_port = 1\nsocket_path = {:?}\n",
            dir.path().join("fleetd.sock").to_string_lossy()
        );
        let config = Config::resolve(Some(&file), &|_| None)?;
        let payload = serde_json::json!({
            "tool_name": "Bash", "tool_use_id": "toolu_a", "duration_ms": 321,
            "error": "Exit code 2\nboom", "is_interrupt": false
        })
        .to_string();
        forward_hook(&config, "PostToolUseFailure", payload.as_bytes(), Some("job1")).await?;
        std::fs::write(&marker, "")?;

        let mut events = Vec::new();
        let terminal = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some((_, report)) = inbox.recv().await {
                events.extend(report.events.clone());
                if report.terminal_state.is_some() {
                    return Some(report);
                }
            }
            None
        })
        .await?
        .ok_or("no terminal report")?;
        let event = events.first().ok_or("no event")?;
        assert_eq!(event.tool_use_id.as_deref(), Some("toolu_a"));
        assert_eq!(event.exit_code, Some(2));
        assert_eq!(event.dur_ms, Some(321));
        let summary = terminal.summary.ok_or("no summary")?;
        assert_eq!(summary.bash_nonzero, Some(1));
        assert!(!summary.missing.contains(&"exit_codes".to_owned()));

        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(30), daemon).await???;
        server.abort();
        Ok(())
    }))
    .await
}

const APP_TOKEN: &str = "ghs_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
const PAT_TOKEN: &str = "holder-pat-0123456789abcdef";
const BOT_NAME: &str = "fleet-bot[bot]";
const BOT_EMAIL: &str = "123456+fleet-bot[bot]@users.noreply.github.com";

const FORGE_AGENT: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo '2.0.0 (Claude Code)'; exit 0; }
case "$PWD" in */jobs/*) ;; *) exit 0 ;; esac
env > @ENV@
printf '%s\n' "$@" > @ARGV@
echo fake-agent-output > hello.txt
git add hello.txt
git commit -q -m "add hello.txt"
"#;

const FORGE_GH: &str = r#"#!/bin/sh
if [ "$1" = pr ] && [ "$2" = checks ]; then
  echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"build"}]'
  exit 0
fi
if [ "$1" = pr ] && [ "$2" = create ]; then
  curl -s -X POST -H "Authorization: Bearer $GH_TOKEN" -d '{"title":"t"}' "http://127.0.0.1:@PORT@/repos/e2e/repo/pulls" | sed -n 's/.*"html_url":"\([^"]*\)".*/\1/p'
  exit 0
fi
echo created
echo https://example.invalid/pr/9
"#;

type Seen = Arc<Mutex<Vec<(String, String)>>>;

fn fake_rest() -> Result<(u16, Seen), Box<dyn std::error::Error>> {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let seen: Seen = Arc::default();
    let sink = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut raw = Vec::new();
            let mut buf = [0_u8; 1024];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(buf.get(..n).unwrap_or_default());
                let text = String::from_utf8_lossy(&raw).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let want = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if body.len() >= want {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&raw).into_owned();
            let auth = text
                .lines()
                .find_map(|l| l.strip_prefix("Authorization: ").map(str::to_owned))
                .unwrap_or_default();
            let body = text
                .split_once("\r\n\r\n")
                .map(|(_, b)| b.to_owned())
                .unwrap_or_default();
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((auth, body));
            let reply = format!("{{\"html_url\":\"{PR_URL}\"}}");
            let _ = write!(
                stream,
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    Ok((port, seen))
}

struct ForgeRun {
    authors: String,
    committers: String,
    history: String,
    agent_env: String,
    agent_argv: String,
    reports: String,
    pr_url: Option<String>,
    rest: Vec<(String, String)>,
}

async fn forge_run(
    credentials: Vec<fleet_proto::v1::JobCredential>,
) -> Result<ForgeRun, Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let (port, seen) = fake_rest()?;
    let env_file = dir.path().join("agent.env");
    let argv_file = dir.path().join("agent.argv");
    let agent = FORGE_AGENT
        .replace("@ENV@", &env_file.to_string_lossy())
        .replace("@ARGV@", &argv_file.to_string_lossy());
    let gh = FORGE_GH.replace("@PORT@", &port.to_string());
    let Launched {
        mut inbox,
        stop,
        daemon,
        server,
        origin,
        ..
    } = launch_all(
        &dir,
        &agent,
        Forge {
            gh: &gh,
            credentials,
            token_host: true,
        },
        None,
        "",
        None,
    )
    .await?;
    let mut reports = String::new();
    let terminal = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some((_, report)) = inbox.recv().await {
            let _ = write!(reports, "{report:?}");
            if report.terminal_state.is_some() {
                return Some(report);
            }
        }
        None
    })
    .await?
    .ok_or("no terminal report")?;
    assert_eq!(
        terminal.terminal_state,
        Some(JobState::Succeeded.into()),
        "{terminal:?}"
    );
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), daemon).await???;
    server.abort();
    let log = |format: &str| {
        git(
            &origin,
            &["log", "-1", &format!("--format={format}"), "swarm/job1"],
        )
    };
    let history = format!(
        "{}{}{}",
        git(&origin, &["log", "--all", "-p", "--format=fuller"])?,
        git(&origin, &["config", "--list"])?,
        git(&origin, &["for-each-ref"])?,
    );
    let rest = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    Ok(ForgeRun {
        authors: log("%an|%ae")?.trim().to_owned(),
        committers: log("%cn|%ce")?.trim().to_owned(),
        history,
        agent_env: std::fs::read_to_string(&env_file)?,
        agent_argv: std::fs::read_to_string(&argv_file)?,
        reports,
        pr_url: terminal.pr_url,
        rest,
    })
}

#[tokio::test]
async fn an_app_job_commits_as_the_bot_and_the_token_reaches_only_the_forge_call() -> TestResult {
    common::bounded(Box::pin(async {
        let mut app = credential("github_installation_token", APP_TOKEN);
        app.expires_at_ms = Some(4_000_000_000_000);
        app.git_identity = Some(fleet_proto::v1::GitIdentity {
            name: BOT_NAME.into(),
            email: BOT_EMAIL.into(),
        });
        let run = forge_run(vec![app]).await?;
        let bot = format!("{BOT_NAME}|{BOT_EMAIL}");
        assert_eq!(run.authors, bot);
        assert_eq!(run.committers, bot);
        assert!(
            run.agent_env
                .contains(&format!("GIT_AUTHOR_NAME={BOT_NAME}\n")),
            "{}",
            run.agent_env
        );
        assert!(
            run.agent_env
                .contains(&format!("GIT_COMMITTER_EMAIL={BOT_EMAIL}\n"))
        );
        assert_eq!(run.pr_url.as_deref(), Some(PR_URL));
        assert_eq!(run.rest.len(), 1, "{:?}", run.rest);
        assert_eq!(run.rest[0].0, format!("Bearer {APP_TOKEN}"));
        for (place, text) in [
            ("repo", &run.history),
            ("agent env", &run.agent_env),
            ("agent argv", &run.agent_argv),
            ("reports", &run.reports),
        ] {
            assert!(!text.contains(APP_TOKEN), "{place}");
            assert!(!text.contains("ghs_"), "{place}");
        }
        Ok(())
    }))
    .await
}

#[tokio::test]
async fn a_pat_job_in_the_same_harness_keeps_the_fixed_identity() -> TestResult {
    common::bounded(Box::pin(async {
        let run = forge_run(pat_credentials()).await?;
        let fixed = format!(
            "{}|{}",
            fleetd::agent_config::JOB_NAME,
            fleetd::agent_config::JOB_EMAIL
        );
        assert_eq!(run.authors, fixed);
        assert_eq!(run.committers, fixed);
        assert!(!run.agent_env.contains(BOT_NAME));
        assert_eq!(run.pr_url.as_deref(), Some(PR_URL));
        assert_eq!(run.rest.len(), 1, "{:?}", run.rest);
        assert_eq!(run.rest[0].0, format!("Bearer {PAT_TOKEN}"));
        for (place, text) in [
            ("repo", &run.history),
            ("agent env", &run.agent_env),
            ("agent argv", &run.agent_argv),
            ("reports", &run.reports),
        ] {
            assert!(!text.contains(PAT_TOKEN), "{place}");
        }
        Ok(())
    }))
    .await
}
