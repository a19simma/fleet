//! The `FleetOwnBox` and `FleetOwnBoxEnrol` RPCs (ADR-0105, ADR-0106).
//!
//! Stubs: every RPC answers `UNIMPLEMENTED` with a fixed message until the own-box lane fills
//! them in. The two `FleetOwnBoxEnrol` paths are anonymous (ADR-0098); the auth layer ignores
//! every credential on them and the handler must read none.

use fleet_proto::v1::fleet_own_box_enrol_server::FleetOwnBoxEnrol;
use fleet_proto::v1::fleet_own_box_server::FleetOwnBox;
use fleet_proto::v1::{
    AddOwnBoxReply, AddOwnBoxRequest, ExchangeOwnBoxCodeReply, ExchangeOwnBoxCodeRequest,
    ListOwnBoxesReply, ListOwnBoxesRequest, RemoveOwnBoxReply, RemoveOwnBoxRequest,
    RenewOwnBoxTokenReply, RenewOwnBoxTokenRequest,
};
use tonic::{Request, Response, Status};

use super::FleetService;

/// `UNIMPLEMENTED` text of every own-box RPC until the own-box lane lands.
const OWN_BOXES_NOT_BUILT: &str = "own boxes are not built yet";

fn not_built<T>() -> Result<Response<T>, Status> {
    Err(Status::unimplemented(OWN_BOXES_NOT_BUILT))
}

#[tonic::async_trait]
impl FleetOwnBox for FleetService {
    async fn add_own_box(
        &self,
        _request: Request<AddOwnBoxRequest>,
    ) -> Result<Response<AddOwnBoxReply>, Status> {
        not_built()
    }

    async fn list_own_boxes(
        &self,
        _request: Request<ListOwnBoxesRequest>,
    ) -> Result<Response<ListOwnBoxesReply>, Status> {
        not_built()
    }

    async fn remove_own_box(
        &self,
        _request: Request<RemoveOwnBoxRequest>,
    ) -> Result<Response<RemoveOwnBoxReply>, Status> {
        not_built()
    }
}

#[tonic::async_trait]
impl FleetOwnBoxEnrol for FleetService {
    async fn exchange_own_box_code(
        &self,
        _request: Request<ExchangeOwnBoxCodeRequest>,
    ) -> Result<Response<ExchangeOwnBoxCodeReply>, Status> {
        not_built()
    }

    async fn renew_own_box_token(
        &self,
        _request: Request<RenewOwnBoxTokenRequest>,
    ) -> Result<Response<RenewOwnBoxTokenReply>, Status> {
        not_built()
    }
}
