//! Runs `fleet list` and `fleet watch` against in-process `FleetQuery` and `FleetJobs` stubs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with, run_with_trace};
use fleet_proto::v1::fleet_jobs_server::{FleetJobs, FleetJobsServer};
use fleet_proto::v1::fleet_query_server::{FleetQuery, FleetQueryServer};
use fleet_proto::v1::{
    BoxStatus, BoxView, CancelJobRequest, GetJobRequest, Job, JobState, ListFleetReply,
    ListFleetRequest, ListJobsReply, ListJobsRequest, ReadTranscriptReply, ReadTranscriptRequest,
    SubmitJobRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TOKEN: &str = "client-token-0123456789";

#[derive(Default, Clone)]
struct Stub {
    boxes: Vec<BoxView>,
    jobs: Vec<Job>,
    script: Arc<Mutex<Vec<Job>>>,
    polls: Arc<AtomicUsize>,
}

fn check(request: &Request<impl Sized>) -> Result<(), Status> {
    let expected = format!("Bearer {TOKEN}");
    match request.metadata().get("authorization") {
        Some(v) if v.as_bytes() == expected.as_bytes() => Ok(()),
        _ => Err(Status::unauthenticated("bad token")),
    }
}

#[tonic::async_trait]
impl FleetQuery for Stub {
    async fn list_fleet(
        &self,
        request: Request<ListFleetRequest>,
    ) -> Result<Response<ListFleetReply>, Status> {
        check(&request)?;
        Ok(Response::new(ListFleetReply {
            as_of_ms: 0,
            boxes: self.boxes.clone(),
        }))
    }
}

#[tonic::async_trait]
impl FleetJobs for Stub {
    async fn submit_job(&self, _: Request<SubmitJobRequest>) -> Result<Response<Job>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_job(&self, request: Request<GetJobRequest>) -> Result<Response<Job>, Status> {
        check(&request)?;
        let at = self.polls.fetch_add(1, Ordering::SeqCst);
        let script = self
            .script
            .lock()
            .map_err(|_| Status::internal("poisoned"))?;
        script
            .get(at.min(script.len().saturating_sub(1)))
            .cloned()
            .map(Response::new)
            .ok_or_else(|| Status::not_found("no such job"))
    }

    async fn list_jobs(
        &self,
        request: Request<ListJobsRequest>,
    ) -> Result<Response<ListJobsReply>, Status> {
        check(&request)?;
        Ok(Response::new(ListJobsReply {
            jobs: self.jobs.clone(),
        }))
    }

    async fn cancel_job(&self, _: Request<CancelJobRequest>) -> Result<Response<Job>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_stats(
        &self,
        _: Request<fleet_proto::v1::GetStatsRequest>,
    ) -> Result<Response<fleet_proto::v1::GetStatsReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn read_job_events(
        &self,
        _: Request<fleet_proto::v1::ReadJobEventsRequest>,
    ) -> Result<Response<fleet_proto::v1::ReadJobEventsReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn read_transcript(
        &self,
        _: Request<ReadTranscriptRequest>,
    ) -> Result<Response<ReadTranscriptReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    type StreamShellLogStream = tonic::codegen::BoxStream<fleet_proto::v1::StreamShellLogChunk>;

    async fn stream_shell_log(
        &self,
        _: Request<fleet_proto::v1::StreamShellLogRequest>,
    ) -> Result<Response<Self::StreamShellLogStream>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn list_jobs_page(
        &self,
        _: Request<fleet_proto::v1::ListJobsPageRequest>,
    ) -> Result<Response<fleet_proto::v1::ListJobsPageReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_job_pins(
        &self,
        _: Request<fleet_proto::v1::GetJobPinsRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobPinsReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_job_timing(
        &self,
        _: Request<fleet_proto::v1::GetJobTimingRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobTimingReply>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

async fn serve(stub: Stub) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetQueryServer::new(stub.clone()))
            .add_service(FleetJobsServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    Ok(url)
}

async fn cli(url: &str, args: &[&str]) -> (Result<(), CliError>, String) {
    let mut full = vec!["fleet", "--server", url];
    full.extend_from_slice(args);
    let Ok(parsed) = Cli::try_parse_from(full) else {
        return (Err(CliError::Usage("parse".into())), String::new());
    };
    let env: HashMap<String, String> =
        HashMap::from([("FLEET_CLIENT_TOKEN".to_owned(), TOKEN.to_owned())]);
    let mut out = Vec::new();
    let result = run_with(
        parsed,
        move |name| env.get(name).cloned(),
        false,
        &mut b"".as_slice(),
        &mut out,
    )
    .await;
    (result, String::from_utf8_lossy(&out).into_owned())
}

fn box_view(n: u32, status: BoxStatus, age: Option<u64>) -> BoxView {
    BoxView {
        r#box: format!("box-{n}"),
        status: status as i32,
        heartbeat_age_s: age,
        ..BoxView::default()
    }
}

fn job(id: &str, state: JobState, phase: &str, progress: &str) -> Job {
    Job {
        job_id: id.to_owned(),
        state: state as i32,
        phase: phase.to_owned(),
        progress: progress.to_owned(),
        ..Job::default()
    }
}

#[tokio::test]
async fn list_shows_box() -> TestResult {
    let n = 7;
    let stub = Stub {
        boxes: vec![box_view(n, BoxStatus::Live, Some(12))],
        ..Stub::default()
    };
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["list"]).await;
    res?;
    let name = format!("box-{n}");
    assert!(
        out.lines().any(|l| l == format!("{name}\tLIVE\t12s ago")),
        "{out}"
    );
    Ok(())
}

#[tokio::test]
async fn list_shows_box_never_seen_and_stale() -> TestResult {
    let stub = Stub {
        boxes: vec![
            box_view(1, BoxStatus::Stale, Some(90)),
            box_view(2, BoxStatus::Unknown, None),
        ],
        ..Stub::default()
    };
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["list"]).await;
    res?;
    assert!(out.contains("\tSTALE\t90s ago"), "{out}");
    assert!(out.contains("\tUNKNOWN\tnever"), "{out}");
    Ok(())
}

#[tokio::test]
async fn list_shows_recent_jobs_with_box_branch_and_pr() -> TestResult {
    let n = 3;
    let done = Job {
        r#box: format!("box-{n}"),
        branch: Some("swarm/j1".into()),
        pr_url: Some("https://example.com/pr/1".into()),
        ..job("j1", JobState::Succeeded, "done", "")
    };
    let queued = job("j2", JobState::Queued, "queued", "");
    let stub = Stub {
        jobs: vec![done, queued],
        ..Stub::default()
    };
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["list"]).await;
    res?;
    let name = format!("box-{n}");
    let expected = format!("j1\tSUCCEEDED\t{name}\tswarm/j1\thttps://example.com/pr/1");
    assert!(out.lines().any(|l| l == expected), "{out}");
    assert!(out.lines().any(|l| l == "j2\tQUEUED\t-\t-\t-"), "{out}");
    Ok(())
}

