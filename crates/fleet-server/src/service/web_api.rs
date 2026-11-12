//! Handlers for the RPCs the browser UI calls: the session, boxes page, jobs page and
//! account services.
//!
//! Every handler scopes to the [`Caller`] that `BearerAuth` resolved. An id outside the
//! caller's scope gets the same fixed `NOT_FOUND` as an id that does not exist.

use fleet_proto::v1::fleet_account_server::FleetAccount;
use fleet_proto::v1::fleet_boxes_server::FleetBoxes;
use fleet_proto::v1::fleet_session_server::FleetSession;
use fleet_proto::v1::{
    ApiTokenInfo, BoxPageRow, BoxPageState, CreateApiTokenReply, CreateApiTokenRequest,
    CreateDeviceCodeReply, CreateDeviceCodeRequest, DeletePasskeyReply, DeletePasskeyRequest,
    EndSessionReply, EndSessionRequest, GetSessionReply, GetSessionRequest, JobPageRow, JobState,
    ListApiTokensReply, ListApiTokensRequest, ListBoxesPageReply, ListBoxesPageRequest,
    ListJobsPageReply, ListJobsPageRequest, ListPasskeysReply, ListPasskeysRequest, PasskeyInfo,
    RevokeApiTokenReply, RevokeApiTokenRequest,
};
use tonic::{Request, Response, Status};

use super::{FleetService, caller_of, jobs_error};
use crate::auth::{BrowserSession, Caller, SESSION_REQUIRED};
use crate::cred::users::{ApiTokenLabel, NEW_DEVICE_CODE_TTL_MINUTES, UserError, Users};
use crate::store::boxes_page;
use crate::store::jobs_page::JobsPageFilters;
use crate::store::{job_state, job_state_text};

/// The fixed reason for an API token id the caller does not own or that does not exist.
const TOKEN_NOT_FOUND: &str = "token not found";
/// The fixed reason for a passkey id the caller does not own or that does not exist.
const PASSKEY_NOT_FOUND: &str = "passkey not found";
/// The fixed reason for deleting the caller's only passkey.
const LAST_PASSKEY: &str = "the last passkey cannot be deleted";

fn person<T>(request: &Request<T>) -> Result<i64, Status> {
    caller_of(request).ok_or_else(|| Status::permission_denied(fleet_proto::ERR_NEEDS_USER_TOKEN))
}

fn session<T>(request: &Request<T>) -> Result<(&Caller, &BrowserSession), Status> {
    let extensions = request.extensions();
    match (
        extensions.get::<Caller>(),
        extensions.get::<BrowserSession>(),
    ) {
        (Some(caller), Some(session)) => Ok((caller, session)),
        _ => Err(Status::permission_denied(SESSION_REQUIRED)),
    }
}

fn account_error(err: &UserError, not_found: &'static str) -> Status {
    match err {
        UserError::InvalidLabel => Status::invalid_argument("invalid label"),
        UserError::NotFound => Status::not_found(not_found),
        UserError::LastPasskey => Status::failed_precondition(LAST_PASSKEY),
        other => {
            tracing::error!(%other, "account storage failed");
            Status::unavailable("storage unavailable")
        }
    }
}

fn utf8(secret: &[u8]) -> Result<String, Status> {
    String::from_utf8(secret.to_vec()).map_err(|_| Status::internal("token encoding"))
}

impl FleetService {
    fn users(&self) -> Users {
        Users::new(self.store.pool().clone())
    }
}

#[tonic::async_trait]
impl FleetSession for FleetService {
    async fn get_session(
        &self,
        request: Request<GetSessionRequest>,
    ) -> Result<Response<GetSessionReply>, Status> {
        let (caller, session) = session(&request)?;
        Ok(Response::new(GetSessionReply {
            user_id: caller.user_id,
            username: session.username().to_owned(),
            is_admin: caller.is_admin,
            csrf: utf8(session.csrf())?,
        }))
    }

    async fn end_session(
        &self,
        request: Request<EndSessionRequest>,
    ) -> Result<Response<EndSessionReply>, Status> {
        let (_, session) = session(&request)?;
        self.users()
            .end_session(session.cookie())
            .await
            .map_err(|err| account_error(&err, SESSION_REQUIRED))?;
        Ok(Response::new(EndSessionReply {}))
    }
}

fn box_state(state: boxes_page::BoxPageState) -> BoxPageState {
    match state {
        boxes_page::BoxPageState::Live => BoxPageState::Live,
        boxes_page::BoxPageState::Stale => BoxPageState::Stale,
        boxes_page::BoxPageState::Lost => BoxPageState::Lost,
        boxes_page::BoxPageState::Never => BoxPageState::Never,
    }
}

#[tonic::async_trait]
impl FleetBoxes for FleetService {
    async fn list_boxes_page(
        &self,
        request: Request<ListBoxesPageRequest>,
    ) -> Result<Response<ListBoxesPageReply>, Status> {
        let user_id = person(&request)?;
        let page = self
            .store
            .list_boxes_page(user_id)
            .await
            .map_err(|err| jobs_error(&err))?;
        let rows = page
            .rows
            .into_iter()
            .map(|row| BoxPageRow {
                name: row.name,
                state: box_state(row.state).into(),
                fleetd_version: row.fleetd_version,
                heartbeat_age_s: row.heartbeat_age_s,
                busy: row.busy,
                running_job_id: row.running_job_id,
            })
            .collect();
        Ok(Response::new(ListBoxesPageReply {
            as_of_ms: page.as_of_ms,
            rows,
        }))
    }
}

