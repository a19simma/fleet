//! The `FleetLogins` RPCs (ADR-0094): fleetd reports the state of a Claude login, a User lists
//! theirs.
//!
//! `ReportLogin` needs a per-Box token ([`BoxCaller`]); a request without one, such as the shared
//! box token, is refused. The owner is the token's user, and [`Logins::report`] refuses a box that
//! user does not own. The request carries no user and no box. Every refusal carries a fixed
//! message: no client value reaches a status.

use fleet_core::{LoginName, MAX_LOGIN_SYNC_NAMES};
use fleet_proto::v1::fleet_logins_server::FleetLogins;
use fleet_proto::v1::{
    ClaudeLoginInfo, FanoutMode, FanoutTargetInfo, ListLoginFanoutReply, ListLoginFanoutRequest,
    ListLoginsReply, ListLoginsRequest, LoginAuth, LoginFanoutInfo, LoginState,
    PlanLoginRemovalReply, PlanLoginRemovalRequest, RemoveLoginReply, RemoveLoginRequest,
    ReportLoginRequest, SetLoginCapRequest, SetLoginModeRequest, SyncLoginsReply,
    SyncLoginsRequest,
};
use tonic::{Request, Response, Status};

use super::FleetService;
use super::login_remove::RemoveError;
use crate::auth::{BoxCaller, Caller, Credential};
use crate::cred::logins::{
    LoginAuthKind, LoginError, LoginRow, LoginStateKind, LoginUsage, Logins, MAX_EXPIRES_MS,
};

/// `PERMISSION_DENIED` text when the request has no per-Box token or the box is not the token
/// user's.
pub const LOGIN_BOX_NOT_OWNED: &str = "a box token of the box's owner is required";

/// `PERMISSION_DENIED` text when `ListLogins` has no per-user token.
pub const LOGINS_NEED_USER_TOKEN: &str = crate::auth::LOGINS_NEED_USER_TOKEN;

/// `RESOURCE_EXHAUSTED` text when the user already holds the most logins.
pub const LOGIN_CAP_REACHED: &str = "login limit reached";

/// `ALREADY_EXISTS` text when a pending report names an existing login.
pub const LOGIN_NAME_TAKEN: &str = "login name already exists";

/// `INVALID_ARGUMENT` text for a bad login name.
pub const LOGIN_NAME_INVALID: &str = "login name is not valid";

/// `INVALID_ARGUMENT` text for an unspecified or unknown state.
pub const LOGIN_STATE_INVALID: &str = "login state is not valid";

/// `INVALID_ARGUMENT` text for an expiry past [`MAX_EXPIRES_MS`].
pub const LOGIN_EXPIRY_INVALID: &str = "login expiry is not valid";

/// `NOT_FOUND` text when the user has no login of the removed name.
pub const LOGIN_NOT_FOUND: &str = "login not found";

/// `FAILED_PRECONDITION` text when `RemoveLogin` finds a queued or running Job of the login.
pub const LOGIN_ACTIVE_JOBS: &str = "login has queued or running jobs";

/// `ABORTED` text when a Job of the login started after its files were already deleted on some
/// boxes. The row stays and the login takes Jobs again.
pub const LOGIN_ACTIVE_LATE: &str =
    "a job started during the removal: files may already be deleted, the login stays";

/// `DATA_LOSS` text when the store failed after some boxes deleted their files.
pub const LOGIN_STORE_LATE: &str = "login store error: files may already be deleted";

/// `INVALID_ARGUMENT` text for a `RemoveLogin` without `confirm`.
pub const LOGIN_CONFIRM_NEEDED: &str = fleet_proto::ERR_LOGIN_CONFIRM_NEEDED;

/// `ABORTED` text when another removal of the same login is running.
pub const LOGIN_REMOVAL_RUNNING: &str = "another removal of this login is running";

/// `INVALID_ARGUMENT` text for a cap outside 1 to `MAX_LOGIN_JOBS`.
pub const LOGIN_CAP_INVALID: &str = "login job cap must be 1 to 8";

/// `FAILED_PRECONDITION` text for a cap above 1 on an interactive login without `force`.
pub const LOGIN_OAUTH_CAP: &str =
    "an interactive login runs one job at a time unless the cap is forced";

/// `INTERNAL` text when the login store fails.
pub const LOGIN_STORE_FAILED: &str = "login store error";

