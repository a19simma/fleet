//! Anthropic API limit signals in Messages API responses (ADR-0086).
//!
//! Header names, value formats and the spend cap code follow the Claude Platform rate limit and
//! error pages:
//!
//! - `anthropic-ratelimit-{requests,tokens,input-tokens,output-tokens}-{limit,remaining,reset}`,
//!   where `-limit` and `-remaining` are numbers and `-reset` is RFC 3339.
//! - `retry-after` is the number of seconds to wait, and not every 429 carries it.
//! - The spend cap is a 429 whose body holds `error.details.error_code` equal to
//!   [`SPEND_LIMIT_CODE`].
//!
//! Header names match ASCII case-insensitively. Each value passes [`check_header_value`] at
//! [`MAX_HEADER_VALUE_BYTES`], then [`parse_u64`] or [`parse_rfc3339_ms`]. A missing, repeated
//! or bad value drops that one field and keeps the rest of the response. Only the headers named
//! here are read: never `x-api-key`, `authorization` or any other.
//!
//! Inferred, not part of the design: the fleetd model proxy is a `CONNECT` tunnel that carries
//! TLS end to end, so fleetd never sees these headers in clear. [`parse_response`] is built, not
//! wired: no runtime path calls it until a proxy path exposes the response head.

use fleet_core::pool::{LimitReason, LimitSource, LimitStatus, Window};

use super::claude::Strict;
use super::{
    LimitSink, MAX_HEADER_VALUE_BYTES, MAX_JSON_LINE_BYTES, Signal, check_header_value,
    parse_rfc3339_ms, parse_u64, status_signal,
};

/// One window and its limit, remaining and reset header names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowHeaders {
    /// The window the headers report.
    pub window: Window,
    /// Name of the limit header.
    pub limit: &'static str,
    /// Name of the remaining header.
    pub remaining: &'static str,
    /// Name of the reset header.
    pub reset: &'static str,
}

/// Every `anthropic-ratelimit-*` window the parser reads.
pub const WINDOW_HEADERS: [WindowHeaders; 4] = [
    WindowHeaders {
        window: Window::Requests,
        limit: "anthropic-ratelimit-requests-limit",
        remaining: "anthropic-ratelimit-requests-remaining",
        reset: "anthropic-ratelimit-requests-reset",
    },
    WindowHeaders {
        window: Window::Tokens,
        limit: "anthropic-ratelimit-tokens-limit",
        remaining: "anthropic-ratelimit-tokens-remaining",
        reset: "anthropic-ratelimit-tokens-reset",
    },
    WindowHeaders {
        window: Window::InputTokens,
        limit: "anthropic-ratelimit-input-tokens-limit",
        remaining: "anthropic-ratelimit-input-tokens-remaining",
        reset: "anthropic-ratelimit-input-tokens-reset",
    },
    WindowHeaders {
        window: Window::OutputTokens,
        limit: "anthropic-ratelimit-output-tokens-limit",
        remaining: "anthropic-ratelimit-output-tokens-remaining",
        reset: "anthropic-ratelimit-output-tokens-reset",
    },
];

/// The retry header of a 429.
pub const RETRY_AFTER: &str = "retry-after";

/// The `error.details.error_code` of the spend cap 429.
pub const SPEND_LIMIT_CODE: &str = "enforced_spend_limit_reached";

/// The head and body of one Messages API response.
#[derive(Debug, Clone, Copy)]
pub struct Response<'a> {
    /// HTTP status code.
    pub status: u16,
    /// Header names and raw values, in arrival order.
    pub headers: &'a [(&'a str, &'a [u8])],
    /// Response body; only a 429 body is read, and only up to [`MAX_JSON_LINE_BYTES`].
    pub body: &'a [u8],
}