/// Converts the wire filter of the jobs page into store filters.
///
/// # Errors
///
/// `INVALID_ARGUMENT` for an unknown or unspecified state.
fn jobs_page_filters(request: ListJobsPageRequest) -> Result<JobsPageFilters, Status> {
    let status = match request.state {
        None => None,
        Some(raw) => match JobState::try_from(raw) {
            Ok(JobState::Unspecified) | Err(_) => {
                return Err(Status::invalid_argument("invalid job state"));
            }
            Ok(state) => Some(job_state_text(state).to_owned()),
        },
    };
    Ok(JobsPageFilters {
        status,
        r#box: request.r#box,
        repo: request.repo,
        since_ms: request.since_ms,
        archived: request.archived,
    })
}

pub(super) async fn list_jobs_page(
    service: &FleetService,
    request: Request<ListJobsPageRequest>,
) -> Result<Response<ListJobsPageReply>, Status> {
    let user_id = person(&request)?;
    let filters = jobs_page_filters(request.into_inner())?;
    let rows = service
        .store
        .list_jobs_page(user_id, &filters)
        .await
        .map_err(|err| jobs_error(&err))?;
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        let state = job_state(&row.state).map_err(|err| jobs_error(&err))?;
        jobs.push(JobPageRow {
            job_id: row.job_id,
            state: state.into(),
            r#box: row.r#box,
            repo: row.repo,
            created_ms: row.created_ms,
            finished_ms: row.finished_ms,
            duration_s: row.duration_s,
        });
    }
    Ok(Response::new(ListJobsPageReply { jobs }))
}

#[tonic::async_trait]
impl FleetAccount for FleetService {
    async fn list_api_tokens(
        &self,
        request: Request<ListApiTokensRequest>,
    ) -> Result<Response<ListApiTokensReply>, Status> {
        let user_id = person(&request)?;
        let tokens = self
            .users()
            .list_api_tokens(user_id)
            .await
            .map_err(|err| account_error(&err, TOKEN_NOT_FOUND))?
            .into_iter()
            .map(|row| ApiTokenInfo {
                id: row.id,
                label: row.label,
                created_at: row.created_at,
                revoked: row.revoked,
            })
            .collect();
        Ok(Response::new(ListApiTokensReply { tokens }))
    }

    async fn create_api_token(
        &self,
        request: Request<CreateApiTokenRequest>,
    ) -> Result<Response<CreateApiTokenReply>, Status> {
        let user_id = person(&request)?;
        let label = ApiTokenLabel::new(&request.get_ref().label)
            .map_err(|err| account_error(&err, TOKEN_NOT_FOUND))?;
        let created = self
            .users()
            .create_api_token(user_id, label.as_str())
            .await
            .map_err(|err| account_error(&err, TOKEN_NOT_FOUND))?;
        Ok(Response::new(CreateApiTokenReply {
            id: created.id,
            token: utf8(created.token.expose())?,
        }))
    }

    async fn revoke_api_token(
        &self,
        request: Request<RevokeApiTokenRequest>,
    ) -> Result<Response<RevokeApiTokenReply>, Status> {
        let user_id = person(&request)?;
        self.users()
            .revoke_api_token(user_id, request.get_ref().id)
            .await
            .map_err(|err| account_error(&err, TOKEN_NOT_FOUND))?;
        Ok(Response::new(RevokeApiTokenReply {}))
    }

    async fn list_passkeys(
        &self,
        request: Request<ListPasskeysRequest>,
    ) -> Result<Response<ListPasskeysReply>, Status> {
        let user_id = person(&request)?;
        let passkeys = self
            .users()
            .list_passkeys(user_id)
            .await
            .map_err(|err| account_error(&err, PASSKEY_NOT_FOUND))?
            .into_iter()
            .map(|row| PasskeyInfo {
                id: row.id,
                created_at: row.created,
                last_used_at: row.last_used,
            })
            .collect();
        Ok(Response::new(ListPasskeysReply { passkeys }))
    }

    async fn delete_passkey(
        &self,
        request: Request<DeletePasskeyRequest>,
    ) -> Result<Response<DeletePasskeyReply>, Status> {
        let user_id = person(&request)?;
        self.users()
            .delete_passkey(user_id, request.get_ref().id)
            .await
            .map_err(|err| account_error(&err, PASSKEY_NOT_FOUND))?;
        Ok(Response::new(DeletePasskeyReply {}))
    }

    async fn create_device_code(
        &self,
        request: Request<CreateDeviceCodeRequest>,
    ) -> Result<Response<CreateDeviceCodeReply>, Status> {
        let (caller, session) = session(&request)?;
        let code = self
            .users()
            .new_device_code(caller.user_id, session.cookie())
            .await
            .map_err(|err| match err {
                UserError::NotFound => Status::permission_denied(SESSION_REQUIRED),
                other => account_error(&other, SESSION_REQUIRED),
            })?;
        Ok(Response::new(CreateDeviceCodeReply {
            code: utf8(code.expose())?,
            expires_in_minutes: NEW_DEVICE_CODE_TTL_MINUTES.unsigned_abs(),
        }))
    }
}
