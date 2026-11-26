//! The `FleetAskWorker` and `FleetAsks` RPCs (ADR-0101, ADR-0102).
//!
//! The worker RPCs demand a per-Box token ([`BoxCaller`]): a request without one, such as the
//! shared box token, is refused, and the token must be bound to the box the request names. The
//! Job, its owner, its box and its attempt are checked again by the store on every call. The
//! client RPCs act for the person behind a session or a per-user API token and never see another
//! user's Ask. Every refusal is a fixed string: job text never reaches a status.
//!
//! The image RPCs answer `FAILED_PRECONDITION` while images are off (ADR-0103) and `ReopenAsk`
//! answers `UNIMPLEMENTED`; the paths are classified in `auth` and in the `FleetService` router.

use std::time::Duration;

use fleet_core::ask::{
    AskKind, AskSpec, AskState, MAX_IDEMPOTENCY_KEY_BYTES, MAX_POLL_WAIT_S, Outcome,
};
use fleet_proto::v1::fleet_ask_worker_server::FleetAskWorker;
use fleet_proto::v1::fleet_asks_server::FleetAsks;
use fleet_proto::v1::{
    AnswerAskReply, AnswerAskRequest, AskKind as WireKind, AskState as WireState, AskSummary,
    AskVersion, GetAskImageReply, GetAskImageRequest, GetAskReply, GetAskRequest, ListAsksReply,
    ListAsksRequest, PollAskReply, PollAskRequest, PutAskImageChunk, PutAskImageReply,
    ReopenAskReply, ReopenAskRequest, SubmitAskReply, SubmitAskRequest,
};
use tonic::{Request, Response, Status, Streaming};

use super::FleetService;
use crate::ask::{AskRow, AskStoreError, Asks, JobLease};
use crate::auth::{BoxCaller, Caller, Credential};

/// `UNIMPLEMENTED` text of `ReopenAsk`.
const REOPEN_NOT_BUILT: &str = "reopening an ask is not built yet";

/// `PERMISSION_DENIED` text when a worker RPC has no per-Box token.
const ASK_WORKER_NEEDS_BOX_TOKEN: &str = "a box token is required for asks";

/// `INVALID_ARGUMENT` text for a bad idempotency key.
const ASK_KEY_INVALID: &str = "idempotency key is not valid";

/// `INVALID_ARGUMENT` text for a bad id or attempt.
const ASK_ID_INVALID: &str = "ask request is not valid";

/// `INVALID_ARGUMENT` text for a page token that is not one this server issued.
const ASK_PAGE_TOKEN_INVALID: &str = "page token is not valid";

/// `FAILED_PRECONDITION` text when a plan lacks an answer to an embedded decision.
const ASK_NEEDS_ANSWERS: &str = "plan has unanswered decisions";

/// `INVALID_ARGUMENT` text when an embedded decision gets an outcome other than a pick.
const ASK_CHILD_PICK_ONLY: &str = "an embedded decision takes a pick only";

/// `INTERNAL` text when a stored ask does not parse.
const ASK_STORE_FAILED: &str = "ask store error";

const DEFAULT_PAGE: u32 = 50;
const MAX_PAGE: u32 = 100;
const MAX_ID_BYTES: usize = 64;

fn status_of(err: &AskStoreError) -> Status {
    match err {
        AskStoreError::Lease => Status::permission_denied(fleet_proto::ERR_LEASE_MISMATCH),
        AskStoreError::NotFound => Status::not_found(fleet_proto::ERR_ASK_NOT_FOUND),
        AskStoreError::Stale => Status::failed_precondition(fleet_proto::ERR_ASK_STALE),
        AskStoreError::Limit => Status::resource_exhausted(fleet_proto::ERR_ASK_LIMIT),
        AskStoreError::RerollCap => Status::failed_precondition(fleet_proto::ERR_ASK_REROLL_CAP),
        AskStoreError::NeedsAnswers => Status::failed_precondition(ASK_NEEDS_ANSWERS),
        AskStoreError::ChildOutcome => Status::invalid_argument(ASK_CHILD_PICK_ONLY),
        AskStoreError::Db(_) => {
            tracing::error!(%err, "ask storage failed");
            Status::unavailable("storage unavailable")
        }
        _ => {
            tracing::error!(%err, "ask row malformed");
            Status::internal(ASK_STORE_FAILED)
        }
    }
}

fn images_off<T>() -> Result<Response<T>, Status> {
    Err(Status::failed_precondition(
        fleet_proto::ERR_ASK_IMAGES_DISABLED,
    ))
}