fn remove_status(error: RemoveError) -> Status {
    match error {
        RemoveError::NotFound => Status::not_found(LOGIN_NOT_FOUND),
        RemoveError::Active => Status::failed_precondition(LOGIN_ACTIVE_JOBS),
        RemoveError::ActiveLate => Status::aborted(LOGIN_ACTIVE_LATE),
        RemoveError::Running => Status::aborted(LOGIN_REMOVAL_RUNNING),
        RemoveError::Storage => Status::internal(LOGIN_STORE_FAILED),
        RemoveError::StorageLate => Status::data_loss(LOGIN_STORE_LATE),
    }
}

fn status_of(err: LoginError) -> Status {
    match err {
        LoginError::NotOwner => Status::permission_denied(LOGIN_BOX_NOT_OWNED),
        LoginError::CapReached => Status::resource_exhausted(LOGIN_CAP_REACHED),
        LoginError::NameTaken => Status::already_exists(LOGIN_NAME_TAKEN),
        LoginError::NotFound => Status::not_found(LOGIN_NOT_FOUND),
        LoginError::CapInvalid => Status::invalid_argument(LOGIN_CAP_INVALID),
        LoginError::OauthCap => Status::failed_precondition(LOGIN_OAUTH_CAP),
        _ => Status::internal(LOGIN_STORE_FAILED),
    }
}

fn state_of(state: i32) -> Result<LoginStateKind, Status> {
    match LoginState::try_from(state) {
        Ok(LoginState::Pending) => Ok(LoginStateKind::Pending),
        Ok(LoginState::Ready) => Ok(LoginStateKind::Ready),
        Ok(LoginState::AuthFailed) => Ok(LoginStateKind::AuthFailed),
        Ok(LoginState::Unreadable) => Ok(LoginStateKind::Unreadable),
        _ => Err(Status::invalid_argument(LOGIN_STATE_INVALID)),
    }
}

const fn wire_state(state: LoginStateKind) -> LoginState {
    match state {
        LoginStateKind::Pending => LoginState::Pending,
        LoginStateKind::Ready => LoginState::Ready,
        LoginStateKind::AuthFailed => LoginState::AuthFailed,
        LoginStateKind::Unreadable => LoginState::Unreadable,
    }
}

fn auth_of(auth: i32) -> Option<LoginAuthKind> {
    match LoginAuth::try_from(auth) {
        Ok(LoginAuth::Token) => Some(LoginAuthKind::Token),
        Ok(LoginAuth::Oauth) => Some(LoginAuthKind::Oauth),
        _ => None,
    }
}

const fn wire_auth(auth: LoginAuthKind) -> LoginAuth {
    match auth {
        LoginAuthKind::Token => LoginAuth::Token,
        LoginAuthKind::Oauth => LoginAuth::Oauth,
    }
}

fn info_of(row: LoginRow) -> ClaudeLoginInfo {
    with_usage(row, None)
}

fn with_usage(row: LoginRow, usage: Option<&LoginUsage>) -> ClaudeLoginInfo {
    ClaudeLoginInfo {
        active_jobs: usage.map_or(0, |u| u.active_jobs),
        running_jobs: usage.map_or(0, |u| u.running_jobs),
        max_jobs: row.max_jobs,
        login_auth: wire_auth(row.auth).into(),
        limited_until_ms: row.limited_until_ms,
        jobs_24h: usage.map_or(0, |u| u.jobs_24h),
        tokens_24h: usage.map_or(0, |u| u.tokens_24h),
        cost_24h_usd: usage.map_or(0.0, |u| u.cost_24h_usd),
        name: row.name,
        state: wire_state(row.state).into(),
        created_at_ms: row.created_at_ms,
        last_checked_at_ms: row.last_checked_at_ms,
        expires_at_ms: row.expires_at_ms,
    }
}

fn user_of<T>(request: &Request<T>) -> Result<i64, Status> {
    request
        .extensions()
        .get::<Caller>()
        .filter(|_| {
            request.extensions().get::<Credential>() != Some(&Credential::SharedClientToken)
        })
        .map(|caller| caller.user_id)
        .ok_or_else(|| Status::permission_denied(LOGINS_NEED_USER_TOKEN))
}

