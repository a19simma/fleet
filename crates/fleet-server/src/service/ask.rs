//! The `FleetAskWorker` and `FleetAsks` RPCs (ADR-0101, ADR-0102).
//!
//! Stubs: every RPC answers `UNIMPLEMENTED` with a fixed message until the asks lane fills them
//! in. The two image RPCs answer `FAILED_PRECONDITION` while images are off (ADR-0103). The paths are classified in `auth` and in the `FleetService` router already.

use fleet_proto::v1::fleet_ask_worker_server::FleetAskWorker;
use fleet_proto::v1::fleet_asks_server::FleetAsks;
use fleet_proto::v1::{
    AnswerAskReply, AnswerAskRequest, GetAskImageReply, GetAskImageRequest, GetAskReply,
    GetAskRequest, ListAsksReply, ListAsksRequest, PollAskReply, PollAskRequest, PutAskImageChunk,
    PutAskImageReply, ReopenAskReply, ReopenAskRequest, SubmitAskReply, SubmitAskRequest,
};
use tonic::{Request, Response, Status, Streaming};

use super::FleetService;

/// `UNIMPLEMENTED` text of every ask RPC until the asks lane lands.
const ASKS_NOT_BUILT: &str = "asks are not built yet";

fn images_off<T>() -> Result<Response<T>, Status> {
    Err(Status::failed_precondition(
        fleet_proto::ERR_ASK_IMAGES_DISABLED,
    ))
}

fn not_built<T>() -> Result<Response<T>, Status> {
    Err(Status::unimplemented(ASKS_NOT_BUILT))
}

#[tonic::async_trait]
impl FleetAskWorker for FleetService {
    async fn submit_ask(
        &self,
        _request: Request<SubmitAskRequest>,
    ) -> Result<Response<SubmitAskReply>, Status> {
        not_built()
    }

    async fn put_ask_image(
        &self,
        _request: Request<Streaming<PutAskImageChunk>>,
    ) -> Result<Response<PutAskImageReply>, Status> {
        images_off()
    }

    async fn poll_ask(
        &self,
        _request: Request<PollAskRequest>,
    ) -> Result<Response<PollAskReply>, Status> {
        not_built()
    }
}

#[tonic::async_trait]
impl FleetAsks for FleetService {
    async fn list_asks(
        &self,
        _request: Request<ListAsksRequest>,
    ) -> Result<Response<ListAsksReply>, Status> {
        not_built()
    }

    async fn get_ask(
        &self,
        _request: Request<GetAskRequest>,
    ) -> Result<Response<GetAskReply>, Status> {
        not_built()
    }

    async fn answer_ask(
        &self,
        _request: Request<AnswerAskRequest>,
    ) -> Result<Response<AnswerAskReply>, Status> {
        not_built()
    }

    async fn reopen_ask(
        &self,
        _request: Request<ReopenAskRequest>,
    ) -> Result<Response<ReopenAskReply>, Status> {
        not_built()
    }

    async fn get_ask_image(
        &self,
        _request: Request<GetAskImageRequest>,
    ) -> Result<Response<GetAskImageReply>, Status> {
        images_off()
    }
}
