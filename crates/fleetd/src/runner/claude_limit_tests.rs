//! Claude limit lines fed through the real agent stdout loop with an injected reader.

use std::future::Future;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::pin::Pin;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use fleet_core::Redactor;
use fleet_core::credential::CredentialKind;
use fleet_core::pool::{LimitReason, LimitSource, LimitStatus, Window};
use fleet_proto::v1::{
    GetJobLayersReply, GetJobLayersRequest, GetProfileBlobReply, GetProfileBlobRequest,
    JobErrorClass, ReportJobReply, ReportJobRequest,
};
use tonic::Status;

use super::{
    AgentOutcome, AgentProc, AgentRunner, Carry, ERR_CREDENTIAL_LIMIT, Job, Launched, Reporter,
    RunConfig, Shutdown, Stream,
};
use crate::limit::{Signal, unix_ms};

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

impl Seen {
    fn terminal(&self) -> Option<ReportJobRequest> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .rev()
            .find(|r| r.terminal_state.is_some())
            .cloned()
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

const REJECTED: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour","utilization":1},"uuid":"u","session_id":"s"}"#;

const RESULT_OK: &str =
    r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s"}"#;

fn config(jobs: &Path) -> RunConfig {
    let mut config = RunConfig::new("claude-fake", false);
    config.jobs_dir = Some(jobs.to_path_buf());
    config.flush_interval = Duration::from_millis(10);
    config.report_interval = Duration::from_millis(10);
    config
}

fn job(agent: &str) -> Job {
    Job {
        job_id: "job1".into(),
        prompt: "do it".into(),
        agent: agent.into(),
        ..Job::default()
    }
}

struct Ran {
    outcome: Option<AgentOutcome>,
    terminal: Option<ReportJobRequest>,
    held_blocks: bool,
    late_blocks: bool,
}

fn earlier_run() -> Signal {
    Signal {
        window: Window::SevenDay,
        status: LimitStatus::Warning,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        observed_at_ms: unix_ms(SystemTime::now()),
        source: LimitSource::CliEvent,
        reason: LimitReason::UsageLimit,
    }
}

async fn run(agent: &str, stdout: Vec<u8>, code: i32) -> Ran {
    run_after(agent, stdout, code, false).await
}

async fn run_after(agent: &str, stdout: Vec<u8>, code: i32, exited_before: bool) -> Ran {
    let dir = tempfile::tempdir();
    let Ok(dir) = dir else {
        return Ran {
            outcome: None,
            terminal: None,
            held_blocks: false,
            late_blocks: false,
        };
    };
    let seen = Seen::default();
    let runner = AgentRunner::new(config(dir.path()), seen.clone(), Redactor::default());
    let job = job(agent);
    let mut stream = Stream::new(
        &seen,
        &job,
        Duration::from_secs(5),
        Carry::default(),
        None,
        None,
    );
    stream.limits.bind(CredentialKind::ClaudeSubscriptionToken);
    if exited_before {
        stream.limits.observe(earlier_run());
        stream.limits.mark_exit();
    }
    let (_trigger, shutdown) = Shutdown::channel();
    let outcome = runner
        .run_stream(&job, dir.path(), shutdown, &mut stream, move |_spec| {
            Ok(Launched {
                stdout: Box::new(io::Cursor::new(stdout)),
                proc: Box::new(Exits(ExitStatus::from_raw(code << 8))),
                telemetry: None,
            })
        })
        .await
        .ok();
    let held_blocks = stream.limits.blocked();
    let now = unix_ms(SystemTime::now());
    let late = Signal {
        window: Window::SevenDay,
        status: LimitStatus::Exhausted,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        observed_at_ms: now,
        source: LimitSource::CliEvent,
        reason: LimitReason::UsageLimit,
    };
    let late_blocks = stream.limits.observe(late) && stream.limits.blocked();
    Ran {
        outcome,
        terminal: seen.terminal(),
        held_blocks,
        late_blocks,
    }
}

fn lines(lines: &[&str]) -> Vec<u8> {
    lines
        .iter()
        .flat_map(|l| format!("{l}\n").into_bytes())
        .collect()
}

#[tokio::test]
async fn a_rejected_event_on_claude_stdout_still_succeeds_an_exit_zero_run() {
    let ran = run("claude", lines(&[REJECTED, RESULT_OK]), 0).await;
    assert_eq!(ran.outcome, Some(AgentOutcome::Succeeded));
    assert!(ran.terminal.is_none());
    assert!(ran.held_blocks);
}

#[tokio::test]
async fn a_rejected_event_before_a_cap_result_fails_plain_and_keeps_the_limits() {
    for (subtype, error) in [
        ("error_max_turns", super::ERR_MAX_TURNS),
        ("error_max_budget_usd", super::ERR_BUDGET),
    ] {
        let capped = format!(
            r#"{{"type":"result","subtype":"{subtype}","is_error":true,"session_id":"s"}}"#
        );
        for code in [0, 1] {
            let ran = run("claude", lines(&[REJECTED, &capped]), code).await;
            assert_eq!(
                ran.outcome,
                Some(AgentOutcome::Failed {
                    exit_code: Some(code),
                    error,
                }),
                "{subtype} {code}"
            );
            let terminal = ran.terminal.unwrap_or_default();
            assert_eq!(terminal.error_class, None, "{subtype} {code}");
            assert_eq!(
                terminal.limits.first().map(|l| l.kind.as_str()),
                Some("claude_subscription_token"),
                "{subtype} {code}"
            );
        }
    }
}

#[tokio::test]
async fn a_401_or_403_result_on_a_failing_run_is_not_a_credential_limit() {
    for code in [401, 403] {
        let line = format!(
            r#"{{"type":"result","subtype":"success","is_error":true,"api_error_status":{code},"result":"API Error","session_id":"s"}}"#
        );
        let ran = run("claude", lines(&[&line]), 1).await;
        assert_eq!(
            ran.outcome,
            Some(AgentOutcome::Failed {
                exit_code: Some(1),
                error: super::ERR_EXIT,
            }),
            "{code}"
        );
        let terminal = ran.terminal.unwrap_or_default();
        assert_eq!(terminal.error_class, None, "{code}");
        assert_eq!(
            terminal.limits.first().map(|l| l.status),
            Some(fleet_proto::v1::LimitStatus::Disabled.into()),
            "{code}"
        );
    }
}

#[tokio::test]
async fn a_second_agent_run_on_a_carried_sink_can_still_block() {
    let ran = run_after("claude", lines(&[REJECTED]), 1, true).await;
    assert_eq!(
        ran.outcome,
        Some(AgentOutcome::Failed {
            exit_code: Some(1),
            error: ERR_CREDENTIAL_LIMIT,
        })
    );
    let terminal = ran.terminal.unwrap_or_default();
    assert_eq!(
        terminal.error_class,
        Some(JobErrorClass::CredentialLimit.into())
    );
    assert_eq!(terminal.limits.len(), 2);
}

#[tokio::test]
async fn the_limit_text_on_claude_stdout_fails_the_run_with_credential_limit() {
    let ran = run("", lines(&["You've hit your session limit"]), 1).await;
    assert_eq!(
        ran.outcome,
        Some(AgentOutcome::Failed {
            exit_code: Some(1),
            error: ERR_CREDENTIAL_LIMIT,
        })
    );
}

#[tokio::test]
async fn a_non_claude_agent_never_reads_claude_limit_lines() {
    for agent in ["codex", "kimi"] {
        let ran = run(agent, lines(&[REJECTED, "You've hit your limit"]), 0).await;
        assert_ne!(
            ran.outcome,
            Some(AgentOutcome::Failed {
                exit_code: Some(0),
                error: ERR_CREDENTIAL_LIMIT,
            }),
            "{agent}"
        );
    }
}

#[tokio::test]
async fn an_over_cap_or_hostile_line_on_stdout_drops_and_the_run_succeeds() {
    let over = format!(
        r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected"}},"pad":"{}"}}"#,
        "x".repeat(crate::limit::MAX_JSON_LINE_BYTES)
    );
    let dup =
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","status":"rejected"}}"#;
    let mut bytes = lines(&[&over, dup]);
    bytes.extend_from_slice(
        b"{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\xff\"}}\n",
    );
    bytes.extend_from_slice(RESULT_OK.as_bytes());
    let ran = run("claude", bytes, 0).await;
    assert_eq!(ran.outcome, Some(AgentOutcome::Succeeded));
}

#[tokio::test]
async fn an_observation_after_the_agent_exit_never_blocks() {
    let ran = run("claude", lines(&[RESULT_OK]), 0).await;
    assert_eq!(ran.outcome, Some(AgentOutcome::Succeeded));
    assert!(!ran.late_blocks);
}
