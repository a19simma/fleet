//! The `FleetOwnBox` and `FleetOwnBoxEnrol` RPCs (ADR-0105, ADR-0106).
//!
//! `FleetOwnBox` is owner scoped. The two `FleetOwnBoxEnrol` paths are anonymous (ADR-0098): the
//! auth layer ignores every credential on them and the handler reads none, only the
//! [`ClientAddr`] the layer sets. The code or token in the body is parsed once in
//! [`crate::own_box`], and every refusal is a fixed message that never echoes input.

use fleet_core::BoxName;
use fleet_proto::v1::fleet_own_box_enrol_server::FleetOwnBoxEnrol;
use fleet_proto::v1::fleet_own_box_server::FleetOwnBox;
use fleet_proto::v1::{
    AddOwnBoxReply, AddOwnBoxRequest, ExchangeOwnBoxCodeReply, ExchangeOwnBoxCodeRequest,
    ListOwnBoxesReply, ListOwnBoxesRequest, OwnBoxInfo, OwnBoxState as WireState,
    RemoveOwnBoxReply, RemoveOwnBoxRequest, RenewOwnBoxTokenReply, RenewOwnBoxTokenRequest,
};
use tonic::{Request, Response, Status};

use super::{FleetService, require_user};
use crate::auth::ClientAddr;
use crate::own_box::{OwnBoxError, OwnBoxLabel, OwnBoxRow, OwnBoxState};

fn status_of(err: &OwnBoxError) -> Status {
    match err {
        OwnBoxError::Refused => Status::permission_denied(err.to_string()),
        OwnBoxError::RateLimited | OwnBoxError::TooManyPending | OwnBoxError::TooManyBoxes => {
            Status::resource_exhausted(err.to_string())
        }
        OwnBoxError::NotFound => Status::not_found(err.to_string()),
        OwnBoxError::Db(_) => {
            tracing::error!("own box storage failed");
            Status::unavailable("storage unavailable")
        }
    }
}

const fn wire_state(state: OwnBoxState) -> WireState {
    match state {
        OwnBoxState::Pending => WireState::Pending,
        OwnBoxState::Enrolled => WireState::Enrolled,
        OwnBoxState::Revoked => WireState::Revoked,
    }
}

fn info_of(row: OwnBoxRow) -> OwnBoxInfo {
    OwnBoxInfo {
        box_name: row.name,
        label: row.label,
        state: wire_state(row.state).into(),
        last_seen_at_unix: row.last_seen_at_unix,
        fleetd_version: row.fleetd_version,
        token_expires_at_unix: row.token_expires_at_unix,
    }
}

fn utf8(secret: &[u8]) -> Result<String, Status> {
    String::from_utf8(secret.to_vec()).map_err(|_| Status::internal("token encoding"))
}

fn addr_of<T>(request: &Request<T>) -> Option<std::net::IpAddr> {
    request
        .extensions()
        .get::<ClientAddr>()
        .and_then(|addr| addr.0)
}

#[tonic::async_trait]
impl FleetOwnBox for FleetService {
    async fn add_own_box(
        &self,
        request: Request<AddOwnBoxRequest>,
    ) -> Result<Response<AddOwnBoxReply>, Status> {
        let user = require_user(&request)?;
        let label = OwnBoxLabel::sanitise(&request.get_ref().label);
        let added = self
            .own_boxes
            .add(user, &label)
            .await
            .map_err(|err| status_of(&err))?;
        Ok(Response::new(AddOwnBoxReply {
            box_name: added.name.to_string(),
            code: utf8(added.code.expose())?,
            code_expires_at_unix: added.code_expires_at_unix,
        }))
    }

    async fn list_own_boxes(
        &self,
        request: Request<ListOwnBoxesRequest>,
    ) -> Result<Response<ListOwnBoxesReply>, Status> {
        let user = require_user(&request)?;
        let rows = self
            .own_boxes
            .list(user)
            .await
            .map_err(|err| status_of(&err))?;
        Ok(Response::new(ListOwnBoxesReply {
            boxes: rows.into_iter().map(info_of).collect(),
        }))
    }

    async fn remove_own_box(
        &self,
        request: Request<RemoveOwnBoxRequest>,
    ) -> Result<Response<RemoveOwnBoxReply>, Status> {
        let user = require_user(&request)?;
        let name = BoxName::new(&request.get_ref().box_name)
            .map_err(|_| status_of(&OwnBoxError::NotFound))?;
        self.own_boxes
            .remove(user, &name)
            .await
            .map_err(|err| status_of(&err))?;
        Ok(Response::new(RemoveOwnBoxReply {}))
    }
}

#[tonic::async_trait]
impl FleetOwnBoxEnrol for FleetService {
    async fn exchange_own_box_code(
        &self,
        request: Request<ExchangeOwnBoxCodeRequest>,
    ) -> Result<Response<ExchangeOwnBoxCodeReply>, Status> {
        let addr = addr_of(&request);
        let issued = self
            .own_boxes
            .exchange(&request.get_ref().code, addr)
            .await
            .map_err(|err| status_of(&err))?;
        tracing::info!(own_box = issued.name.as_str(), "own box enrolled");
        Ok(Response::new(ExchangeOwnBoxCodeReply {
            box_name: issued.name.to_string(),
            box_token: utf8(issued.token.expose())?,
            expires_at_unix: issued.expires_at_unix,
        }))
    }

    async fn renew_own_box_token(
        &self,
        request: Request<RenewOwnBoxTokenRequest>,
    ) -> Result<Response<RenewOwnBoxTokenReply>, Status> {
        let addr = addr_of(&request);
        let issued = self
            .own_boxes
            .renew(&request.get_ref().box_token, addr)
            .await
            .map_err(|err| status_of(&err))?;
        Ok(Response::new(RenewOwnBoxTokenReply {
            box_token: utf8(issued.token.expose())?,
            expires_at_unix: issued.expires_at_unix,
        }))
    }
}
