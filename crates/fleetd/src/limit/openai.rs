//! `OpenAI` API and Codex limit signals in model API responses (ADR-0086).
//!
//! Sources, read on 2026-11-19:
//!
//! - `x-ratelimit-{limit,remaining}-{requests,tokens}` are numbers and
//!   `x-ratelimit-reset-{requests,tokens}` is a Go duration such as `2ms` or `6m0s`: a response
//!   recorded in `openai/openai-dotnet`, `tests/SessionRecords/ChatTests/HelloWorldChat.json`.
//!   The `OpenAI` rate limit guide was unreachable, so the names rest on that recording.
//! - `x-codex-{primary,secondary}-{used-percent,window-minutes,reset-at}`, where
//!   `used-percent` is a decimal and `reset-at` is Unix seconds: `openai/codex` at
//!   `b9559ff737000a4fcf7a0e12c3353cca1ea4d008`, `codex-rs/codex-api/src/rate_limits.rs`.
//!   `window-minutes` has no [`Signal`] field and is not read.
//! - A 429 body whose `error.type` is `insufficient_quota`, or whose `error.code` is one of
//!   [`QUOTA_CODES`], is out of quota; a 429 body whose `error.type` is
//!   [`USAGE_LIMIT_TYPE`] is a usage limit with `error.resets_at` in Unix seconds. Both follow
//!   `codex-rs/codex-api/src/api_bridge.rs` at the same commit. That body has no
//!   `resets_in_seconds` field.
//!
//! Header names match ASCII case-insensitively. Each value passes
//! [`check_header_value`](super::check_header_value) at
//! [`MAX_HEADER_VALUE_BYTES`](super::MAX_HEADER_VALUE_BYTES), then [`parse_u64`],
//! [`parse_go_duration`] or [`parse_percent_bp`]. A missing, repeated or bad value drops that
//! one field and keeps the rest of the response. Only the headers named here are read: never
//! `authorization` or any other.
//!
//! Inferred, not part of the design: the fleetd model proxy is a `CONNECT` tunnel that carries
//! TLS end to end, so fleetd never sees these headers in clear. [`parse_response`] is built, not
//! wired: no runtime path calls it until a proxy path exposes the response head. `codex exec
//! --json` prints no rate limit event (`codex-rs/exec/src/exec_events.rs` at the same commit
//! has only thread, turn, item and error events), so no stdout path calls it either.

use fleet_core::pool::{LimitReason, LimitSource, LimitStatus, MAX_UTILIZATION_BP, Window};

use super::claude::Strict;
use super::{
    LimitSink, MAX_JSON_LINE_BYTES, Signal, header, header_signal as signal, parse_go_duration,
    parse_u64, status_signal,
};

/// One `OpenAI` window and its limit, remaining and reset header names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateHeaders {
    /// The window the headers report.
    pub window: Window,
    /// Name of the limit header.
    pub limit: &'static str,
    /// Name of the remaining header.
    pub remaining: &'static str,
    /// Name of the reset header, a Go duration.
    pub reset: &'static str,
}

/// Every `x-ratelimit-*` window the parser reads.
pub const RATE_HEADERS: [RateHeaders; 2] = [
    RateHeaders {
        window: Window::Requests,
        limit: "x-ratelimit-limit-requests",
        remaining: "x-ratelimit-remaining-requests",
        reset: "x-ratelimit-reset-requests",
    },
    RateHeaders {
        window: Window::Tokens,
        limit: "x-ratelimit-limit-tokens",
        remaining: "x-ratelimit-remaining-tokens",
        reset: "x-ratelimit-reset-tokens",
    },
];

/// One Codex window and its used percent and reset header names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexHeaders {
    /// The window the headers report.
    pub window: Window,
    /// Name of the used percent header.
    pub used_percent: &'static str,
    /// Name of the reset header, Unix seconds.
    pub reset_at: &'static str,
}

/// Every `x-codex-*` window the parser reads.
pub const CODEX_HEADERS: [CodexHeaders; 2] = [
    CodexHeaders {
        window: Window::Primary,
        used_percent: "x-codex-primary-used-percent",
        reset_at: "x-codex-primary-reset-at",
    },
    CodexHeaders {
        window: Window::Secondary,
        used_percent: "x-codex-secondary-used-percent",
        reset_at: "x-codex-secondary-reset-at",
    },
];

/// The `error.type` of an out-of-quota 429.
pub const QUOTA_TYPE: &str = "insufficient_quota";

/// The `error.code` values of an out-of-quota 429.
pub const QUOTA_CODES: [&str; 3] = [
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_usage_limit_exceeded",
];

/// The `error.type` of a Codex usage limit 429.
pub const USAGE_LIMIT_TYPE: &str = "usage_limit_reached";

/// Most fraction digits [`parse_percent_bp`] accepts.
pub const MAX_PERCENT_FRACTION_DIGITS: usize = 6;

/// The head and body of one `OpenAI` or Codex model API response.
#[derive(Debug, Clone, Copy)]
pub struct Response<'a> {
    /// HTTP status code.
    pub status: u16,
    /// Header names and raw values, in arrival order.
    pub headers: &'a [(&'a str, &'a [u8])],
    /// Response body; only a 429 body is read, and only up to [`MAX_JSON_LINE_BYTES`].
    pub body: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Body {
    Quota,
    Usage(Option<u64>),
}

