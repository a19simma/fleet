//! `Kimi` (`Moonshot`) limit signals in model API error bodies (ADR-0086).
//!
//! Inferred, not part of the design: the error codes come from ADR-0086 and the `Moonshot`
//! error table at <https://platform.moonshot.ai/docs/api/chat#error-explanation>, which was
//! unreachable on 2026-11-19, so they are unverified. The body is taken to be
//! `{"error": {"type": "<code>", "message": "..."}}`, the `OpenAI` compatible shape, and only
//! `error.type` is read:
//!
//! - [`RATE_LIMIT_TYPE`] on a 429 is `exhausted` `rate_limited` with no reset: the server
//!   decides the cooldown.
//! - [`QUOTA_TYPE`] on a 429 is `disabled` `insufficient_quota`.
//!
//! A code matches exactly: a case variant, a code at another JSON path, a body over
//! [`MAX_JSON_LINE_BYTES`], a body with a duplicate key and any other code give nothing, so a
//! 429 with an unknown code makes no observation. Every 5xx gives nothing, and 401 and 403
//! give one `disabled` `auth_failed` signal. No header is read: `Moonshot` documents no rate
//! limit header.
//!
//! Inferred, not part of the design: the fleetd model proxy is a `CONNECT` tunnel that carries
//! TLS end to end, so fleetd never sees these responses in clear. [`parse_response`] is built,
//! not wired: no runtime path calls it until a proxy path exposes the response. No stdout path
//! calls it either, since no stable `kimi --output-format stream-json` error line was cited.

use fleet_core::pool::{LimitReason, LimitSource, LimitStatus, Window};

use super::claude::Strict;
use super::{LimitSink, MAX_JSON_LINE_BYTES, Signal, header_signal as signal, status_signal};

/// The `error.type` of a `Kimi` rate limit 429.
pub const RATE_LIMIT_TYPE: &str = "rate_limit_reached_error";

/// The `error.type` of a `Kimi` out-of-quota 429.
pub const QUOTA_TYPE: &str = "exceeded_current_quota_error";

/// The status and body of one `Kimi` model API response.
#[derive(Debug, Clone, Copy)]
pub struct Response<'a> {
    /// HTTP status code.
    pub status: u16,
    /// Header names and raw values, in arrival order. None is read.
    pub headers: &'a [(&'a str, &'a [u8])],
    /// Response body; only a 429 body is read, and only up to [`MAX_JSON_LINE_BYTES`].
    pub body: &'a [u8],
}

/// Maps one response to the limit signals it carries, observed at `now_ms`.
///
/// Every 5xx gives nothing, 401 and 403 give one `disabled` `auth_failed` signal, and a 429
/// gives one error body signal only for a known `error.type`.
#[must_use]
pub fn parse_response(response: &Response<'_>, now_ms: u64) -> Vec<Signal> {
    if response.status >= 500 {
        return Vec::new();
    }
    let Some((status, reason)) = status_signal(response.status) else {
        return Vec::new();
    };
    if status == LimitStatus::Disabled {
        return vec![signal(Window::Unknown, status, reason, None, now_ms)];
    }
    let mapped = match error_type(response.body).as_deref() {
        Some(RATE_LIMIT_TYPE) => (LimitStatus::Exhausted, LimitReason::RateLimited),
        Some(QUOTA_TYPE) => (LimitStatus::Disabled, LimitReason::InsufficientQuota),
        _ => return Vec::new(),
    };
    vec![Signal {
        source: LimitSource::ErrorBody,
        ..signal(Window::Unknown, mapped.0, mapped.1, None, now_ms)
    }]
}

/// Hands every signal of `response` to `sink`. Returns how many it kept.
pub fn observe_response(sink: &LimitSink, response: &Response<'_>, now_ms: u64) -> usize {
    parse_response(response, now_ms)
        .into_iter()
        .filter(|signal| sink.observe(*signal))
        .count()
}

fn error_type(body: &[u8]) -> Option<String> {
    if body.len() > MAX_JSON_LINE_BYTES {
        return None;
    }
    let Strict(value) = serde_json::from_slice(body).ok()?;
    value.get("error")?.get("type")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests;
