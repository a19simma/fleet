//! Self-tests for the fake `fleet.v1` upstream in `tests/fake`: one per reply state, each with a positive control.

mod fake;

use std::time::Duration;

use fake::{Call, Fake, METHODS, Reply, Step};
use prost::Message;
use s4_prerender_stream::fleet::v1::{
    CancelJobRequest, CreateApiTokenRequest, CreateDeviceCodeRequest, DeletePasskeyRequest,
    EndSessionRequest, GetJobRequest, GetJobTimingRequest, GetSessionReply, GetSessionRequest,
    GetStatsRequest, ListApiTokensRequest, ListBoxesPageRequest, ListJobsPageRequest,
    ListJobsRequest, ListPasskeysRequest, ReadJobEventsRequest, ReadTranscriptRequest,
    RevokeApiTokenRequest, ShellStatus, StreamShellLogChunk, StreamShellLogRequest,
    SubmitJobRequest, fleet_account_client::FleetAccountClient,
    fleet_boxes_client::FleetBoxesClient, fleet_jobs_client::FleetJobsClient,
    fleet_session_client::FleetSessionClient,
};
use tokio::time::{Instant, timeout};
use tonic::{Code, Request, Status, Streaming, transport::Channel};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(5);
const NOT_YET: Duration = Duration::from_millis(500);
const SILENCE: Duration = Duration::from_millis(1500);

async fn channel(fake: &Fake) -> Result<Channel, Box<dyn std::error::Error + Send + Sync>> {
    Ok(Channel::from_shared(fake.uri())?.connect().await?)
}

async fn get_session(
    fake: &Fake,
) -> Result<Result<GetSessionReply, Status>, Box<dyn std::error::Error + Send + Sync>> {
    let mut client = FleetSessionClient::new(channel(fake).await?);
    let reply = timeout(WAIT, client.get_session(GetSessionRequest {})).await?;
    Ok(reply.map(tonic::Response::into_inner))
}

async fn scripted_code(code: Code) -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", Reply::Status(code))?;
    let got = get_session(&fake).await?;
    assert_eq!(got.err().map(|s| s.code()), Some(code));
    let mut boxes = FleetBoxesClient::new(channel(&fake).await?);
    let control = timeout(WAIT, boxes.list_boxes_page(ListBoxesPageRequest {})).await?;
    assert!(control.is_ok(), "unscripted RPC answers ok");
    Ok(())
}

#[tokio::test]
async fn ok_reply_carries_the_scripted_message() -> TestResult {
    let fake = Fake::start().await?;
    let user = GetSessionReply {
        user_id: 7,
        username: "ada".into(),
        is_admin: true,
        csrf: "c".repeat(64),
    };
    fake.script("GetSession", Reply::ok(&user))?;
    assert_eq!(get_session(&fake).await??, user);
    fake.script("GetSession", Reply::Empty)?;
    assert_eq!(get_session(&fake).await??, GetSessionReply::default());
    Ok(())
}

#[tokio::test]
async fn queued_replies_answer_in_order_then_the_sticky_reply() -> TestResult {
    let fake = Fake::start().await?;
    let first = GetSessionReply {
        username: "first".into(),
        ..GetSessionReply::default()
    };
    let sticky = GetSessionReply {
        username: "sticky".into(),
        ..GetSessionReply::default()
    };
    fake.script("GetSession", Reply::ok(&sticky))?;
    fake.script_queue(
        "GetSession",
        vec![Reply::ok(&first), Reply::Status(Code::NotFound)],
    )?;
    assert_eq!(get_session(&fake).await??, first);
    let second = get_session(&fake).await?;
    assert_eq!(second.map_err(|s| s.code()), Err(Code::NotFound));
    assert_eq!(get_session(&fake).await??, sticky);
    assert_eq!(get_session(&fake).await??, sticky);
    assert!(fake.script_queue("Nope", vec![Reply::Empty]).is_err());
    Ok(())
}