/// Maps one response to the limit signals it carries, observed at `now_ms`.
///
/// Every 5xx gives nothing. 401 and 403 give one `disabled` `auth_failed` signal. Otherwise each
/// window with a valid field gives a signal, `ok` unless the response is a 429: then an
/// `x-ratelimit-*` window with zero remaining is `exhausted` `rate_limited` and a Codex window
/// at 100 percent is `exhausted` `usage_limit`, each with its own reset. A 429 out-of-quota
/// body adds a `disabled` `insufficient_quota` signal and a usage limit body an `exhausted`
/// `usage_limit` signal reset at `resets_at`. A 429 with neither and no exhausted window gives
/// one `unknown` window `exhausted` `rate_limited` signal with no reset.
#[must_use]
pub fn parse_response(response: &Response<'_>, now_ms: u64) -> Vec<Signal> {
    if response.status >= 500 {
        return Vec::new();
    }
    let Some((status, reason)) = status_signal(response.status) else {
        return windows(response.headers, false, now_ms).0;
    };
    if status == LimitStatus::Disabled {
        return vec![signal(Window::Unknown, status, reason, None, now_ms)];
    }
    let (mut out, exhausted) = windows(response.headers, true, now_ms);
    let from_body = |status, reason, reset| Signal {
        source: LimitSource::ErrorBody,
        ..signal(Window::Unknown, status, reason, reset, now_ms)
    };
    match error_body(response.body) {
        Some(Body::Quota) => out.push(from_body(
            LimitStatus::Disabled,
            LimitReason::InsufficientQuota,
            None,
        )),
        Some(Body::Usage(reset)) => out.push(from_body(
            LimitStatus::Exhausted,
            LimitReason::UsageLimit,
            reset,
        )),
        None if !exhausted => out.push(signal(Window::Unknown, status, reason, None, now_ms)),
        None => {}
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

/// Parses a decimal percent such as `45`, `99.5` or `100.0` into basis points, truncated.
///
/// At most three integer digits and [`MAX_PERCENT_FRACTION_DIGITS`] fraction digits, ASCII
/// only. A sign, an exponent, a bare dot and a value over 100 percent drop the value.
#[must_use]
pub fn parse_percent_bp(text: &str) -> Option<u32> {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    if int.is_empty()
        || int.len() > 3
        || (text.contains('.') && frac.is_empty())
        || frac.len() > MAX_PERCENT_FRACTION_DIGITS
        || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole = u32::try_from(parse_u64(int)?).ok()?;
    let hundredths = frac
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(2)
        .fold(0_u32, |acc, b| acc * 10 + u32::from(b - b'0'));
    let bp = whole.checked_mul(100)?.checked_add(hundredths)?;
    let over =
        bp > MAX_UTILIZATION_BP || (bp == MAX_UTILIZATION_BP && frac.bytes().any(|b| b != b'0'));
    (!over).then_some(bp)
}

fn windows(headers: &[(&str, &[u8])], rate_limited: bool, now_ms: u64) -> (Vec<Signal>, bool) {
    let mut out = Vec::new();
    let mut exhausted = false;
    for names in RATE_HEADERS {
        let limit = header(headers, names.limit).as_deref().and_then(parse_u64);
        let remaining = header(headers, names.remaining)
            .as_deref()
            .and_then(parse_u64);
        let reset = header(headers, names.reset)
            .as_deref()
            .and_then(parse_go_duration)
            .and_then(|after| u64::try_from(after.as_millis()).ok())
            .and_then(|ms| now_ms.checked_add(ms));
        if limit.is_none() && remaining.is_none() && reset.is_none() {
            continue;
        }
        let hit = rate_limited && remaining == Some(0);
        exhausted |= hit;
        let (status, reason) = if hit {
            (LimitStatus::Exhausted, LimitReason::RateLimited)
        } else {
            (LimitStatus::Ok, LimitReason::None)
        };
        out.push(Signal {
            remaining,
            limit,
            ..signal(names.window, status, reason, reset, now_ms)
        });
    }
    for names in CODEX_HEADERS {
        let used = header(headers, names.used_percent)
            .as_deref()
            .and_then(parse_percent_bp);
        let reset = header(headers, names.reset_at)
            .as_deref()
            .and_then(parse_u64)
            .and_then(|seconds| seconds.checked_mul(1_000));
        if used.is_none() && reset.is_none() {
            continue;
        }
        let hit = rate_limited && used == Some(MAX_UTILIZATION_BP);
        exhausted |= hit;
        let (status, reason) = if hit {
            (LimitStatus::Exhausted, LimitReason::UsageLimit)
        } else {
            (LimitStatus::Ok, LimitReason::None)
        };
        out.push(Signal {
            utilization_bp: used,
            ..signal(names.window, status, reason, reset, now_ms)
        });
    }
    (out, exhausted)
}

fn error_body(body: &[u8]) -> Option<Body> {
    if body.len() > MAX_JSON_LINE_BYTES {
        return None;
    }
    let Strict(value) = serde_json::from_slice(body).ok()?;
    let error = value.get("error")?;
    let text = |key| error.get(key).and_then(serde_json::Value::as_str);
    if text("type") == Some(QUOTA_TYPE) || text("code").is_some_and(|c| QUOTA_CODES.contains(&c)) {
        return Some(Body::Quota);
    }
    if text("type") == Some(USAGE_LIMIT_TYPE) {
        let reset = error
            .get("resets_at")
            .and_then(serde_json::Value::as_u64)
            .and_then(|seconds| seconds.checked_mul(1_000));
        return Some(Body::Usage(reset));
    }
    None
}

#[cfg(test)]
mod tests;
