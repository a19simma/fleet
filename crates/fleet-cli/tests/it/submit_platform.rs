//! Runs the `fleet` binary against a `FleetJobs` fake and checks `submit --no-platform-layer`.
//! The tests spawn a child and bind a socket, so they live in their own binary.

use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_cli::PLATFORM_OFF_WARNING;
use fleet_proto::v1::fleet_jobs_server::{FleetJobs, FleetJobsServer};
use fleet_proto::v1::fleet_logins_server::{FleetLogins, FleetLoginsServer};
use fleet_proto::v1::{
    CancelJobRequest, ClaudeLoginInfo, GetJobRequest, Job, ListJobsReply, ListJobsRequest,
    ListLoginsReply, ListLoginsRequest, ReadTranscriptReply, ReadTranscriptRequest,
    ReportLoginRequest, SubmitJobRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const WAIT: Duration = Duration::from_secs(60);

#[derive(Default, Clone)]
struct Recorder {
    sent: Arc<Mutex<Vec<SubmitJobRequest>>>,
    refuse: bool,
}

#[tonic::async_trait]
impl FleetJobs for Recorder {
    async fn submit_job(
        &self,
        request: Request<SubmitJobRequest>,
    ) -> Result<Response<Job>, Status> {
        self.sent
            .lock()
            .map_err(|_| Status::internal("poisoned"))?
            .push(request.into_inner());
        if self.refuse {
            return Err(Status::invalid_argument("refused"));
        }
        Ok(Response::new(Job {
            job_id: "job-1".into(),
            ..Job::default()
        }))
    }
    async fn get_job(&self, _: Request<GetJobRequest>) -> Result<Response<Job>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_jobs(
        &self,
        _: Request<ListJobsRequest>,
    ) -> Result<Response<ListJobsReply>, Status> {
        Err(Status::unimplemented("not used"))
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

struct NoLogins;

#[tonic::async_trait]
impl FleetLogins for NoLogins {
    async fn report_login(
        &self,
        _: Request<ReportLoginRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn list_logins(
        &self,
        _: Request<ListLoginsRequest>,
    ) -> Result<Response<ListLoginsReply>, Status> {
        Ok(Response::new(ListLoginsReply {
            logins: Vec::new(),
            default_login: String::new(),
        }))
    }
    async fn sync_logins(
        &self,
        _: Request<fleet_proto::v1::SyncLoginsRequest>,
    ) -> Result<Response<fleet_proto::v1::SyncLoginsReply>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn remove_login(
        &self,
        _: Request<fleet_proto::v1::RemoveLoginRequest>,
    ) -> Result<Response<fleet_proto::v1::RemoveLoginReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_login_cap(
        &self,
        _: Request<fleet_proto::v1::SetLoginCapRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn plan_login_removal(
        &self,
        _: Request<fleet_proto::v1::PlanLoginRemovalRequest>,
    ) -> Result<Response<fleet_proto::v1::PlanLoginRemovalReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_login_mode(
        &self,
        _: Request<fleet_proto::v1::SetLoginModeRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn list_login_fanout(
        &self,
        _: Request<fleet_proto::v1::ListLoginFanoutRequest>,
    ) -> Result<Response<fleet_proto::v1::ListLoginFanoutReply>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

async fn serve() -> Result<(String, Recorder), Box<dyn std::error::Error>> {
    serve_with(Recorder::default()).await
}

async fn serve_with(recorder: Recorder) -> Result<(String, Recorder), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetJobsServer::new(recorder.clone()))
            .add_service(FleetLoginsServer::new(NoLogins))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    Ok((url, recorder))
}

async fn fleet(url: &str, extra: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    fleet_repo(url, "o/r", extra).await
}

async fn fleet_repo(
    url: &str,
    repo: &str,
    extra: &[&str],
) -> Result<Output, Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let mut args = vec!["submit", "--repo", repo, "--base", "main"];
    args.extend_from_slice(extra);
    args.push("fix it");
    let mut command = Command::new(env!("CARGO_BIN_EXE_fleet"));
    command
        .env_clear()
        .env("HOME", home.path())
        .env("FLEET_SERVER_URL", url)
        .env("FLEET_CLIENT_TOKEN", "client-token-0123456789")
        .args(args);
    let output = tokio::time::timeout(WAIT, tokio::task::spawn_blocking(move || command.output()))
        .await???;
    drop(home);
    Ok(output)
}

fn sent(recorder: &Recorder) -> Result<Vec<SubmitJobRequest>, Box<dyn std::error::Error>> {
    Ok(recorder.sent.lock().map_err(|_| "poisoned")?.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_submit_with_no_login_and_no_flag_sends_an_empty_login() -> TestResult {
    let (url, recorder) = serve().await?;
    let out = fleet(&url, &[]).await?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let sent = sent(&recorder)?;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].claude_login, "");
    assert_eq!(String::from_utf8(out.stderr)?, "");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn no_platform_layer_sets_platform_off() -> TestResult {
    let (url, recorder) = serve().await?;
    let out = fleet(&url, &["--no-platform-layer"]).await?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let sent = sent(&recorder)?;
    assert_eq!(sent.len(), 1);
    assert!(sent[0].platform_off);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_flag_platform_off_stays_false_and_nothing_is_warned() -> TestResult {
    let (url, recorder) = serve().await?;
    let out = fleet(&url, &[]).await?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let sent = sent(&recorder)?;
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].platform_off);
    assert_eq!(String::from_utf8(out.stderr)?, "");
    assert_eq!(String::from_utf8(out.stdout)?, "job-1\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_warning_goes_to_stderr_exactly_and_stdout_is_unchanged() -> TestResult {
    let (url, _) = serve().await?;
    let out = fleet(&url, &["--no-platform-layer"]).await?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        PLATFORM_OFF_WARNING,
        "fleet: warning: the Platform layer is off for this Job. It runs without the shared \
         Platform instructions, and the Job records platform=off."
    );
    assert_eq!(
        String::from_utf8(out.stderr)?,
        format!("{PLATFORM_OFF_WARNING}\n")
    );
    assert_eq!(String::from_utf8(out.stdout)?, "job-1\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_submit_prints_no_platform_warning() -> TestResult {
    let (url, recorder) = serve_with(Recorder {
        refuse: true,
        ..Recorder::default()
    })
    .await?;
    let out = fleet(&url, &["--no-platform-layer"]).await?;
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(sent(&recorder)?.len(), 1);
    let stderr = String::from_utf8(out.stderr)?;
    assert!(!stderr.contains(PLATFORM_OFF_WARNING), "{stderr}");
    assert_eq!(String::from_utf8(out.stdout)?, "");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn no_platform_layer_takes_no_value() -> TestResult {
    let (url, recorder) = serve().await?;
    let out = fleet(&url, &["--no-platform-layer=true"]).await?;
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(sent(&recorder)?.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_named_login_the_server_drops_fails_with_the_job_id_and_cancel_command() -> TestResult {
    let (url, recorder) = serve().await?;
    let out = fleet(&url, &["--login", "work"]).await?;
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(sent(&recorder)?[0].claude_login, "work");
    let stderr = String::from_utf8(out.stderr)?;
    assert!(stderr.contains("did not attach the login"), "{stderr}");
    assert!(stderr.contains("fleet cancel job-1"), "{stderr}");
    assert!(!stderr.contains("work"), "{stderr}");
    assert_eq!(String::from_utf8(out.stdout)?, "job-1\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_repo_is_sent_as_the_github_form() -> TestResult {
    let (url, recorder) = serve().await?;
    let out = fleet_repo(&url, "Octo/Hello.git", &[]).await?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let sent = sent(&recorder)?;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].repo, "https://github.com/Octo/Hello");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_short_repo_is_refused_before_any_submit() -> TestResult {
    let (url, recorder) = serve().await?;
    let out = fleet_repo(&url, "o@x/r", &[]).await?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(sent(&recorder)?.len(), 0);
    let stderr = String::from_utf8(out.stderr)?;
    assert!(!stderr.contains("o@x"), "{stderr}");
    assert_eq!(String::from_utf8(out.stdout)?, "");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn profile_is_sent_by_name_and_empty_without_the_flag() -> TestResult {
    let (url, recorder) = serve().await?;
    let named = fleet(&url, &["--profile", "rust-tools"]).await?;
    assert_eq!(named.status.code(), Some(0), "{named:?}");
    let bare = fleet(&url, &[]).await?;
    assert_eq!(bare.status.code(), Some(0), "{bare:?}");
    let sent = sent(&recorder)?;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].profile, "rust-tools");
    assert_eq!(sent[1].profile, "");
    Ok(())
}
