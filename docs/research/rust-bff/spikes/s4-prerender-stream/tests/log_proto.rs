//! The `poc.v1` `LogService` proto compiles and its generated types construct.

use s4_prerender_stream::proto::poc::v1::{
    Chunk, FollowRequest, FollowResponse, ShellStatus, follow_response,
};

#[test]
fn follow_request_carries_job_command_and_from_seq() {
    let req = FollowRequest {
        job_id: "job".into(),
        command_id: "cmd".into(),
        from_seq: 7,
        ..Default::default()
    };
    assert_eq!(req.job_id, "job");
    assert_eq!(req.command_id, "cmd");
    assert_eq!(req.from_seq, 7);
}

#[test]
fn follow_response_holds_chunk_or_heartbeat() {
    let chunk = Chunk {
        command_id: "cmd".into(),
        seq: 3,
        bytes: b"out".to_vec(),
        status: ShellStatus::SHELL_STATUS_RUNNING.into(),
        ..Default::default()
    };
    let as_chunk = FollowResponse {
        kind: Some(follow_response::Kind::Chunk(Box::new(chunk))),
        ..Default::default()
    };
    assert!(matches!(as_chunk.kind, Some(follow_response::Kind::Chunk(ref c)) if c.seq == 3));
    let as_beat = FollowResponse {
        kind: Some(follow_response::Kind::Heartbeat(Box::default())),
        ..Default::default()
    };
    assert!(matches!(
        as_beat.kind,
        Some(follow_response::Kind::Heartbeat(_))
    ));
}