/// Maps one response to the limit signals it carries, observed at `now_ms`.
///
/// 529 and every other 5xx give nothing. 401 and 403 give one `disabled` `auth_failed` signal.
/// A 429 with [`SPEND_LIMIT_CODE`] adds a `disabled` `spend_limit` signal. Otherwise each
/// window with a valid field gives a signal: `exhausted` `rate_limited` when the response is a
/// 429 and the window reports zero remaining, reset from its own header or else `retry-after`,
/// and `ok` otherwise. A 429 with no zero window and no spend code gives one `unknown` window
/// `exhausted` signal reset at `retry-after`.
#[must_use]
pub fn parse_response(response: &Response<'_>, now_ms: u64) -> Vec<Signal> {
    let Some((status, reason)) = status_signal(response.status) else {
        if response.status >= 500 {
            return Vec::new();
        }
        return windows(response.headers, false, None, now_ms).0;
    };
    if status == LimitStatus::Disabled {
        return vec![signal(Window::Unknown, status, reason, None, now_ms)];
    }
    let retry_at = header(response.headers, RETRY_AFTER)
        .as_deref()
        .and_then(parse_u64)
        .and_then(|seconds| seconds.checked_mul(1_000))
        .and_then(|ms| now_ms.checked_add(ms));
    let (mut out, exhausted) = windows(response.headers, true, retry_at, now_ms);
    if spend_limit(response.body) {
        out.push(Signal {
            source: LimitSource::ErrorBody,
            ..signal(
                Window::Unknown,
                LimitStatus::Disabled,
                LimitReason::SpendLimit,
                None,
                now_ms,
            )
        });
    } else if !exhausted {
        out.push(signal(Window::Unknown, status, reason, retry_at, now_ms));
    }
    out
}

/// Hands every signal of `response` to `sink`. Returns how many it kept.
pub fn observe_response(sink: &LimitSink, response: &Response<'_>, now_ms: u64) -> usize {
    parse_response(response, now_ms)
        .into_iter()
        .filter(|signal| sink.observe(*signal))
        .count()
}

fn windows(
    headers: &[(&str, &[u8])],
    rate_limited: bool,
    retry_at: Option<u64>,
    now_ms: u64,
) -> (Vec<Signal>, bool) {
    let mut out = Vec::new();
    let mut exhausted = false;
    for names in WINDOW_HEADERS {
        let limit = header(headers, names.limit).as_deref().and_then(parse_u64);
        let remaining = header(headers, names.remaining)
            .as_deref()
            .and_then(parse_u64);
        let reset = header(headers, names.reset)
            .as_deref()
            .and_then(parse_rfc3339_ms);
        if limit.is_none() && remaining.is_none() && reset.is_none() {
            continue;
        }
        let hit = rate_limited && remaining == Some(0);
        exhausted |= hit;
        let (status, reason, reset_at_ms) = if hit {
            (
                LimitStatus::Exhausted,
                LimitReason::RateLimited,
                reset.or(retry_at),
            )
        } else {
            (LimitStatus::Ok, LimitReason::None, reset)
        };
        out.push(Signal {
            remaining,
            limit,
            ..signal(names.window, status, reason, reset_at_ms, now_ms)
        });
    }
    (out, exhausted)
}

const fn signal(
    window: Window,
    status: LimitStatus,
    reason: LimitReason,
    reset_at_ms: Option<u64>,
    now_ms: u64,
) -> Signal {
    Signal {
        window,
        status,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms,
        observed_at_ms: now_ms,
        source: LimitSource::Header,
        reason,
    }
}

fn header(headers: &[(&str, &[u8])], name: &str) -> Option<String> {
    let mut found = headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name));
    let (_, value) = found.next()?;
    if found.next().is_some() {
        return None;
    }
    check_header_value(*value, MAX_HEADER_VALUE_BYTES).ok()
}

fn spend_limit(body: &[u8]) -> bool {
    if body.len() > MAX_JSON_LINE_BYTES {
        return false;
    }
    let Ok(Strict(value)) = serde_json::from_slice(body) else {
        return false;
    };
    value
        .get("error")
        .and_then(|error| error.get("details"))
        .and_then(|details| details.get("error_code"))
        .and_then(serde_json::Value::as_str)
        == Some(SPEND_LIMIT_CODE)
}

#[cfg(test)]
mod tests;