#[tokio::test]
async fn unscripted_reply_is_empty() -> TestResult {
    let fake = Fake::start().await?;
    assert_eq!(get_session(&fake).await??, GetSessionReply::default());
    Ok(())
}

#[tokio::test]
async fn not_found_is_scripted() -> TestResult {
    scripted_code(Code::NotFound).await
}

#[tokio::test]
async fn permission_denied_is_scripted() -> TestResult {
    scripted_code(Code::PermissionDenied).await
}

#[tokio::test]
async fn unauthenticated_is_scripted() -> TestResult {
    scripted_code(Code::Unauthenticated).await
}

#[tokio::test]
async fn failed_precondition_is_scripted() -> TestResult {
    scripted_code(Code::FailedPrecondition).await
}

#[tokio::test]
async fn unavailable_is_scripted() -> TestResult {
    scripted_code(Code::Unavailable).await
}

#[tokio::test]
async fn resource_exhausted_is_scripted() -> TestResult {
    scripted_code(Code::ResourceExhausted).await
}

#[tokio::test]
async fn invalid_argument_is_scripted() -> TestResult {
    scripted_code(Code::InvalidArgument).await
}

#[tokio::test]
async fn already_exists_is_scripted() -> TestResult {
    scripted_code(Code::AlreadyExists).await
}

#[tokio::test]
async fn deadline_exceeded_is_scripted() -> TestResult {
    scripted_code(Code::DeadlineExceeded).await
}

#[tokio::test]
async fn internal_is_scripted() -> TestResult {
    scripted_code(Code::Internal).await
}

#[tokio::test]
async fn out_of_range_is_scripted() -> TestResult {
    scripted_code(Code::OutOfRange).await
}

#[tokio::test]
async fn late_reply_fails_with_its_code_only_after_the_wait() -> TestResult {
    let fake = Fake::start().await?;
    fake.script(
        "GetSession",
        Reply::Late(NOT_YET * 2, Code::FailedPrecondition),
    )?;
    let started = Instant::now();
    let got = get_session(&fake).await?;
    assert!(started.elapsed() >= NOT_YET);
    assert_eq!(got.err().map(|s| s.code()), Some(Code::FailedPrecondition));
    Ok(())
}

#[tokio::test]
async fn slow_reply_past_the_deadline_is_cancelled_and_observed() -> TestResult {
    let fake = Fake::start().await?;
    let mut client = FleetSessionClient::new(channel(&fake).await?);
    let mut cancels = fake.cancellations();
    fake.script("GetSession", Reply::Slow(WAIT * 2))?;
    let mut late = Request::new(GetSessionRequest {});
    late.set_timeout(Duration::from_millis(200));
    let got = timeout(WAIT, client.get_session(late)).await?;
    assert_eq!(got.err().map(|s| s.code()), Some(Code::Cancelled));
    timeout(WAIT, cancels.wait_for(|n| *n >= 1)).await??;
    fake.script("GetSession", Reply::Slow(Duration::from_millis(10)))?;
    let mut roomy = Request::new(GetSessionRequest {});
    roomy.set_timeout(WAIT);
    assert!(timeout(WAIT, client.get_session(roomy)).await?.is_ok());
    Ok(())
}

#[tokio::test]
async fn unknown_method_is_refused() -> TestResult {
    let fake = Fake::start().await?;
    assert!(fake.script("GetSesion", Reply::Empty).is_err());
    assert!(fake.script("GetSession", Reply::Empty).is_ok());
    Ok(())
}

