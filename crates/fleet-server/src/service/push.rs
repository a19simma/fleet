//! The `FleetPush` RPCs (ADR-0129, ADR-0104).
//!
//! Every RPC acts for the signed-in person and touches only that person's subscriptions. The
//! endpoint and keys are parsed once, in [`crate::push`], and every refusal is a fixed string:
//! no client value reaches a status.

use fleet_proto::v1::fleet_push_server::FleetPush;
use fleet_proto::v1::{
    ListMyDevicesReply, ListMyDevicesRequest, PushDevice, SubscribeReply, SubscribeRequest,
    UnsubscribeReply, UnsubscribeRequest,
};
use tonic::{Request, Response, Status};

use super::{FleetService, require_user};
use crate::push::{Push, PushEndpoint, PushError, PushKeys};

/// `FAILED_PRECONDITION` text when push is not configured.
const PUSH_OFF: &str = "web push is not configured";

/// The host field when the endpoint did not parse.
const NO_HOST: &str = "-";

fn status_of(err: &PushError) -> Status {
    match err {
        PushError::Endpoint | PushError::Keys => Status::invalid_argument(err.to_string()),
        PushError::Limit => Status::resource_exhausted(err.to_string()),
        PushError::Seal | PushError::Db(_) => {
            tracing::error!("push storage failed");
            Status::unavailable("storage unavailable")
        }
    }
}

fn log_outcome(action: &str, user: i64, host: &str, outcome: Result<&(), &PushError>) {
    match outcome {
        Ok(()) => tracing::info!(action, user, host, result = "ok", "push subscription"),
        Err(err) => {
            tracing::info!(action, user, host, result = %err, "push subscription refused");
        }
    }
}

impl FleetService {
    fn push_service(&self) -> Result<&Push, Status> {
        self.push
            .as_ref()
            .ok_or_else(|| Status::failed_precondition(PUSH_OFF))
    }
}

#[tonic::async_trait]
impl FleetPush for FleetService {
    async fn subscribe(
        &self,
        request: Request<SubscribeRequest>,
    ) -> Result<Response<SubscribeReply>, Status> {
        let user = require_user(&request)?;
        let push = self.push_service()?;
        let message = request.get_ref();
        let endpoint = PushEndpoint::parse(&message.endpoint).map_err(|err| {
            log_outcome("subscribe", user, NO_HOST, Err(&err));
            status_of(&err)
        })?;
        let keys = PushKeys::parse(&message.p256dh, &message.auth).map_err(|err| {
            log_outcome("subscribe", user, endpoint.host(), Err(&err));
            status_of(&err)
        })?;
        let stored = push.store().subscribe(user, &endpoint, &keys).await;
        log_outcome("subscribe", user, endpoint.host(), stored.as_ref());
        stored.map_err(|err| status_of(&err))?;
        Ok(Response::new(SubscribeReply {}))
    }

    async fn unsubscribe(
        &self,
        request: Request<UnsubscribeRequest>,
    ) -> Result<Response<UnsubscribeReply>, Status> {
        let user = require_user(&request)?;
        let push = self.push_service()?;
        let endpoint = PushEndpoint::parse(&request.get_ref().endpoint).map_err(|err| {
            log_outcome("unsubscribe", user, NO_HOST, Err(&err));
            status_of(&err)
        })?;
        let removed = push.store().unsubscribe(user, &endpoint).await;
        log_outcome("unsubscribe", user, endpoint.host(), removed.as_ref());
        removed.map_err(|err| status_of(&err))?;
        Ok(Response::new(UnsubscribeReply {}))
    }

    async fn list_my_devices(
        &self,
        request: Request<ListMyDevicesRequest>,
    ) -> Result<Response<ListMyDevicesReply>, Status> {
        let user = require_user(&request)?;
        let devices = self
            .push_service()?
            .store()
            .devices(user)
            .await
            .map_err(|err| status_of(&err))?;
        Ok(Response::new(ListMyDevicesReply {
            devices: devices
                .into_iter()
                .map(|device| PushDevice {
                    device_id: device.device_id,
                    service_host: device.service_host,
                    created_at_unix: device.created_at_unix,
                })
                .collect(),
        }))
    }
}
