//! A 401 result on agent stdout, driven through the real stdout loop with scripted launches.

use std::future::Future;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::pin::Pin;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_core::{LoginName, Redactor};
use fleet_proto::v1::{
    GetJobLayersReply, GetJobLayersRequest, GetProfileBlobReply, GetProfileBlobRequest,
    ReportJobReply, ReportJobRequest,
};
use tonic::Status;

use super::{
    AgentOutcome, AgentProc, AgentRunner, Carry, ERR_BUDGET, Job, Launched, PHASE_AWAITING_REFRESH,
    Reporter, RunConfig, Shutdown, Stream,
};
use crate::auth_signal::{
    ERR_LOGIN_EXPIRED, ERR_REFRESH_LIMIT, ERR_REFRESH_UNAVAILABLE, ERR_TOKEN_EXPIRED, LoginRefresh,
    Refresh, RefreshFuture, TOKEN_FILE,
};
use crate::login::LoginAccess;

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<ReportJobRequest>>>);

impl Reporter for Seen {
    fn report(
        &self,
        request: ReportJobRequest,
    ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        std::future::ready(Ok(ReportJobReply::default()))
    }

    fn profile_blob(
        &self,
        _request: GetProfileBlobRequest,
    ) -> impl Future<Output = Result<GetProfileBlobReply, Status>> + Send {
        std::future::ready(Ok(GetProfileBlobReply::default()))
    }

    fn job_layers(
        &self,
        _request: GetJobLayersRequest,
    ) -> impl Future<Output = Result<GetJobLayersReply, Status>> + Send {
        std::future::ready(Ok(GetJobLayersReply::default()))
    }
}

#[derive(Debug)]
struct Exits(ExitStatus);

impl AgentProc for Exits {
    fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
        Box::pin(std::future::ready(Ok(self.0)))
    }

    fn terminate(&mut self) {}

    fn kill(&mut self) {}
}

#[derive(Debug)]
struct Scripted {
    outcome: Refresh,
    ensure_outcome: Refresh,
    calls: AtomicU32,
    ensures: AtomicU32,
}

impl LoginRefresh for Scripted {
    fn refresh<'a>(&'a self, _name: &'a LoginName, _dir: &'a Path) -> RefreshFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(self.outcome))
    }

    fn ensure<'a>(&'a self, _name: &'a LoginName, _dir: &'a Path) -> RefreshFuture<'a> {
        self.ensures.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(self.ensure_outcome))
    }
}

const INIT_A: &str = r#"{"type":"system","subtype":"init","session_id":"sess-a"}"#;
const R401: &str = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":401,"result":"API Error: 401","total_cost_usd":0.5,"num_turns":3,"session_id":"sess-a"}"#;
const R_OK: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"sess-a"}"#;

fn run_lines(lines: &[&str]) -> Vec<u8> {
    lines
        .iter()
        .flat_map(|line| format!("{line}\n").into_bytes())
        .collect()
}

struct Ran {
    outcome: Option<AgentOutcome>,
    argvs: Vec<Vec<String>>,
    refreshes: u32,
    ensures: u32,
    reports: Vec<ReportJobRequest>,
}

async fn run(
    attempts: Vec<(Vec<u8>, i32)>,
    outcome: Refresh,
    token_login: bool,
) -> Result<Ran, Box<dyn std::error::Error>> {
    run_with(attempts, Refresh::Refreshed, outcome, token_login).await
}

async fn run_with(
    attempts: Vec<(Vec<u8>, i32)>,
    ensure_outcome: Refresh,
    outcome: Refresh,
    token_login: bool,
) -> Result<Ran, Box<dyn std::error::Error>> {
    let jobs = tempfile::tempdir()?;
    let logins = tempfile::tempdir()?;
    let login = logins.path().join("work");
    std::fs::create_dir(&login)?;
    std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o770))?;
    if token_login {
        std::fs::write(login.join(TOKEN_FILE), "x")?;
    }
    let meta = std::fs::metadata(logins.path())?;
    let mut config = RunConfig::new("claude-fake", false);
    config.jobs_dir = Some(jobs.path().to_path_buf());
    config.flush_interval = Duration::from_millis(10);
    config.report_interval = Duration::from_millis(10);
    config.max_turns = 10;
    config.max_budget_usd = 2.0;
    config.logins_dir = Some(logins.path().to_path_buf());
    config.login_access = Some(LoginAccess {
        uid: std::os::unix::fs::MetadataExt::uid(&meta),
        gid: std::os::unix::fs::MetadataExt::gid(&meta),
    });
    let seen = Seen::default();
    let refresher = Arc::new(Scripted {
        outcome,
        ensure_outcome,
        calls: AtomicU32::new(0),
        ensures: AtomicU32::new(0),
    });
    let runner = AgentRunner::new(config, seen.clone(), Redactor::default())
        .with_login_refresh_opt(Some(refresher.clone()));
    let job = Job {
        job_id: "job1".into(),
        prompt: "do it".into(),
        agent: "claude".into(),
        claude_login: "work".into(),
        ..Job::default()
    };
    let mut stream = Stream::new(
        &seen,
        &job,
        Duration::from_secs(5),
        Carry::default(),
        None,
        None,
    );
    let argvs = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&argvs);
    let mut script = attempts.into_iter();
    let (_trigger, shutdown) = Shutdown::channel();
    let outcome = runner
        .run_stream(&job, jobs.path(), shutdown, &mut stream, move |spec| {
            let strings = spec
                .argv
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(strings);
            let (stdout, code) = script.next().unwrap_or_default();
            Ok(Launched {
                stdout: Box::new(io::Cursor::new(stdout)),
                proc: Box::new(Exits(ExitStatus::from_raw(code << 8))),
                telemetry: None,
            })
        })
        .await
        .ok();
    let reports = seen
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let argvs = argvs.lock().unwrap_or_else(PoisonError::into_inner).clone();
    Ok(Ran {
        outcome,
        argvs,
        refreshes: refresher.calls.load(Ordering::SeqCst),
        ensures: refresher.ensures.load(Ordering::SeqCst),
        reports,
    })
}