#[tonic::async_trait]
impl FleetLogins for FleetService {
    async fn report_login(
        &self,
        request: Request<ReportLoginRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        let bound = request
            .extensions()
            .get::<BoxCaller>()
            .cloned()
            .ok_or_else(|| Status::permission_denied(LOGIN_BOX_NOT_OWNED))?;
        let message = request.get_ref();
        let name = LoginName::new(&message.name)
            .map_err(|_| Status::invalid_argument(LOGIN_NAME_INVALID))?;
        let state = state_of(message.state)?;
        if message.expires_at_ms.is_some_and(|ms| ms > MAX_EXPIRES_MS) {
            return Err(Status::invalid_argument(LOGIN_EXPIRY_INVALID));
        }
        let mode = FanoutMode::try_from(message.fanout_mode).unwrap_or(FanoutMode::Unspecified);
        if mode == FanoutMode::InteractiveFanout {
            if !self.login_fanout_running() {
                return Err(Status::failed_precondition(crate::fanout::FANOUT_OFF));
            }
            if !bound.box_name.starts_with("sbx-") {
                return Err(Status::failed_precondition(
                    crate::fanout::FANOUT_NEEDS_MANAGED_BOX,
                ));
            }
        }
        let logins = Logins::new(self.store.pool().clone());
        let before = logins.list(bound.user_id).await.ok().map(|rows| {
            rows.into_iter()
                .find(|row| row.name == name.as_str())
                .map(|row| row.state.as_str())
        });
        tracing::info!(
            login = name.as_str(),
            state = state.as_str(),
            box_name = bound.box_name.as_str(),
            "login report received"
        );
        let row = logins
            .report_authed(
                bound.user_id,
                &bound.box_name,
                &name,
                state,
                message.expires_at_ms,
                auth_of(message.login_auth),
            )
            .await
            .map_err(status_of)?;
        let fanout = crate::fanout::FanoutStore::new(self.store.pool().clone());
        let stored = match mode {
            FanoutMode::InteractiveFanout => fanout
                .enable(bound.user_id, &name, &bound.box_name)
                .await
                .map(drop),
            FanoutMode::SetupToken => fanout.disable(bound.user_id, &name).await,
            FanoutMode::Unspecified => Ok(()),
        };
        stored.map_err(|_| Status::internal(LOGIN_STORE_FAILED))?;
        if let Some(before) = before.filter(|before| *before != Some(state.as_str())) {
            tracing::info!(
                login = name.as_str(),
                from = before.unwrap_or("none"),
                to = state.as_str(),
                "login state changed"
            );
        }
        Ok(Response::new(info_of(row)))
    }

    async fn list_logins(
        &self,
        request: Request<ListLoginsRequest>,
    ) -> Result<Response<ListLoginsReply>, Status> {
        let user = user_of(&request)?;
        let logins = Logins::new(self.store.pool().clone());
        let rows = logins.list(user).await.map_err(status_of)?;
        let usage = logins.usage(user).await.map_err(status_of)?;
        let default_login = logins
            .default_login(user)
            .await
            .map_err(status_of)?
            .unwrap_or_default();
        Ok(Response::new(ListLoginsReply {
            logins: rows
                .into_iter()
                .map(|row| {
                    let figures = usage.iter().find(|u| u.name == row.name);
                    with_usage(row, figures)
                })
                .collect(),
            default_login,
        }))
    }

