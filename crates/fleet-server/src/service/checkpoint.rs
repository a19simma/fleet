//! The `FleetWorker.AckCheckpoint` RPC (ADR-0111).
//!
//! The RPC demands a per-Box token ([`BoxCaller`]) bound to the box the request names. The
//! branch, the commit and the session id are validated once here, and the store checks the
//! lease again. Every refusal is a fixed string: no request value reaches a status.

use fleet_proto::v1::{AckCheckpointReply, AckCheckpointRequest};
use tonic::{Request, Response, Status};

use super::FleetService;
use crate::ask::JobLease;
use crate::auth::BoxCaller;
use crate::checkpoint::{
    CheckpointBranch, CheckpointError, Checkpoints, ClaudeSessionId, CommitSha,
};

/// `PERMISSION_DENIED` text when the RPC has no per-Box token.
const CHECKPOINT_NEEDS_BOX_TOKEN: &str = "a box token is required for checkpoints";

/// `INVALID_ARGUMENT` text for a bad job id or attempt.
const CHECKPOINT_JOB_INVALID: &str = "checkpoint request is not valid";

const MAX_JOB_ID_BYTES: usize = 64;

impl FleetService {
    pub(super) async fn handle_ack_checkpoint(
        &self,
        request: Request<AckCheckpointRequest>,
    ) -> Result<Response<AckCheckpointReply>, Status> {
        let bound = request
            .extensions()
            .get::<BoxCaller>()
            .cloned()
            .ok_or_else(|| Status::permission_denied(CHECKPOINT_NEEDS_BOX_TOKEN))?;
        let message = request.get_ref();
        bound.require_box(&message.r#box)?;
        if message.job_id.is_empty() || message.job_id.len() > MAX_JOB_ID_BYTES {
            return Err(Status::invalid_argument(CHECKPOINT_JOB_INVALID));
        }
        let attempt = i32::try_from(message.attempt)
            .map_err(|_| Status::invalid_argument(CHECKPOINT_JOB_INVALID))?;
        let invalid =
            |err: crate::checkpoint::CheckpointValueError| Status::invalid_argument(err.reason());
        let branch = CheckpointBranch::new(&message.branch).map_err(invalid)?;
        let sha = CommitSha::new(&message.sha).map_err(invalid)?;
        let session = message
            .claude_session_id
            .as_deref()
            .map(ClaudeSessionId::new)
            .transpose()
            .map_err(invalid)?;
        let lease = JobLease {
            job_id: &message.job_id,
            attempt,
            box_name: &bound.box_name,
            user_id: bound.user_id,
        };
        Checkpoints::new(self.store.pool().clone())
            .ack(lease, &branch, &sha, session.as_ref())
            .await
            .map_err(|err| match err {
                CheckpointError::Lease => {
                    Status::permission_denied(fleet_proto::ERR_LEASE_MISMATCH)
                }
                CheckpointError::Db(_) => {
                    tracing::error!(%err, "checkpoint storage failed");
                    Status::unavailable("storage unavailable")
                }
            })?;
        Ok(Response::new(AckCheckpointReply {}))
    }
}
