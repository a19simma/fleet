//! F17 `GET /api/account`: the signed-in user's API tokens and passkeys.
//!
//! Copies the fleet-ui account page load: `ListApiTokens` and `ListPasskeys`
//! run at once, and the first failure fails the whole page through
//! [`PageError`](crate::PageError), as `Promise.all` does there. A token row
//! carries its id, label, creation time and revoked flag, never a secret.
//! Status labels and passkey names stay SPA side.

use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::{
    Session, Upstream,
    fleet::v1::{
        ApiTokenInfo, ListApiTokensRequest, ListPasskeysRequest, PasskeyInfo,
        fleet_account_client::FleetAccountClient,
    },
    page_error::call,
    session::no_store,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TokenView {
    id: String,
    label: String,
    created_at: String,
    revoked: bool,
}

impl From<ApiTokenInfo> for TokenView {
    fn from(t: ApiTokenInfo) -> Self {
        Self {
            id: t.id.to_string(),
            label: t.label,
            created_at: t.created_at,
            revoked: t.revoked,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PasskeyView {
    id: String,
    created_at: String,
    last_used_at: Option<String>,
}

impl From<PasskeyInfo> for PasskeyView {
    fn from(p: PasskeyInfo) -> Self {
        Self {
            id: p.id.to_string(),
            created_at: p.created_at,
            last_used_at: p.last_used_at,
        }
    }
}

#[derive(Serialize)]
struct AccountBody {
    tokens: Vec<TokenView>,
    passkeys: Vec<PasskeyView>,
}

pub(crate) async fn account(session: Session, State(upstream): State<Upstream>) -> Response {
    let mut tokens = FleetAccountClient::with_interceptor(upstream.channel(), session.read());
    let mut passkeys = FleetAccountClient::with_interceptor(upstream.channel(), session.read());
    let limit = upstream.call_timeout();
    let joined = tokio::try_join!(
        call(limit, tokens.list_api_tokens(ListApiTokensRequest {})),
        call(limit, passkeys.list_passkeys(ListPasskeysRequest {})),
    );
    let (tokens, passkeys) = match joined {
        Ok(pair) => pair,
        Err(err) => return err.into_response(),
    };
    let body = AccountBody {
        tokens: tokens.tokens.into_iter().map(TokenView::from).collect(),
        passkeys: passkeys
            .passkeys
            .into_iter()
            .map(PasskeyView::from)
            .collect(),
    };
    no_store(Json(body).into_response())
}
