//! The 4 KiB request body cap on `/api/*` and the Connect stream routes
//! `/s4.v1.StreamService/*` and `/poc.v1.LogService/*`.
//!
//! Every request on a guarded path is read into memory up to
//! [`MAX_API_BODY`] bytes before routing. A declared `Content-Length` over
//! the cap, or a body that grows past it with no length, is 413 before any
//! handler, session lookup or stream runs. Proxied paths keep
//! [`crate::MAX_PROXY_BODY`].

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use http_body_util::LengthLimitError;
use serde::Serialize;

use crate::session::no_store;

/// Largest request body in bytes on `/api/*` and the stream routes; one byte more is 413.
pub const MAX_API_BODY: usize = 4096;

const GUARDED: [&str; 3] = ["/api/", "/s4.v1.StreamService/", "/poc.v1.LogService/"];

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

fn reply(status: StatusCode, error: &'static str) -> Response {
    no_store((status, Json(ErrorBody { error })).into_response())
}

fn declared_over(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > MAX_API_BODY as u64)
}

fn is_length_limit(err: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(err) = source {
        if err.is::<LengthLimitError>() {
            return true;
        }
        source = err.source();
    }
    false
}

pub(crate) async fn cap(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if !GUARDED.iter().any(|prefix| path.starts_with(prefix)) {
        return next.run(req).await;
    }
    if declared_over(req.headers()) {
        return reply(StatusCode::PAYLOAD_TOO_LARGE, "payload too large");
    }
    let (parts, body) = req.into_parts();
    match to_bytes(body, MAX_API_BODY).await {
        Ok(bytes) => {
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Err(err) if is_length_limit(&err) => {
            reply(StatusCode::PAYLOAD_TOO_LARGE, "payload too large")
        }
        Err(_) => reply(StatusCode::BAD_REQUEST, "bad request"),
    }
}
