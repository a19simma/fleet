//! Every path that prints server-supplied job text redacts the client token, end to end over a
//! real socket, and one resolution of the configuration serves the whole run.

use std::sync::atomic::{AtomicUsize, Ordering};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_proto::v1::fleet_batches_server::{FleetBatches, FleetBatchesServer};
use fleet_proto::v1::fleet_jobs_server::{FleetJobs, FleetJobsServer};
use fleet_proto::v1::fleet_profiles_server::{FleetProfiles, FleetProfilesServer};
use fleet_proto::v1::fleet_query_server::{FleetQuery, FleetQueryServer};
use fleet_proto::v1::{
    BoxView, CancelJobRequest, CreateProfileRequest, GetBatchReply, GetBatchRequest, GetJobRequest,
    GetProfileRequest, GetStatsReply, GetStatsRequest, Job, JobEvent, JobEventKind, JobState,
    JobSummary, ListFleetReply, ListFleetRequest, ListInlineContentReply, ListInlineContentRequest,
    ListJobsReply, ListJobsRequest, ListProfilesReply, ListProfilesRequest, Profile, ProfileRef,
    ProfileSummary, ProfileVersion, ReadJobEventsReply, ReadJobEventsRequest, ShareProfileRequest,
    StatsGroup, StuckOutcomes, StuckRuleStats, SubmitBatchReply, SubmitBatchRequest,
    SubmitJobRequest, UnshareProfileRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

const ELLIPSIS: char = '\u{2026}';

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TOKEN: &str = "client-token-0123456789";

fn laden(field: &str) -> String {
    format!("{field}-{TOKEN}")
}

fn hostile_job() -> Job {
    Job {
        job_id: laden("id"),
        state: JobState::Failed as i32,
        repo: laden("repo"),
        phase: laden("phase"),
        progress: laden("progress"),
        branch: Some(laden("branch")),
        pr_url: Some(format!("https://{TOKEN}@host.example/pr/1")),
        error: Some(laden("error")),
        summary: Some(JobSummary {
            stop_reason: Some(laden("stop")),
            stuck_rule: Some(laden("rule")),
            missing: vec![laden("missing")],
            bundle_sha: Some(laden("bundle")),
            claude_version: Some(laden("version")),
            model: Some(laden("model")),
            complete: false,
            ..JobSummary::default()
        }),
        ..Job::default()
    }
}

#[derive(Clone)]
struct Stub;

fn unused<T>() -> Result<Response<T>, Status> {
    Err(Status::unimplemented("not used"))
}

#[tonic::async_trait]
impl FleetJobs for Stub {
    async fn submit_job(&self, _: Request<SubmitJobRequest>) -> Result<Response<Job>, Status> {
        Ok(Response::new(hostile_job()))
    }

    async fn get_job(&self, _: Request<GetJobRequest>) -> Result<Response<Job>, Status> {
        Ok(Response::new(hostile_job()))
    }

    async fn list_jobs(
        &self,
        _: Request<ListJobsRequest>,
    ) -> Result<Response<ListJobsReply>, Status> {
        Ok(Response::new(ListJobsReply {
            jobs: vec![hostile_job()],
        }))
    }

    async fn cancel_job(&self, _: Request<CancelJobRequest>) -> Result<Response<Job>, Status> {
        Ok(Response::new(hostile_job()))
    }

    async fn get_stats(
        &self,
        _: Request<GetStatsRequest>,
    ) -> Result<Response<GetStatsReply>, Status> {
        Ok(Response::new(GetStatsReply {
            groups: vec![
                StatsGroup {
                    key: laden("key"),
                    ..StatsGroup::default()
                },
                StatsGroup {
                    key: "g".into(),
                    stuck_rules: vec![StuckRuleStats {
                        rule: laden("rule"),
                        outcomes: Some(StuckOutcomes::default()),
                    }],
                    ..StatsGroup::default()
                },
            ],
            ..GetStatsReply::default()
        }))
    }

    async fn read_job_events(
        &self,
        request: Request<ReadJobEventsRequest>,
    ) -> Result<Response<ReadJobEventsReply>, Status> {
        let after = request.into_inner().after_seq;
        let events: Vec<JobEvent> = hostile_events()
            .into_iter()
            .filter(|event| after.is_none_or(|seq| event.seq > seq))
            .collect();
        Ok(Response::new(ReadJobEventsReply {
            next_seq: events.last().map_or(0, |event| event.seq),
            events,
        }))
    }

    async fn read_transcript(
        &self,
        _: Request<fleet_proto::v1::ReadTranscriptRequest>,
    ) -> Result<Response<fleet_proto::v1::ReadTranscriptReply>, Status> {
        unused()
    }

    type StreamShellLogStream = tonic::codegen::BoxStream<fleet_proto::v1::StreamShellLogChunk>;

    async fn stream_shell_log(
        &self,
        _: Request<fleet_proto::v1::StreamShellLogRequest>,
    ) -> Result<Response<Self::StreamShellLogStream>, Status> {
        unused()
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
        unused()
    }
}

fn tool_event(seq: u32, kind: JobEventKind, tool: &str, cmd: String) -> JobEvent {
    JobEvent {
        seq,
        kind: kind as i32,
        tool: Some(tool.into()),
        cmd: Some(cmd),
        ..JobEvent::default()
    }
}

fn hostile_events() -> Vec<JobEvent> {
    vec![
        tool_event(1, JobEventKind::Tool, "Bash", format!("curl {TOKEN}")),
        tool_event(2, JobEventKind::Tool, &laden("tool"), "ls".into()),
        tool_event(
            3,
            JobEventKind::Fetch,
            "WebFetch",
            format!("https://{TOKEN}.example.com/x"),
        ),
        tool_event(
            4,
            JobEventKind::Tool,
            "Bash",
            format!("{}{TOKEN}", "x".repeat(55)),
        ),
        tool_event(
            5,
            JobEventKind::Fetch,
            "WebFetch",
            format!("https://{}{TOKEN}.example.com/x", "x".repeat(55)),
        ),
    ]
}

fn batch_jobs() -> Vec<Job> {
    let mut first = hostile_job();
    first.profile = Some(ProfileRef {
        name: laden("profile"),
        version: 1,
        hash: laden("hash"),
    });
    let second = Job {
        job_id: "job-2".into(),
        state: JobState::Failed as i32,
        summary: Some(JobSummary {
            bundle_sha: Some(format!("{}{TOKEN}", "x".repeat(197))),
            ..JobSummary::default()
        }),
        ..Job::default()
    };
    vec![first, second]
}

#[tonic::async_trait]
impl FleetQuery for Stub {
    async fn list_fleet(
        &self,
        _: Request<ListFleetRequest>,
    ) -> Result<Response<ListFleetReply>, Status> {
        Ok(Response::new(ListFleetReply {
            as_of_ms: 0,
            boxes: vec![BoxView {
                r#box: laden("box"),
                ..BoxView::default()
            }],
        }))
    }
}

#[tonic::async_trait]
impl FleetBatches for Stub {
    async fn submit_batch(
        &self,
        _: Request<SubmitBatchRequest>,
    ) -> Result<Response<SubmitBatchReply>, Status> {
        unused()
    }

    async fn get_batch(
        &self,
        _: Request<GetBatchRequest>,
    ) -> Result<Response<GetBatchReply>, Status> {
        Ok(Response::new(GetBatchReply {
            batch_id: laden("batch"),
            repo: laden("repo"),
            base_sha: laden("base"),
            jobs: batch_jobs(),
            ..GetBatchReply::default()
        }))
    }
}

fn hostile_version() -> ProfileVersion {
    ProfileVersion {
        name: laden("name"),
        version: 1,
        hash: laden("hash"),
        content_json: format!("{{\"k\":\"{TOKEN}\"}}"),
        owner: laden("owner"),
        authored_prompt: laden("prompt"),
        ..ProfileVersion::default()
    }
}

#[tonic::async_trait]
impl FleetProfiles for Stub {
    async fn create_profile(
        &self,
        _: Request<CreateProfileRequest>,
    ) -> Result<Response<ProfileVersion>, Status> {
        unused()
    }

    async fn get_profile(
        &self,
        _: Request<GetProfileRequest>,
    ) -> Result<Response<ProfileVersion>, Status> {
        Ok(Response::new(hostile_version()))
    }

    async fn list_profiles(
        &self,
        request: Request<ListProfilesRequest>,
    ) -> Result<Response<ListProfilesReply>, Status> {
        let profiles = if request.into_inner().after_name.is_some() {
            Vec::new()
        } else {
            vec![ProfileSummary {
                name: laden("name"),
                latest_version: 1,
                hash: laden("hash"),
                owner: laden("owner"),
                ..ProfileSummary::default()
            }]
        };
        Ok(Response::new(ListProfilesReply { profiles }))
    }

    async fn share_profile(
        &self,
        _: Request<ShareProfileRequest>,
    ) -> Result<Response<Profile>, Status> {
        unused()
    }

    async fn unshare_profile(
        &self,
        _: Request<UnshareProfileRequest>,
    ) -> Result<Response<Profile>, Status> {
        unused()
    }

    async fn list_inline_content(
        &self,
        _: Request<ListInlineContentRequest>,
    ) -> Result<Response<ListInlineContentReply>, Status> {
        unused()
    }
}

async fn serve() -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetJobsServer::new(Stub))
            .add_service(FleetQueryServer::new(Stub))
            .add_service(FleetBatchesServer::new(Stub))
            .add_service(FleetProfilesServer::new(Stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    Ok(url)
}

fn lookup(name: &str) -> Option<String> {
    (name == "FLEET_CLIENT_TOKEN").then(|| TOKEN.to_owned())
}

async fn fleet(
    args: &[&str],
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<(Result<(), CliError>, String), Box<dyn std::error::Error>> {
    let url = serve().await?;
    let mut full = vec!["fleet", "--server", url.as_str()];
    full.extend_from_slice(args);
    let parsed = Cli::try_parse_from(full)?;
    let mut out = Vec::new();
    let result = run_with(parsed, lookup, false, &mut std::io::empty(), &mut out).await;
    Ok((result, String::from_utf8_lossy(&out).into_owned()))
}

fn assert_redacted(text: &str, row: &str, expected: &str) {
    assert!(!text.contains("client-token"), "{row}: {text:?}");
    assert!(
        text.contains(expected),
        "{row}: missing {expected:?} in {text:?}"
    );
}

fn assert_rows(text: &str, rows: &[(&str, String)]) {
    let failed: Vec<&str> = rows
        .iter()
        .filter(|(field, expected)| {
            !text.contains(expected.as_str()) || text.contains(&laden(field))
        })
        .map(|(field, _)| *field)
        .collect();
    assert_eq!(failed.len(), 0, "rows not redacted: {failed:?} in {text:?}");
    assert!(!text.contains("client-token"), "{text:?}");
}

fn rows(table: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    table
        .iter()
        .map(|(field, expected)| (*field, (*expected).to_owned()))
        .collect()
}

#[tokio::test]
async fn list_redacts_the_box_name() -> TestResult {
    let (result, text) = fleet(&["list"], lookup).await?;
    result?;
    assert_rows(&text, &rows(&[("box", "\nbox-[REDACTED]\t")]));
    Ok(())
}

#[tokio::test]
async fn batch_show_redacts_every_server_field() -> TestResult {
    let (result, text) = fleet(&["batch", "show", "b"], lookup).await?;
    result?;
    let cut = format!("{}[RED{ELLIPSIS}", "x".repeat(55));
    let mut table = rows(&[
        ("batch", "batch: batch-[REDACTED]\n"),
        ("base", "base_sha: base-[REDACTED]\n"),
        ("profile", "profile\tprofile-[REDACTED]@1\t-\n"),
        ("hash", "profile_hash\thash-[REDACTED]\t-\n"),
        ("bundle", "\nbundle_sha\tbundle-[REDACTED]\t"),
        ("model", "\nmodel\tmodel-[REDACTED]\t"),
        ("version", "\nclaude_version\tversion-[REDACTED]\t"),
        ("rule", "\nstuck_rule\trule-[REDACTED]\t"),
        ("missing", "\nmissing\tmissing-[REDACTED]\t"),
        ("repo", "repo: repo-[REDACTED]\n"),
    ]);
    table.push(("command", "\tcurl [REDACTED]\n".to_owned()));
    table.push(("command-cut", format!("\t{cut}\n")));
    table.push(("stamp-cut", format!("\t{}[RE{ELLIPSIS}\n", "x".repeat(197))));
    assert_rows(&text, &table);
    assert!(!text.contains("xcli"), "{text:?}");
    Ok(())
}

#[tokio::test]
async fn stats_redacts_the_group_key_and_the_stuck_rule() -> TestResult {
    let (result, text) = fleet(&["stats"], lookup).await?;
    result?;
    assert_rows(
        &text,
        &rows(&[
            ("key", "\nkey-[REDACTED]\t"),
            ("rule", "\ng\trule-[REDACTED]\t"),
        ]),
    );
    Ok(())
}

#[tokio::test]
async fn status_tools_redacts_the_tool_name_command_and_fetch_host() -> TestResult {
    let (result, text) = fleet(&["status", "j", "--tools"], lookup).await?;
    result?;
    let cut = format!("{}[RED{ELLIPSIS}\n", "x".repeat(55));
    assert_rows(
        &text,
        &rows(&[
            ("tool", "\ttool-[REDACTED]\t"),
            ("cmd", "\tcurl [REDACTED]\n"),
            ("host", "\t[REDACTED].example.com\n"),
        ]),
    );
    assert!(
        text.contains(&format!("\tBash\t-\t-\t-\t{cut}")),
        "{text:?}"
    );
    assert!(
        text.contains(&format!("\tfetch\t-\t-\t-\t{cut}")),
        "{text:?}"
    );
    assert!(!text.contains("xcli"), "{text:?}");
    Ok(())
}

#[tokio::test]
async fn profile_list_redacts_name_hash_and_owner() -> TestResult {
    let (result, text) = fleet(&["profile", "list"], lookup).await?;
    result?;
    assert_eq!(
        text,
        "name-[REDACTED]\t1\thash-[REDACTED]\towner-[REDACTED]\tunknown\n"
    );
    Ok(())
}

#[tokio::test]
async fn profile_show_redacts_every_server_field() -> TestResult {
    let (result, text) = fleet(&["profile", "show", "p"], lookup).await?;
    result?;
    assert_rows(
        &text,
        &rows(&[
            ("name", "name: name-[REDACTED]\n"),
            ("hash", "hash: hash-[REDACTED]\n"),
            ("owner", "owner: owner-[REDACTED]\n"),
            ("prompt", "prompt: prompt-[REDACTED]\n"),
        ]),
    );
    assert!(
        text.contains("content: {\"k\":\"[REDACTED]\"}\n"),
        "{text:?}"
    );
    Ok(())
}

#[tokio::test]
async fn status_redacts_every_server_field() -> TestResult {
    let (result, text) = fleet(&["status", "j"], lookup).await?;
    result?;
    assert_rows(
        &text,
        &rows(&[
            ("id", "id: id-[REDACTED]\n"),
            ("phase", "phase: phase-[REDACTED]\n"),
            ("branch", "branch: branch-[REDACTED]\n"),
            ("pr_url", "pr_url: https://[REDACTED]@host.example/pr/1\n"),
            ("error", "error: error-[REDACTED]\n"),
            ("stop", "stop_reason: stop-[REDACTED]\n"),
            ("rule", "stuck (shadow): rule-[REDACTED] at event -\n"),
            ("bundle", "bundle_sha: bundle-[REDACTED]\n"),
            ("version", "claude_version: version-[REDACTED]\n"),
            ("model", "model: model-[REDACTED]\n"),
            ("missing", "INCOMPLETE (missing: missing-[REDACTED])\n"),
        ]),
    );
    Ok(())
}

#[tokio::test]
async fn jobs_redacts_every_server_field() -> TestResult {
    let (result, text) = fleet(&["jobs"], lookup).await?;
    result?;
    assert_rows(
        &text,
        &rows(&[
            ("id", "id-[REDACTED]\tFAILED"),
            ("repo", "\trepo-[REDACTED]\t"),
            ("phase", "\tphase-[REDACTED]\n"),
        ]),
    );
    Ok(())
}

#[tokio::test]
async fn cancel_redacts_the_job_id() -> TestResult {
    let (result, text) = fleet(&["cancel", "j"], lookup).await?;
    result?;
    assert_redacted(&text, "job_id", "id-[REDACTED]\tFAILED\n");
    Ok(())
}

#[tokio::test]
async fn submit_redacts_the_job_id() -> TestResult {
    let (result, text) = fleet(
        &["submit", "--repo", "r", "--base", "main", "do it"],
        lookup,
    )
    .await?;
    result?;
    assert_redacted(&text, "job_id", "id-[REDACTED]\n");
    Ok(())
}

#[tokio::test]
async fn watch_redacts_every_server_field() -> TestResult {
    let (result, text) = fleet(&["watch", "j"], lookup).await?;
    assert!(result.is_err());
    assert_rows(
        &text,
        &rows(&[
            ("phase", "FAILED\tphase-[REDACTED]\t"),
            ("progress", "\tprogress-[REDACTED]\n"),
            ("pr_url", "pr_url: https://[REDACTED]@host.example/pr/1\n"),
            ("error", "error: error-[REDACTED]\n"),
        ]),
    );
    Ok(())
}

#[tokio::test]
async fn the_configuration_is_resolved_once_per_run() -> TestResult {
    let token_lookups = AtomicUsize::new(0);
    let once = |name: &str| match name {
        "FLEET_CLIENT_TOKEN" => {
            (token_lookups.fetch_add(1, Ordering::SeqCst) == 0).then(|| TOKEN.to_owned())
        }
        _ => None,
    };
    let (result, text) = fleet(&["status", "j"], once).await?;
    result?;
    assert_eq!(token_lookups.load(Ordering::SeqCst), 1);
    assert!(!text.contains("client-token"), "{text:?}");
    assert!(text.contains("error: error-[REDACTED]\n"), "{text:?}");
    Ok(())
}

#[tokio::test]
async fn a_failed_lookup_fails_closed_with_a_configuration_error() -> TestResult {
    let (result, text) = fleet(&["status", "j"], |_| None).await?;
    let error = result.err().ok_or("expected a configuration error")?;
    assert_eq!(error.exit_code(), 2);
    assert!(text.is_empty(), "{text:?}");
    Ok(())
}
