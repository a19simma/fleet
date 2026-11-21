//! The `FleetCliLogin` handler (ADR-0097, ADR-0098).
//!
//! Start, poll and exchange are anonymous: the auth layer ignores every credential and sets
//! only the [`ClientAddr`]. Every parser runs at this boundary and every refusal carries a fixed
//! message that never echoes client input.

use fleet_proto::v1::fleet_cli_login_server::FleetCliLogin;
use fleet_proto::v1::{
    CliLoginFlow, CliPollStatus, ExchangeCliLoginReply, ExchangeCliLoginRequest, PollCliLoginReply,
    PollCliLoginRequest, RevokeOwnCliTokenReply, RevokeOwnCliTokenRequest, StartCliLoginReply,
    StartCliLoginRequest,
};
use tonic::{Request, Response, Status};

use super::{FleetService, require_user};
use crate::auth::{ClientAddr, Credential};
use crate::cred::cli_login::{
    AuthCode, Challenge, CliLabel, CliLoginError, ClientKey, LoginState, PollOutcome, PollSecret,
    Port, Verifier,
};
use crate::cred::users::UserError;

fn refusal(err: &CliLoginError) -> Status {
    match err {
        CliLoginError::Invalid => Status::invalid_argument(crate::cred::cli_login::ERR_INVALID),
        CliLoginError::RateLimited | CliLoginError::TooManyAttempts => {
            Status::resource_exhausted(crate::cred::cli_login::ERR_RATE)
        }
        CliLoginError::TooManyTokens => Status::resource_exhausted(crate::cred::cli_login::ERR_CAP),
        CliLoginError::Unavailable => Status::unavailable(crate::cred::cli_login::ERR_UNAVAILABLE),
        CliLoginError::Db(_) => {
            tracing::error!("cli sign-in storage failed");
            Status::unavailable("storage unavailable")
        }
    }
}

fn utf8(secret: &[u8]) -> Result<String, Status> {
    String::from_utf8(secret.to_vec()).map_err(|_| Status::internal("token encoding"))
}

fn secs(value: i32) -> u32 {
    u32::try_from(value).unwrap_or_default()
}

fn clamp_secs(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[tonic::async_trait]
impl FleetCliLogin for FleetService {
    async fn start_cli_login(
        &self,
        request: Request<StartCliLoginRequest>,
    ) -> Result<Response<StartCliLoginReply>, Status> {
        let addr = request
            .extensions()
            .get::<ClientAddr>()
            .copied()
            .unwrap_or(ClientAddr(None));
        let key = ClientKey::new(addr.0);
        let web_origin = self
            .web_origin
            .clone()
            .ok_or_else(|| refusal(&CliLoginError::Unavailable))?;
        let body = request.get_ref();
        let label = CliLabel::sanitize(&body.label);
        let reply = match CliLoginFlow::try_from(body.flow) {
            Ok(CliLoginFlow::Loopback) => {
                let challenge = Challenge::new(&body.code_challenge).map_err(|e| refusal(&e))?;
                let state = LoginState::new(&body.state).map_err(|e| refusal(&e))?;
                let port = Port::new(body.port).map_err(|e| refusal(&e))?;
                let started = self
                    .cli_logins
                    .start_loopback(&challenge, &state, port, &label, &key)
                    .await
                    .map_err(|e| refusal(&e))?;
                StartCliLoginReply {
                    handle: utf8(started.handle.expose())?,
                    expires_in_secs: clamp_secs(started.expires_in_secs),
                    web_origin,
                    ..StartCliLoginReply::default()
                }
            }
            Ok(CliLoginFlow::Device) => {
                let started = self
                    .cli_logins
                    .start_device(&label, &key)
                    .await
                    .map_err(|e| refusal(&e))?;
                StartCliLoginReply {
                    sign_in_code: started.sign_in_code.display(),
                    poll_secret: utf8(started.poll_secret.expose())?,
                    interval_secs: secs(started.interval_secs),
                    expires_in_secs: clamp_secs(started.expires_in_secs),
                    web_origin,
                    ..StartCliLoginReply::default()
                }
            }
            _ => return Err(refusal(&CliLoginError::Invalid)),
        };
        Ok(Response::new(reply))
    }

    async fn poll_cli_login(
        &self,
        request: Request<PollCliLoginRequest>,
    ) -> Result<Response<PollCliLoginReply>, Status> {
        let secret = PollSecret::new(&request.get_ref().poll_secret).map_err(|e| refusal(&e))?;
        let outcome = self
            .cli_logins
            .poll(&secret)
            .await
            .map_err(|e| refusal(&e))?;
        let reply = match outcome {
            PollOutcome::Pending => PollCliLoginReply {
                status: CliPollStatus::Pending.into(),
                ..PollCliLoginReply::default()
            },
            PollOutcome::SlowDown { interval_secs } => PollCliLoginReply {
                status: CliPollStatus::SlowDown.into(),
                interval_secs: secs(interval_secs),
                ..PollCliLoginReply::default()
            },
            PollOutcome::Denied => PollCliLoginReply {
                status: CliPollStatus::Denied.into(),
                ..PollCliLoginReply::default()
            },
            PollOutcome::Approved(token) => PollCliLoginReply {
                status: CliPollStatus::Approved.into(),
                token: utf8(token.token.expose())?,
                token_id: token.id,
                expires_at_ms: token.expires_at_ms,
                ..PollCliLoginReply::default()
            },
            PollOutcome::Invalid => return Err(refusal(&CliLoginError::Invalid)),
        };
        Ok(Response::new(reply))
    }

    async fn exchange_cli_login(
        &self,
        request: Request<ExchangeCliLoginRequest>,
    ) -> Result<Response<ExchangeCliLoginReply>, Status> {
        let body = request.get_ref();
        let code = AuthCode::new(&body.auth_code).map_err(|e| refusal(&e))?;
        let verifier = Verifier::new(&body.code_verifier).map_err(|e| refusal(&e))?;
        let token = self
            .cli_logins
            .exchange(&code, &verifier)
            .await
            .map_err(|e| refusal(&e))?;
        Ok(Response::new(ExchangeCliLoginReply {
            token: utf8(token.token.expose())?,
            token_id: token.id,
            expires_at_ms: token.expires_at_ms,
        }))
    }

    async fn revoke_own_cli_token(
        &self,
        request: Request<RevokeOwnCliTokenRequest>,
    ) -> Result<Response<RevokeOwnCliTokenReply>, Status> {
        let user_id = require_user(&request)?;
        let Some(Credential::ApiToken { token_id }) =
            request.extensions().get::<Credential>().copied()
        else {
            return Err(Status::not_found("token not found"));
        };
        self.cli_logins
            .revoke_own(user_id, token_id)
            .await
            .map_err(|err| match err {
                UserError::NotFound => Status::not_found("token not found"),
                other => {
                    tracing::error!(%other, "cli token revoke failed");
                    Status::unavailable("storage unavailable")
                }
            })?;
        Ok(Response::new(RevokeOwnCliTokenReply {}))
    }
}