    async fn sync_logins(
        &self,
        request: Request<SyncLoginsRequest>,
    ) -> Result<Response<SyncLoginsReply>, Status> {
        let bound = request
            .extensions()
            .get::<BoxCaller>()
            .cloned()
            .ok_or_else(|| Status::permission_denied(LOGIN_BOX_NOT_OWNED))?;
        let present = request
            .get_ref()
            .names
            .iter()
            .map(|name| LoginName::new(name))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| Status::invalid_argument(LOGIN_NAME_INVALID))?;
        if present.len() > MAX_LOGIN_SYNC_NAMES {
            return Err(Status::invalid_argument(LOGIN_NAME_INVALID));
        }
        let removed = Logins::new(self.store.pool().clone())
            .sync(bound.user_id, &bound.box_name, &present)
            .await
            .map_err(status_of)?;
        if removed > 0 {
            tracing::info!(removed, "logins gone from the box directory");
        }
        Ok(Response::new(SyncLoginsReply {
            removed: u32::try_from(removed).unwrap_or(u32::MAX),
        }))
    }

    async fn remove_login(
        &self,
        request: Request<RemoveLoginRequest>,
    ) -> Result<Response<RemoveLoginReply>, Status> {
        let user = user_of(&request)?;
        let name = LoginName::new(&request.get_ref().name)
            .map_err(|_| Status::invalid_argument(LOGIN_NAME_INVALID))?;
        let message = request.get_ref();
        if !message.confirm {
            return Err(Status::invalid_argument(LOGIN_CONFIRM_NEEDED));
        }
        let outcome = super::login_remove::run(
            self.store.pool(),
            self.shell.as_ref(),
            user,
            &name,
            message.force,
        )
        .await
        .map_err(remove_status)?;
        Ok(Response::new(RemoveLoginReply {
            boxes: outcome.boxes,
            kept: outcome.kept,
            removed: outcome.removed,
        }))
    }

    async fn plan_login_removal(
        &self,
        request: Request<PlanLoginRemovalRequest>,
    ) -> Result<Response<PlanLoginRemovalReply>, Status> {
        let user = user_of(&request)?;
        let name = LoginName::new(&request.get_ref().name)
            .map_err(|_| Status::invalid_argument(LOGIN_NAME_INVALID))?;
        let boxes = super::login_remove::plan(self.store.pool(), user, &name)
            .await
            .map_err(remove_status)?;
        Ok(Response::new(PlanLoginRemovalReply { boxes }))
    }

    async fn set_login_cap(
        &self,
        request: Request<SetLoginCapRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        let user = user_of(&request)?;
        let message = request.get_ref();
        let name = LoginName::new(&message.name)
            .map_err(|_| Status::invalid_argument(LOGIN_NAME_INVALID))?;
        Logins::new(self.store.pool().clone())
            .set_cap(user, &name, message.max_jobs, message.force)
            .await
            .map(|row| Response::new(info_of(row)))
            .map_err(status_of)
    }

    async fn set_login_mode(
        &self,
        request: Request<SetLoginModeRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        let user = user_of(&request)?;
        let message = request.get_ref();
        let name = LoginName::new(&message.name)
            .map_err(|_| Status::invalid_argument(LOGIN_NAME_INVALID))?;
        let Ok(mode @ (FanoutMode::SetupToken | FanoutMode::InteractiveFanout)) =
            FanoutMode::try_from(message.mode)
        else {
            return Err(Status::invalid_argument(crate::fanout::LOGIN_MODE_INVALID));
        };
        let fanout = crate::fanout::FanoutStore::new(self.store.pool().clone());
        let login_box = fanout
            .login_box_of(user, &name)
            .await
            .map_err(|_| Status::internal(LOGIN_STORE_FAILED))?
            .ok_or_else(|| Status::not_found(LOGIN_NOT_FOUND))?;
        let stored = if mode == FanoutMode::InteractiveFanout {
            if !self.login_fanout_running() {
                return Err(Status::failed_precondition(crate::fanout::FANOUT_OFF));
            }
            let enabled = match login_box {
                Some(box_name) if box_name.starts_with("sbx-") => {
                    fanout.enable(user, &name, &box_name).await
                }
                _ => Ok(false),
            };
            match enabled {
                Ok(true) => Ok(()),
                Ok(false) => {
                    return Err(Status::failed_precondition(
                        crate::fanout::FANOUT_NEEDS_MANAGED_BOX,
                    ));
                }
                Err(error) => Err(error),
            }
        } else {
            fanout.disable(user, &name).await
        };
        stored.map_err(|_| Status::internal(LOGIN_STORE_FAILED))?;
        tracing::info!(login = name.as_str(), "login mode set");
        let row = Logins::new(self.store.pool().clone())
            .list(user)
            .await
            .map_err(status_of)?
            .into_iter()
            .find(|row| row.name == name.as_str())
            .ok_or_else(|| Status::not_found(LOGIN_NOT_FOUND))?;
        Ok(Response::new(info_of(row)))
    }

    async fn list_login_fanout(
        &self,
        request: Request<ListLoginFanoutRequest>,
    ) -> Result<Response<ListLoginFanoutReply>, Status> {
        let user = user_of(&request)?;
        let ms = |value: i64| u64::try_from(value).unwrap_or(0);
        let logins = crate::fanout::FanoutStore::new(self.store.pool().clone())
            .status(user)
            .await
            .map_err(|_| Status::internal(LOGIN_STORE_FAILED))?
            .into_iter()
            .map(|login| LoginFanoutInfo {
                name: login.name,
                mode: if login.interactive {
                    FanoutMode::InteractiveFanout
                } else {
                    FanoutMode::SetupToken
                }
                .into(),
                login_box: login.login_box.unwrap_or_default(),
                expires_at_ms: login.expires_at_ms.map(ms),
                derive_failures: u32::try_from(login.derive_failures).unwrap_or(0),
                targets: login
                    .targets
                    .into_iter()
                    .map(|target| FanoutTargetInfo {
                        r#box: target.box_name,
                        expires_at_ms: ms(target.expires_at_ms),
                        pushed_at_ms: ms(target.pushed_at_ms),
                    })
                    .collect(),
            })
            .collect();
        Ok(Response::new(ListLoginFanoutReply { logins }))
    }
}
