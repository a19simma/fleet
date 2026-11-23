//! The `FleetBoxFacts` RPCs (ADR-0110): fleetd reports a snapshot of its box, a User reads the
//! snapshot of a box they own and an admin reads any box.
//!
//! `ReportBoxFacts` needs a per-Box token ([`BoxCaller`]). The snapshot is validated once, here:
//! the encoded size, the list lengths and every string. Every refusal carries a fixed message, so
//! no reported value reaches a status.

use fleet_core::box_facts::{MAX_FACT_TEXT, MAX_FACT_TOOLS, MAX_FACTS_BYTES, fact_text_ok};
use fleet_core::{LoginName, MAX_LOGIN_SYNC_NAMES};
use fleet_proto::v1::fleet_box_facts_server::FleetBoxFacts;
use fleet_proto::v1::{
    BoxFacts, GetBoxFactsReply, GetBoxFactsRequest, ReportBoxFactsReply, ReportBoxFactsRequest,
    ToolState,
};
use tonic::{Request, Response, Status};
use tonic_prost::prost::Message;

use super::FleetService;
use crate::auth::{BoxCaller, Caller, Credential};
use crate::box_facts::{BoxFactsStore, FactsError};

/// `PERMISSION_DENIED` text when `ReportBoxFacts` has no per-Box token or the box is not the token
/// user's.
pub const FACTS_BOX_NOT_OWNED: &str = "a box token of the box's owner is required";

/// `PERMISSION_DENIED` text when `GetBoxFacts` has no per-user token.
pub const FACTS_NEED_USER_TOKEN: &str = crate::auth::BOX_FACTS_NEED_USER_TOKEN;

/// `INVALID_ARGUMENT` text for a snapshot over the size cap, with a bad string or too many items.
pub const FACTS_INVALID: &str = "box facts are not valid";

/// `INVALID_ARGUMENT` text for a box name that is not a box name.
pub const FACTS_BOX_NAME_INVALID: &str = "box name is not valid";

/// `INVALID_ARGUMENT` text when an empty box name matches several boxes.
pub const FACTS_BOX_NAME_REQUIRED: &str = "name the box, you have more than one";

/// `NOT_FOUND` text for no snapshot, an unknown box and a box of another user.
pub const FACTS_NOT_FOUND: &str = "no box facts for that box";

/// `INTERNAL` text when the store fails.
pub const FACTS_STORE_FAILED: &str = "box facts store error";

fn status_of(err: FactsError) -> Status {
    match err {
        FactsError::NotOwner => Status::permission_denied(FACTS_BOX_NOT_OWNED),
        FactsError::NotFound => Status::not_found(FACTS_NOT_FOUND),
        FactsError::Ambiguous => Status::invalid_argument(FACTS_BOX_NAME_REQUIRED),
        _ => Status::internal(FACTS_STORE_FAILED),
    }
}

fn texts_ok(facts: &BoxFacts) -> bool {
    [
        &facts.fleetd_version,
        &facts.fleetd_build,
        &facts.image_digest,
        &facts.os,
        &facts.kernel,
    ]
    .into_iter()
    .all(|text| fact_text_ok(text))
}

fn tools_ok(facts: &BoxFacts) -> bool {
    facts.tools.len() <= MAX_FACT_TOOLS
        && facts.tools.iter().all(|tool| {
            !tool.name.is_empty()
                && fact_text_ok(&tool.name)
                && fact_text_ok(&tool.path)
                && fact_text_ok(&tool.version)
                && matches!(
                    ToolState::try_from(tool.state),
                    Ok(state) if state != ToolState::Unspecified
                )
        })
}

fn validate(facts: &BoxFacts) -> Result<(), Status> {
    let logins_ok = facts.login_names.len() <= MAX_LOGIN_SYNC_NAMES
        && facts
            .login_names
            .iter()
            .all(|name| LoginName::new(name).is_ok());
    if facts.encoded_len() > MAX_FACTS_BYTES || !texts_ok(facts) || !tools_ok(facts) || !logins_ok {
        return Err(Status::invalid_argument(FACTS_INVALID));
    }
    Ok(())
}

fn valid_box_name(name: &str) -> bool {
    name.is_empty() || (name.len() <= MAX_FACT_TEXT && !name.chars().any(char::is_control))
}

fn user_of<T>(request: &Request<T>) -> Result<Caller, Status> {
    request
        .extensions()
        .get::<Caller>()
        .copied()
        .filter(|_| {
            request.extensions().get::<Credential>() != Some(&Credential::SharedClientToken)
        })
        .ok_or_else(|| Status::permission_denied(FACTS_NEED_USER_TOKEN))
}

#[tonic::async_trait]
impl FleetBoxFacts for FleetService {
    async fn report_box_facts(
        &self,
        request: Request<ReportBoxFactsRequest>,
    ) -> Result<Response<ReportBoxFactsReply>, Status> {
        let bound = request
            .extensions()
            .get::<BoxCaller>()
            .cloned()
            .ok_or_else(|| Status::permission_denied(FACTS_BOX_NOT_OWNED))?;
        let facts = request
            .get_ref()
            .facts
            .as_ref()
            .ok_or_else(|| Status::invalid_argument(FACTS_INVALID))?;
        validate(facts)?;
        BoxFactsStore::new(self.store.pool().clone())
            .put(bound.user_id, &bound.box_name, facts)
            .await
            .map_err(status_of)?;
        Ok(Response::new(ReportBoxFactsReply {}))
    }

    async fn get_box_facts(
        &self,
        request: Request<GetBoxFactsRequest>,
    ) -> Result<Response<GetBoxFactsReply>, Status> {
        let caller = user_of(&request)?;
        let name = request.get_ref().box_name.as_str();
        if !valid_box_name(name) {
            return Err(Status::invalid_argument(FACTS_BOX_NAME_INVALID));
        }
        let store = BoxFactsStore::new(self.store.pool().clone());
        let found = if caller.is_admin && !name.is_empty() {
            store.of_any(name).await
        } else {
            store.of_owner(caller.user_id, name).await
        }
        .map_err(status_of)?;
        Ok(Response::new(GetBoxFactsReply {
            box_name: found.box_name,
            facts: Some(found.facts),
            taken_at_ms: found.taken_at_ms,
        }))
    }
}