fn failed(error: &'static str) -> AgentOutcome {
    AgentOutcome::Failed {
        exit_code: Some(1),
        error,
    }
}

fn expired() -> (Vec<u8>, i32) {
    (run_lines(&[INIT_A, R401]), 1)
}

#[tokio::test]
async fn a_refreshed_login_relaunches_once_with_resume_and_shrunk_caps()
-> Result<(), Box<dyn std::error::Error>> {
    let attempts = vec![expired(), (run_lines(&[R_OK]), 0)];
    let ran = run(attempts, Refresh::Refreshed, false).await?;
    assert_eq!(ran.outcome, Some(AgentOutcome::Succeeded));
    assert_eq!(ran.refreshes, 1);
    assert_eq!(ran.ensures, 1);
    assert_eq!(ran.argvs.len(), 2);
    let second = ran.argvs.get(1).ok_or("no relaunch")?;
    let at = |flag: &str| second.iter().position(|arg| arg == flag);
    let value = |flag: &str| at(flag).and_then(|i| second.get(i + 1)).cloned();
    assert_eq!(value("--resume").as_deref(), Some("sess-a"));
    assert_eq!(value("--max-turns").as_deref(), Some("7"));
    assert_eq!(value("--max-budget-usd").as_deref(), Some("1.50"));
    assert!(
        ran.reports
            .iter()
            .any(|report| report.phase == PHASE_AWAITING_REFRESH)
    );
    assert!(
        ran.reports
            .iter()
            .all(|report| report.terminal_state.is_none())
    );
    Ok(())
}

#[tokio::test]
async fn a_setup_token_login_is_never_refreshed() -> Result<(), Box<dyn std::error::Error>> {
    let ran = run(vec![expired()], Refresh::Refreshed, true).await?;
    assert_eq!(ran.outcome, Some(failed(ERR_TOKEN_EXPIRED)));
    assert_eq!(ran.refreshes, 0);
    assert_eq!(ran.ensures, 0);
    assert_eq!(ran.argvs.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_third_expiry_is_refused_after_two_refreshes() -> Result<(), Box<dyn std::error::Error>> {
    let ran = run(
        vec![expired(), expired(), expired()],
        Refresh::Refreshed,
        false,
    )
    .await?;
    assert_eq!(ran.outcome, Some(failed(ERR_REFRESH_LIMIT)));
    assert_eq!(ran.refreshes, 2);
    assert_eq!(ran.argvs.len(), 3);
    Ok(())
}

#[tokio::test]
async fn a_login_that_dies_mid_job_fails_the_job_and_keeps_the_auth_failed_observation()
-> Result<(), Box<dyn std::error::Error>> {
    let ran = run(vec![expired()], Refresh::Dead, false).await?;
    assert_eq!(ran.outcome, Some(failed(ERR_LOGIN_EXPIRED)));
    assert_eq!(ran.ensures, 1);
    assert_eq!(ran.argvs.len(), 1);
    let terminal = ran
        .reports
        .iter()
        .rev()
        .find(|report| report.terminal_state.is_some())
        .ok_or("no terminal report")?;
    assert_eq!(terminal.error.as_deref(), Some(ERR_LOGIN_EXPIRED));
    assert_eq!(terminal.limits.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_login_the_auth_server_rejects_fails_the_job_before_the_launch()
-> Result<(), Box<dyn std::error::Error>> {
    let ran = run_with(vec![], Refresh::Dead, Refresh::Refreshed, false).await?;
    assert!(matches!(
        ran.outcome,
        Some(AgentOutcome::Failed {
            error: ERR_LOGIN_EXPIRED,
            ..
        })
    ));
    assert_eq!(ran.argvs.len(), 0);
    assert_eq!(ran.refreshes, 0);
    Ok(())
}

#[tokio::test]
async fn a_transient_failure_before_the_start_still_launches()
-> Result<(), Box<dyn std::error::Error>> {
    let attempts = vec![(run_lines(&[R_OK]), 0)];
    let ran = run_with(attempts, Refresh::Transient, Refresh::Refreshed, false).await?;
    assert_eq!(ran.outcome, Some(AgentOutcome::Succeeded));
    assert_eq!(ran.argvs.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_transient_refresh_after_a_401_is_tried_twice_and_fails_with_its_own_text()
-> Result<(), Box<dyn std::error::Error>> {
    let ran = run(vec![expired()], Refresh::Transient, false).await?;
    assert_eq!(ran.outcome, Some(failed(ERR_REFRESH_UNAVAILABLE)));
    assert_eq!(ran.refreshes, 2);
    assert_eq!(ran.argvs.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_refresh_that_leaves_no_budget_ends_on_the_budget_cap()
-> Result<(), Box<dyn std::error::Error>> {
    let spent = r#"{"type":"result","is_error":true,"api_error_status":401,"total_cost_usd":2.5,"num_turns":1}"#;
    let attempts = vec![(run_lines(&[INIT_A, spent]), 1)];
    let ran = run(attempts, Refresh::Refreshed, false).await?;
    assert_eq!(ran.outcome, Some(failed(ERR_BUDGET)));
    assert_eq!(ran.argvs.len(), 1);
    Ok(())
}
