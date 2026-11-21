//! The `FleetIdentity` handler: who the caller is.
//!
//! The reply is built from the [`Caller`] and [`Credential`] the auth layer resolved. Every query
//! is keyed on the caller's own user id, and no token value is read or returned.

use fleet_proto::v1::fleet_identity_server::FleetIdentity;
use fleet_proto::v1::{AuthKind, WhoAmIReply, WhoAmIRequest};
use tonic::{Request, Response, Status};

use super::{FleetService, require_user};
use crate::auth::Credential;

fn storage(what: &str, err: &dyn std::fmt::Display) -> Status {
    tracing::error!(%err, "{what} lookup failed");
    Status::unavailable("storage unavailable")
}

#[tonic::async_trait]
impl FleetIdentity for FleetService {
    async fn who_am_i(
        &self,
        request: Request<WhoAmIRequest>,
    ) -> Result<Response<WhoAmIReply>, Status> {
        let user_id = require_user(&request)?;
        let is_admin = request
            .extensions()
            .get::<crate::auth::Caller>()
            .is_some_and(|caller| caller.is_admin);
        let credential = request
            .extensions()
            .get::<Credential>()
            .copied()
            .ok_or_else(|| Status::internal("credential missing"))?;
        let username = self
            .users()
            .username(user_id)
            .await
            .map_err(|err| storage("user", &err))?
            .ok_or_else(|| Status::unauthenticated(crate::auth::BEARER_INVALID))?;
        let capabilities = self
            .capabilities
            .held_by(user_id)
            .await
            .map_err(|err| storage("capability", &err))?;
        let (auth_kind, token) = match credential {
            Credential::SharedClientToken => (AuthKind::SharedClientToken, None),
            Credential::Session => (AuthKind::Session, None),
            Credential::ApiToken { token_id } => {
                let row = self
                    .users()
                    .list_api_tokens(user_id)
                    .await
                    .map_err(|err| storage("token", &err))?
                    .into_iter()
                    .find(|row| row.id == token_id)
                    .ok_or_else(|| Status::unauthenticated(crate::auth::BEARER_INVALID))?;
                (AuthKind::ApiToken, Some(row))
            }
        };
        let (token_id, token_label, token_created_at, token_expires_at) =
            token.map_or((0, String::new(), String::new(), String::new()), |row| {
                (
                    row.id,
                    row.label,
                    row.created_at,
                    row.expires_at.unwrap_or_default(),
                )
            });
        Ok(Response::new(WhoAmIReply {
            user_id,
            username,
            is_admin,
            capabilities,
            auth_kind: auth_kind as i32,
            token_id,
            token_label,
            token_created_at,
            token_expires_at,
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
        }))
    }
}