#[tokio::test]
async fn every_rpc_of_the_four_services_answers_and_is_recorded() -> TestResult {
    let fake = Fake::start().await?;
    assert!(fake.addr().ip().is_loopback() && fake.addr().port() != 0);
    let ch = channel(&fake).await?;
    let mut session = FleetSessionClient::new(ch.clone());
    let mut boxes = FleetBoxesClient::new(ch.clone());
    let mut jobs = FleetJobsClient::new(ch.clone());
    let mut account = FleetAccountClient::new(ch);
    fake.script_stream(vec![Step::End]);
    timeout(WAIT, session.get_session(GetSessionRequest {})).await??;
    timeout(WAIT, session.end_session(EndSessionRequest {})).await??;
    timeout(WAIT, boxes.list_boxes_page(ListBoxesPageRequest {})).await??;
    timeout(WAIT, jobs.submit_job(SubmitJobRequest::default())).await??;
    timeout(WAIT, jobs.get_job(GetJobRequest::default())).await??;
    timeout(WAIT, jobs.list_jobs_page(ListJobsPageRequest::default())).await??;
    timeout(WAIT, jobs.list_jobs(ListJobsRequest::default())).await??;
    timeout(WAIT, jobs.cancel_job(CancelJobRequest::default())).await??;
    timeout(WAIT, jobs.read_transcript(ReadTranscriptRequest::default())).await??;
    timeout(WAIT, jobs.read_job_events(ReadJobEventsRequest::default())).await??;
    timeout(WAIT, jobs.get_stats(GetStatsRequest::default())).await??;
    timeout(WAIT, jobs.get_job_timing(GetJobTimingRequest::default())).await??;
    let mut log = timeout(
        WAIT,
        jobs.stream_shell_log(StreamShellLogRequest::default()),
    )
    .await??
    .into_inner();
    assert!(timeout(WAIT, log.message()).await??.is_none());
    timeout(WAIT, account.list_api_tokens(ListApiTokensRequest {})).await??;
    timeout(
        WAIT,
        account.create_api_token(CreateApiTokenRequest::default()),
    )
    .await??;
    timeout(
        WAIT,
        account.revoke_api_token(RevokeApiTokenRequest::default()),
    )
    .await??;
    timeout(WAIT, account.list_passkeys(ListPasskeysRequest {})).await??;
    timeout(
        WAIT,
        account.delete_passkey(DeletePasskeyRequest::default()),
    )
    .await??;
    timeout(WAIT, account.create_device_code(CreateDeviceCodeRequest {})).await??;
    let seen: Vec<&str> = fake.calls().iter().map(|c| c.method).collect();
    assert_eq!(seen, METHODS);
    Ok(())
}

#[tokio::test]
async fn call_records_session_csrf_and_request() -> TestResult {
    let fake = Fake::start().await?;
    let mut account = FleetAccountClient::new(channel(&fake).await?);
    let session = "a".repeat(64);
    let mut req = Request::new(CreateApiTokenRequest {
        label: "laptop".into(),
    });
    req.metadata_mut()
        .insert("x-fleet-session", session.parse()?);
    req.metadata_mut().insert("x-fleet-csrf", "tok".parse()?);
    timeout(WAIT, account.create_api_token(req)).await??;
    timeout(WAIT, account.list_api_tokens(ListApiTokensRequest {})).await??;
    let calls: Vec<Call> = fake.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].method, "CreateApiToken");
    assert_eq!(calls[0].session, vec![session]);
    assert_eq!(calls[0].csrf, vec!["tok".to_owned()]);
    assert_eq!(calls[0].decode::<CreateApiTokenRequest>()?.label, "laptop");
    assert!(calls[1].session.is_empty() && calls[1].csrf.is_empty());
    Ok(())
}

fn chunk(seq: u32, text: &str, status: ShellStatus) -> StreamShellLogChunk {
    StreamShellLogChunk {
        command_id: "c".into(),
        seq,
        bytes: text.as_bytes().to_vec(),
        status: status.into(),
    }
}

async fn open_log(
    fake: &Fake,
) -> Result<Streaming<StreamShellLogChunk>, Box<dyn std::error::Error + Send + Sync>> {
    let mut jobs = FleetJobsClient::new(channel(fake).await?);
    let req = StreamShellLogRequest {
        job_id: "j".into(),
        command_id: "c".into(),
        from_seq: 0,
    };
    Ok(timeout(WAIT, jobs.stream_shell_log(req))
        .await??
        .into_inner())
}