fn box_caller<T>(request: &Request<T>) -> Result<BoxCaller, Status> {
    request
        .extensions()
        .get::<BoxCaller>()
        .cloned()
        .ok_or_else(|| Status::permission_denied(ASK_WORKER_NEEDS_BOX_TOKEN))
}

fn user_of<T>(request: &Request<T>) -> Result<i64, Status> {
    request
        .extensions()
        .get::<Caller>()
        .filter(|_| {
            request.extensions().get::<Credential>() != Some(&Credential::SharedClientToken)
        })
        .map(|caller| caller.user_id)
        .ok_or_else(|| Status::permission_denied(crate::auth::ASKS_NEED_USER_TOKEN))
}

fn attempt_of(attempt: u32) -> Result<i32, Status> {
    i32::try_from(attempt).map_err(|_| Status::invalid_argument(ASK_ID_INVALID))
}

fn id_ok(id: &str) -> Result<(), Status> {
    if id.is_empty() || id.len() > MAX_ID_BYTES {
        Err(Status::invalid_argument(ASK_ID_INVALID))
    } else {
        Ok(())
    }
}

fn wire_state(state: AskState) -> WireState {
    match state {
        AskState::Open => WireState::Open,
        AskState::Rerolling => WireState::Rerolling,
        AskState::Answered => WireState::Answered,
        AskState::Dismissed => WireState::Dismissed,
        AskState::Expired => WireState::Expired,
        AskState::Cancelled => WireState::Cancelled,
    }
}

fn core_state(state: i32) -> Option<AskState> {
    match WireState::try_from(state).ok()? {
        WireState::Open => Some(AskState::Open),
        WireState::Rerolling => Some(AskState::Rerolling),
        WireState::Answered => Some(AskState::Answered),
        WireState::Dismissed => Some(AskState::Dismissed),
        WireState::Expired => Some(AskState::Expired),
        WireState::Cancelled => Some(AskState::Cancelled),
        WireState::Unspecified => None,
    }
}

fn summary_of(row: AskRow) -> AskSummary {
    AskSummary {
        ask_id: row.ask_id,
        job_id: row.job_id,
        kind: match row.kind {
            AskKind::Decision => WireKind::Decision,
            AskKind::Plan => WireKind::Plan,
        }
        .into(),
        state: wire_state(row.state).into(),
        version: row.version,
        reroll_count: row.reroll_count,
        parent_ask_id: row.parent_ask_id,
        created_at_unix: row.created_at_unix,
        expires_at_unix: row.expires_at_unix,
        title: row.title,
    }
}

impl FleetService {
    fn asks(&self) -> Asks {
        Asks::new(self.store.pool().clone())
    }
}

