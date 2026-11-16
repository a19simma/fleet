//! The vendored `fleet.v1` proto compiles to tonic clients and servers, and every request s4 sends constructs.

use s4_prerender_stream::fleet::v1::{
    CreateApiTokenRequest, CreateDeviceCodeRequest, DeletePasskeyRequest, GetJobRequest,
    GetJobTimingRequest, GetSessionRequest, JobState, ListApiTokensRequest, ListBoxesPageRequest,
    ListJobsPageRequest, ListPasskeysRequest, ReadTranscriptRequest, RevokeApiTokenRequest,
    StreamShellLogRequest, fleet_account_client::FleetAccountClient, fleet_account_server,
    fleet_boxes_client::FleetBoxesClient, fleet_boxes_server, fleet_jobs_client::FleetJobsClient,
    fleet_jobs_server, fleet_session_client::FleetSessionClient, fleet_session_server,
};
use tonic::transport::Endpoint;

#[test]
fn every_request_s4_sends_constructs() {
    let _ = GetSessionRequest {};
    let _ = ListBoxesPageRequest {};
    let jobs = ListJobsPageRequest {
        state: Some(JobState::Running.into()),
        r#box: Some("b".into()),
        repo: Some("r".into()),
        since_ms: Some(86_400_000),
        archived: true,
    };
    assert_eq!(jobs.since_ms, Some(86_400_000));
    let job = GetJobRequest { job_id: "j".into() };
    assert_eq!(job.job_id, "j");
    let page = ReadTranscriptRequest {
        job_id: "j".into(),
        after_seq: 5,
        limit: 200,
    };
    assert_eq!((page.after_seq, page.limit), (5, 200));
    let _ = GetJobTimingRequest { job_id: "j".into() };
    let log = StreamShellLogRequest {
        job_id: "j".into(),
        command_id: "c".into(),
        from_seq: 3,
    };
    assert_eq!(log.from_seq, 3);
    let _ = ListApiTokensRequest {};
    let _ = ListPasskeysRequest {};
    let create = CreateApiTokenRequest {
        label: "laptop".into(),
    };
    assert_eq!(create.label, "laptop");
    assert_eq!(RevokeApiTokenRequest { id: 9 }.id, 9);
    assert_eq!(DeletePasskeyRequest { id: 4 }.id, 4);
    let _ = CreateDeviceCodeRequest {};
}

#[tokio::test]
async fn clients_build_on_a_lazy_channel() {
    let channel = Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
    let _ = FleetSessionClient::new(channel.clone());
    let _ = FleetBoxesClient::new(channel.clone());
    let _ = FleetJobsClient::new(channel.clone());
    let _ = FleetAccountClient::new(channel);
}

#[test]
fn servers_carry_the_upstream_service_names() {
    assert_eq!(fleet_session_server::SERVICE_NAME, "fleet.v1.FleetSession");
    assert_eq!(fleet_boxes_server::SERVICE_NAME, "fleet.v1.FleetBoxes");
    assert_eq!(fleet_jobs_server::SERVICE_NAME, "fleet.v1.FleetJobs");
    assert_eq!(fleet_account_server::SERVICE_NAME, "fleet.v1.FleetAccount");
}