#[tokio::test]
async fn stream_sends_chunks_then_ends_cleanly() -> TestResult {
    let fake = Fake::start().await?;
    let first = chunk(0, "hi\n", ShellStatus::Running);
    let last = chunk(1, "", ShellStatus::Done);
    fake.script_stream(vec![
        Step::Chunk(first.clone()),
        Step::Chunk(last.clone()),
        Step::End,
    ]);
    let mut log = open_log(&fake).await?;
    assert_eq!(timeout(WAIT, log.message()).await??, Some(first));
    assert_eq!(timeout(WAIT, log.message()).await??, Some(last));
    assert_eq!(timeout(WAIT, log.message()).await??, None);
    drop(log);
    tokio::time::sleep(NOT_YET).await;
    assert_eq!(
        *fake.cancellations().borrow(),
        0,
        "a clean end is no cancel"
    );
    Ok(())
}

#[tokio::test]
async fn stream_holds_silence_between_chunks() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![
        Step::Chunk(chunk(0, "a", ShellStatus::Running)),
        Step::Silence(SILENCE),
        Step::Chunk(chunk(1, "b", ShellStatus::Running)),
        Step::End,
    ]);
    let mut log = open_log(&fake).await?;
    assert!(timeout(WAIT, log.message()).await??.is_some());
    let started = Instant::now();
    let early = timeout(NOT_YET, log.message()).await;
    assert!(early.is_err(), "second chunk waits out the silence");
    assert_eq!(timeout(WAIT, log.message()).await??.map(|c| c.seq), Some(1));
    assert!(started.elapsed() >= SILENCE / 2);
    Ok(())
}

#[tokio::test]
async fn stream_errors_mid_stream_then_ends() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![
        Step::Chunk(chunk(0, "a", ShellStatus::Running)),
        Step::Error(Code::Unavailable),
        Step::Chunk(chunk(1, "never", ShellStatus::Running)),
    ]);
    let mut log = open_log(&fake).await?;
    assert!(timeout(WAIT, log.message()).await??.is_some());
    let err = timeout(WAIT, log.message()).await?.err().map(|s| s.code());
    assert_eq!(err, Some(Code::Unavailable));
    let after = timeout(WAIT, log.message()).await?;
    assert!(!matches!(after, Ok(Some(_))), "no chunk after the error");
    Ok(())
}

#[tokio::test]
async fn stream_refuses_before_opening_when_scripted() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("StreamShellLog", Reply::Status(Code::NotFound))?;
    let got = open_log(&fake)
        .await
        .err()
        .map(|e| e.downcast::<Status>().map(|s| s.code()).ok());
    assert_eq!(got, Some(Some(Code::NotFound)));
    fake.script("StreamShellLog", Reply::Empty)?;
    fake.script_stream(vec![Step::End]);
    assert!(open_log(&fake).await.is_ok());
    Ok(())
}

#[tokio::test]
async fn dropping_the_client_stream_is_observed_as_cancel() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![Step::Chunk(chunk(0, "a", ShellStatus::Running))]);
    let mut cancels = fake.cancellations();
    let mut log = open_log(&fake).await?;
    assert!(timeout(WAIT, log.message()).await??.is_some());
    assert!(
        timeout(NOT_YET, log.message()).await.is_err(),
        "stream stays open"
    );
    assert_eq!(*cancels.borrow(), 0);
    drop(log);
    timeout(WAIT, cancels.wait_for(|n| *n >= 1)).await??;
    Ok(())
}

#[test]
fn ok_reply_encodes_the_message() {
    let user = GetSessionReply {
        user_id: 1,
        ..GetSessionReply::default()
    };
    assert!(matches!(Reply::ok(&user), Reply::Ok(bytes) if bytes == user.encode_to_vec()));
}