#[tokio::test]
async fn list_strips_control_characters_from_box_names() -> TestResult {
    let mut view = box_view(1, BoxStatus::Live, Some(1));
    view.r#box = "x\u{1b}[31mred".into();
    let stub = Stub {
        boxes: vec![view],
        ..Stub::default()
    };
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["list"]).await;
    res?;
    assert!(!out.contains('\u{1b}'), "{out:?}");
    Ok(())
}

fn scripted(jobs: Vec<Job>) -> Stub {
    Stub {
        script: Arc::new(Mutex::new(jobs)),
        ..Stub::default()
    }
}

#[tokio::test(start_paused = true)]
async fn watch_prints_each_change_once_and_exits_ok_on_success() -> TestResult {
    let stub = scripted(vec![
        job("j1", JobState::Queued, "queued", ""),
        job("j1", JobState::Running, "agent", "starting"),
        job("j1", JobState::Running, "agent", "starting"),
        job("j1", JobState::Running, "agent", "editing"),
        Job {
            pr_url: Some("https://example.com/pr/9".into()),
            ..job("j1", JobState::Succeeded, "done", "finished")
        },
    ]);
    let polls = stub.polls.clone();
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["watch", "j1"]).await;
    res?;
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        [
            "QUEUED\tqueued\t",
            "RUNNING\tagent\tstarting",
            "RUNNING\tagent\tediting",
            "SUCCEEDED\tdone\tfinished",
            "pr_url: https://example.com/pr/9",
            "error: -",
        ]
    );
    assert_eq!(polls.load(Ordering::SeqCst), 5);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn watch_cuts_a_long_progress_with_an_ellipsis_and_strips_hostile_characters() -> TestResult {
    let long = format!("{}\u{202E}", "x".repeat(300));
    let url = serve(scripted(vec![job(
        "j1",
        JobState::Succeeded,
        "done",
        &long,
    )]))
    .await?;
    let (res, out) = cli(&url, &["watch", "j1"]).await;
    res?;
    let first = out.lines().next().ok_or("no output")?;
    assert_eq!(
        first,
        format!("SUCCEEDED\tdone\t{}\u{2026}", "x".repeat(200))
    );
    assert!(!out.contains('\u{202E}'), "{out:?}");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn watch_exits_one_for_every_non_success_end() -> TestResult {
    for state in [JobState::Failed, JobState::Cancelled, JobState::Lost] {
        let url = serve(scripted(vec![
            job("j1", JobState::Running, "agent", ""),
            job("j1", state, "agent", ""),
        ]))
        .await?;
        let (res, out) = cli(&url, &["watch", "j1"]).await;
        let err = res.err().ok_or("expected failure")?;
        assert_eq!(err.exit_code(), 1, "{state:?}");
        assert!(matches!(err, CliError::JobEnded(_)), "{state:?}");
        assert!(out.contains("error: -"), "{out}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn watch_unknown_job_is_a_server_error() -> TestResult {
    let url = serve(scripted(Vec::new())).await?;
    let (res, _) = cli(&url, &["watch", "nope"]).await;
    let err = res.err().ok_or("expected failure")?;
    assert!(matches!(err, CliError::Rpc(_)), "{err}");
    Ok(())
}

#[tokio::test]
async fn list_accepts_a_reply_above_the_default_decode_limit() -> TestResult {
    let big = "z".repeat(5 * 1024 * 1024);
    let stub = Stub {
        boxes: vec![BoxView {
            r#box: big.clone(),
            status: BoxStatus::Live as i32,
            ..BoxView::default()
        }],
        ..Stub::default()
    };
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["list"]).await;
    res?;
    assert!(out.contains(&big), "reply was cut");
    Ok(())
}

#[tokio::test]
async fn list_accepts_a_jobs_reply_above_the_default_decode_limit() -> TestResult {
    let mut huge = job("job-1", JobState::Running, "run", "");
    huge.pr_url = Some("u".repeat(5 * 1024 * 1024));
    let stub = Stub {
        jobs: vec![huge],
        ..Stub::default()
    };
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["list"]).await;
    res?;
    assert!(out.contains(&"u".repeat(5 * 1024 * 1024)), "reply was cut");
    Ok(())
}

async fn traced_run(
    url: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<(Result<(), CliError>, String, String), Box<dyn std::error::Error>> {
    let mut full = vec!["fleet", "--server", url];
    full.extend_from_slice(args);
    let parsed = Cli::try_parse_from(full)?;
    let env: HashMap<String, String> = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut out = Vec::new();
    let result = run_with_trace(
        parsed,
        move |name| env.get(name).cloned(),
        sink.clone(),
        &mut b"".as_slice(),
        &mut out,
    )
    .await;
    let lines = sink.lock().map_err(|_| "poisoned")?.clone();
    Ok((
        result,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&lines).into_owned(),
    ))
}

async fn traced(
    url: &str,
    args: &[&str],
    extra: &[(&str, &str)],
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let mut env = vec![("FLEET_CLIENT_TOKEN", TOKEN)];
    env.extend_from_slice(extra);
    let (result, out, lines) = traced_run(url, args, &env).await?;
    result.map_err(|e| e.to_string())?;
    Ok((out, lines))
}

async fn traced_stub() -> Result<String, Box<dyn std::error::Error>> {
    serve(Stub {
        boxes: vec![box_view(1, BoxStatus::Live, Some(3))],
        ..Stub::default()
    })
    .await
}

#[tokio::test]
async fn timing_prints_step_lines_to_the_sink_and_leaves_stdout_unchanged() -> TestResult {
    let url = traced_stub().await?;
    let (plain, quiet) = traced(&url, &["list"], &[]).await?;
    let (out, lines) = traced(&url, &["--timing", "list"], &[]).await?;
    assert_eq!(out, plain);
    assert_eq!(quiet, "");
    for prefix in [
        "timing: token load ",
        "timing: connect ",
        "timing: rpc /fleet.v1.FleetQuery/ListFleet ",
        "timing: total ",
    ] {
        assert!(
            lines.lines().any(|l| l.starts_with(prefix)),
            "{prefix}: {lines}"
        );
    }
    assert!(!lines.contains("debug:"), "{lines}");
    Ok(())
}

#[tokio::test]
async fn debug_prints_command_host_status_and_retries_but_never_the_token() -> TestResult {
    let url = traced_stub().await?;
    for (flags, extra) in [
        (vec!["--debug", "list"], vec![]),
        (vec!["list"], vec![("FLEET_DEBUG", "1")]),
    ] {
        let (_, lines) = traced(&url, &flags, &extra).await?;
        assert!(lines.lines().any(|l| l == "debug: command List"), "{lines}");
        assert!(
            lines.lines().any(|l| l
                .starts_with("debug: rpc /fleet.v1.FleetQuery/ListFleet host=127.0.0.1 http=200 ")
                && l.ends_with('s')),
            "{lines}"
        );
        assert!(!lines.contains(TOKEN), "{lines}");
        assert!(!lines.contains("Bearer"), "{lines}");
        assert!(!lines.to_lowercase().contains("authorization"), "{lines}");
    }
    Ok(())
}

#[tokio::test]
async fn an_rpc_error_status_is_traced_without_the_server_message() -> TestResult {
    let url = traced_stub().await?;
    let env = [("FLEET_CLIENT_TOKEN", "wrong-token-0123456789")];
    let (result, out, lines) = traced_run(&url, &["--debug", "list"], &env).await?;
    assert!(result.is_err());
    assert_eq!(out, "");
    assert!(
        lines.contains("debug: rpc /fleet.v1.FleetQuery/ListFleet host=127.0.0.1 http=200 "),
        "{lines}"
    );
    assert!(
        lines.lines().any(|l| l.starts_with("timing: total ")),
        "{lines}"
    );
    assert!(!lines.contains("bad token"), "{lines}");
    assert!(!lines.contains("wrong-token"), "{lines}");
    Ok(())
}

#[tokio::test]
async fn fleet_debug_off_values_leave_timing_without_debug_lines() -> TestResult {
    let url = traced_stub().await?;
    for value in ["0", "false", ""] {
        let (_, lines) = traced(&url, &["--timing", "list"], &[("FLEET_DEBUG", value)]).await?;
        assert!(
            lines.lines().any(|l| l.starts_with("timing: total ")),
            "{lines}"
        );
        assert!(!lines.contains("debug:"), "{lines}");
    }
    let (_, lines) = traced(&url, &["list"], &[("FLEET_DEBUG", "On")]).await?;
    assert!(lines.contains("debug: command List"), "{lines}");
    Ok(())
}

#[tokio::test]
async fn a_hostile_token_and_url_never_reach_the_trace() -> TestResult {
    let url = traced_stub().await?;
    let hostile = url.replacen("http://", "http://user:hunter2@", 1);
    let env = [("FLEET_CLIENT_TOKEN", "hostile-token-SECRET-9876543210")];
    let (_, _, lines) = traced_run(&hostile, &["--debug", "list"], &env).await?;
    assert!(lines.contains("debug: command List"), "{lines}");
    for secret in ["hostile-token", "SECRET", "hunter2", "user:", "Bearer"] {
        assert!(!lines.contains(secret), "{secret}: {lines}");
    }
    Ok(())
}

#[tokio::test]
async fn an_early_refusal_still_prints_the_total() -> TestResult {
    let url = traced_stub().await?;
    let env = [("FLEET_CLIENT_TOKEN", TOKEN)];
    let args = ["--timing", "box", "setup", "--token", "x"];
    let (result, _, lines) = traced_run(&url, &args, &env).await?;
    assert!(result.is_err());
    assert!(
        lines.lines().any(|l| l.starts_with("timing: total ")),
        "{lines}"
    );
    Ok(())
}
