//! Websocket echo with Origin allowlist and session cookie checks.

use std::sync::Arc;

use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};

const COOKIE_NAME: &str = "session";

/// The accepted session value was empty.
#[derive(Debug)]
pub struct InvalidPolicy;

impl std::fmt::Display for InvalidPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session value must be non-empty")
    }
}

impl std::error::Error for InvalidPolicy {}

/// Who may open `/ws`.
#[derive(Clone)]
pub struct WsPolicy {
    origins: Arc<[String]>,
    session: Arc<str>,
}

impl WsPolicy {
    /// Accept `origins` exactly and `session` as the `session` cookie value.
    pub fn new(origins: Vec<String>, session: String) -> Result<Self, InvalidPolicy> {
        if session.is_empty() {
            return Err(InvalidPolicy);
        }
        Ok(Self {
            origins: origins.into(),
            session: session.into(),
        })
    }

    fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|origin| self.origins.iter().any(|allowed| allowed == origin))
    }

    fn session_valid(&self, headers: &HeaderMap) -> bool {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|jar| jar.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .any(|(name, value)| name == COOKIE_NAME && value == &*self.session)
    }
}

async fn upgrade(
    State(policy): State<WsPolicy>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !policy.origin_allowed(&headers) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    if !policy.session_valid(&headers) {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    }
    ws.on_upgrade(echo)
}

async fn echo(mut socket: WebSocket) {
    while let Some(Ok(message)) = socket.recv().await {
        match message {
            Message::Text(_) | Message::Binary(_) => {
                if socket.send(message).await.is_err() {
                    return;
                }
            }
            Message::Close(_) => return,
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}

pub(crate) fn router(policy: WsPolicy) -> Router {
    Router::new().route("/ws", get(upgrade)).with_state(policy)
}
