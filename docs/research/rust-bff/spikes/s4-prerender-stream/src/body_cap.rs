//! The 4 KiB request body cap on `/api/*` and the Connect stream route
//! `/poc.v1.LogService/*`.
//!
//! Every request on a guarded path is read into memory up to
//! [`MAX_API_BODY`] bytes before routing. A declared `Content-Length` over
//! the cap, or a body that grows past it with no length, is 413 before any
//! handler, session lookup or stream runs. A body not fully read within
//! [`BODY_READ_TIMEOUT`] is 408 `{"error":"request timeout"}`, also before
//! any handler. A body that fails mid-read for any other reason is 400
//! `{"error":"bad request"}`. Proxied paths keep [`crate::MAX_PROXY_BODY`]
//! and the same read deadline.

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::Response,
};
use http_body_util::LengthLimitError;
use std::time::Duration;

use crate::session::error_json;

/// Largest request body in bytes on `/api/*` and the stream routes; one byte more is 413.
pub const MAX_API_BODY: usize = 4096;

/// Longest wait for a whole request body, on `/api/*`, the stream routes and proxied paths.
///
/// Past it the reply is 408 with [`MESSAGE_BODY_TIMEOUT`]. Replace it with
/// [`crate::WebProxy::with_body_read_timeout`].
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Fixed text of the 408 for a body that outlived [`BODY_READ_TIMEOUT`].
pub const MESSAGE_BODY_TIMEOUT: &str = "request timeout";

const GUARDED: [&str; 2] = ["/api/", "/poc.v1.LogService/"];

fn reply(status: StatusCode, error: &'static str) -> Response {
    error_json(status, error, None)
}

fn declared_over(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > MAX_API_BODY as u64)
}

pub(crate) fn is_length_limit(err: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(err) = source {
        if err.is::<LengthLimitError>() {
            return true;
        }
        source = err.source();
    }
    false
}

/// Why a capped, deadlined body read failed.
pub(crate) enum ReadError {
    TooLarge,
    TimedOut,
    Failed,
}

/// Read `body` whole, refusing past `cap` bytes or after `deadline`.
pub(crate) async fn read_capped(
    body: Body,
    cap: usize,
    deadline: Duration,
) -> Result<Bytes, ReadError> {
    match tokio::time::timeout(deadline, to_bytes(body, cap)).await {
        Err(_) => Err(ReadError::TimedOut),
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) if is_length_limit(&err) => Err(ReadError::TooLarge),
        Ok(Err(_)) => Err(ReadError::Failed),
    }
}

pub(crate) async fn cap(State(deadline): State<Duration>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if !GUARDED.iter().any(|prefix| path.starts_with(prefix)) {
        return next.run(req).await;
    }
    if declared_over(req.headers()) {
        return reply(StatusCode::PAYLOAD_TOO_LARGE, "payload too large");
    }
    let (parts, body) = req.into_parts();
    match read_capped(body, MAX_API_BODY, deadline).await {
        Ok(bytes) => {
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Err(ReadError::TooLarge) => reply(StatusCode::PAYLOAD_TOO_LARGE, "payload too large"),
        Err(ReadError::TimedOut) => reply(StatusCode::REQUEST_TIMEOUT, MESSAGE_BODY_TIMEOUT),
        Err(ReadError::Failed) => reply(StatusCode::BAD_REQUEST, "bad request"),
    }
}