#[tonic::async_trait]
impl FleetAskWorker for FleetService {
    async fn submit_ask(
        &self,
        request: Request<SubmitAskRequest>,
    ) -> Result<Response<SubmitAskReply>, Status> {
        let bound = box_caller(&request)?;
        let message = request.get_ref();
        bound.require_box(&message.r#box)?;
        if message.idempotency_key.is_empty()
            || message.idempotency_key.len() > MAX_IDEMPOTENCY_KEY_BYTES
        {
            return Err(Status::invalid_argument(ASK_KEY_INVALID));
        }
        id_ok(&message.job_id)?;
        let attempt = attempt_of(message.attempt)?;
        let spec = AskSpec::from_json(message.spec_json.as_bytes(), &self.work_redactor)
            .map_err(|err| Status::invalid_argument(err.to_string()))?;
        let canonical = String::from_utf8(
            spec.to_canonical_json()
                .map_err(|err| Status::invalid_argument(err.to_string()))?,
        )
        .map_err(|_| Status::internal(ASK_STORE_FAILED))?;
        let lease = JobLease {
            job_id: &message.job_id,
            attempt,
            box_name: &bound.box_name,
            user_id: bound.user_id,
        };
        let asks = self.asks();
        let submitted = match &message.ask_id {
            Some(ask_id) => {
                id_ok(ask_id)?;
                asks.submit_next(lease, &message.idempotency_key, ask_id, &spec, &canonical)
                    .await
            }
            None => {
                asks.submit(lease, &message.idempotency_key, &spec, &canonical)
                    .await
            }
        }
        .map_err(|err| status_of(&err))?;
        if !submitted.replayed
            && let Some(push) = &self.push
        {
            push.sender().notify(bound.user_id);
        }
        Ok(Response::new(SubmitAskReply {
            ask_id: submitted.ask_id,
            version: submitted.version,
            expires_at_unix: submitted.expires_at_unix,
        }))
    }

    async fn put_ask_image(
        &self,
        request: Request<Streaming<PutAskImageChunk>>,
    ) -> Result<Response<PutAskImageReply>, Status> {
        box_caller(&request)?;
        images_off()
    }

    async fn poll_ask(
        &self,
        request: Request<PollAskRequest>,
    ) -> Result<Response<PollAskReply>, Status> {
        let bound = box_caller(&request)?;
        let message = request.get_ref();
        bound.require_box(&message.r#box)?;
        id_ok(&message.job_id)?;
        id_ok(&message.ask_id)?;
        let lease = JobLease {
            job_id: &message.job_id,
            attempt: attempt_of(message.attempt)?,
            box_name: &bound.box_name,
            user_id: bound.user_id,
        };
        let wait = Duration::from_secs(u64::from(message.wait_s.min(MAX_POLL_WAIT_S)));
        let polled = self
            .asks()
            .poll(lease, &message.ask_id, message.version, wait)
            .await
            .map_err(|err| status_of(&err))?;
        Ok(Response::new(PollAskReply {
            state: wire_state(polled.state).into(),
            version: polled.version,
            outcome_json: polled.outcome_json,
        }))
    }
}

#[tonic::async_trait]
impl FleetAsks for FleetService {
    async fn list_asks(
        &self,
        request: Request<ListAsksRequest>,
    ) -> Result<Response<ListAsksReply>, Status> {
        let user = user_of(&request)?;
        let message = request.get_ref();
        let states = message
            .states
            .iter()
            .map(|state| core_state(*state))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Status::invalid_argument(ASK_ID_INVALID))?;
        let limit = match message.page_size {
            0 => DEFAULT_PAGE,
            size => size.min(MAX_PAGE),
        };
        let before = if message.page_token.is_empty() {
            None
        } else {
            Some(
                message
                    .page_token
                    .parse::<i64>()
                    .map_err(|_| Status::invalid_argument(ASK_PAGE_TOKEN_INVALID))?,
            )
        };
        let page = self
            .asks()
            .list(user, &states, message.job_id.as_deref(), limit, before)
            .await
            .map_err(|err| status_of(&err))?;
        Ok(Response::new(ListAsksReply {
            asks: page.asks.into_iter().map(summary_of).collect(),
            next_page_token: page
                .next_before_seq
                .map(|seq| seq.to_string())
                .unwrap_or_default(),
        }))
    }

    async fn get_ask(
        &self,
        request: Request<GetAskRequest>,
    ) -> Result<Response<GetAskReply>, Status> {
        let user = user_of(&request)?;
        id_ok(&request.get_ref().ask_id)?;
        let detail = self
            .asks()
            .get(user, &request.get_ref().ask_id)
            .await
            .map_err(|err| status_of(&err))?;
        let decided_by = detail.ask.decided_by.clone();
        Ok(Response::new(GetAskReply {
            ask: Some(summary_of(detail.ask)),
            versions: detail
                .versions
                .into_iter()
                .map(|version| AskVersion {
                    version: version.version,
                    spec_json: version.spec_json,
                    outcome_json: version.outcome_json,
                    created_at_unix: version.created_at_unix,
                    images: Vec::new(),
                })
                .collect(),
            children: detail.children.into_iter().map(summary_of).collect(),
            decided_by,
        }))
    }

    async fn answer_ask(
        &self,
        request: Request<AnswerAskRequest>,
    ) -> Result<Response<AnswerAskReply>, Status> {
        let user = user_of(&request)?;
        let message = request.get_ref();
        id_ok(&message.ask_id)?;
        let asks = self.asks();
        let target = asks
            .answer_target(user, &message.ask_id)
            .await
            .map_err(|err| status_of(&err))?;
        if target.version != message.version {
            return Err(status_of(&AskStoreError::Stale));
        }
        let spec = AskSpec::from_json(target.spec_json.as_bytes(), &self.work_redactor)
            .map_err(|_| Status::internal(ASK_STORE_FAILED))?;
        let outcome =
            Outcome::from_json(message.outcome_json.as_bytes(), &spec, &self.work_redactor)
                .map_err(|err| Status::invalid_argument(err.to_string()))?;
        let state = asks
            .answer(
                user,
                &message.ask_id,
                message.version,
                &spec,
                outcome,
                &self.work_redactor,
            )
            .await
            .map_err(|err| status_of(&err))?;
        Ok(Response::new(AnswerAskReply {
            state: wire_state(state).into(),
        }))
    }

    async fn reopen_ask(
        &self,
        _request: Request<ReopenAskRequest>,
    ) -> Result<Response<ReopenAskReply>, Status> {
        Err(Status::unimplemented(REOPEN_NOT_BUILT))
    }

    async fn get_ask_image(
        &self,
        request: Request<GetAskImageRequest>,
    ) -> Result<Response<GetAskImageReply>, Status> {
        user_of(&request)?;
        images_off()
    }
}
