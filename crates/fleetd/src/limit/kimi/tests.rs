//! Error code, hostile-input and status mapping tables of the `Kimi` parser.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{LimitReason, LimitSource, LimitStatus, Window};

use super::{QUOTA_TYPE, RATE_LIMIT_TYPE, Response, observe_response, parse_response};
use crate::limit::{LimitSink, MAX_JSON_LINE_BYTES, Signal};

const NOW_MS: u64 = 1_800_000_000_000;

fn parse(status: u16, body: &[u8]) -> Vec<Signal> {
    parse_response(
        &Response {
            status,
            headers: &[],
            body,
        },
        NOW_MS,
    )
}

fn body(code: &str) -> Vec<u8> {
    format!(r#"{{"error":{{"type":"{code}","message":"m"}}}}"#).into_bytes()
}

fn expected(status: LimitStatus, reason: LimitReason, source: LimitSource) -> Signal {
    Signal {
        window: Window::Unknown,
        status,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        observed_at_ms: NOW_MS,
        source,
        reason,
    }
}

#[test]
fn the_codes_are_the_adr_names() {
    assert_eq!(RATE_LIMIT_TYPE, "rate_limit_reached_error");
    assert_eq!(QUOTA_TYPE, "exceeded_current_quota_error");
}

#[test]
fn a_rate_limit_code_is_exhausted_with_no_reset() {
    assert_eq!(
        parse(429, &body(RATE_LIMIT_TYPE)),
        vec![expected(
            LimitStatus::Exhausted,
            LimitReason::RateLimited,
            LimitSource::ErrorBody
        )]
    );
}

#[test]
fn a_quota_code_is_disabled_insufficient_quota() {
    assert_eq!(
        parse(429, &body(QUOTA_TYPE)),
        vec![expected(
            LimitStatus::Disabled,
            LimitReason::InsufficientQuota,
            LimitSource::ErrorBody
        )]
    );
}

#[test]
fn an_unknown_code_gives_no_observation() {
    assert_eq!(parse(429, &body("engine_overloaded_error")).len(), 0);
    assert_eq!(parse(429, b"").len(), 0);
}

#[test]
fn hostile_bodies_give_no_observation() {
    let pad = "x".repeat(MAX_JSON_LINE_BYTES);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "duplicate type",
            format!(r#"{{"error":{{"type":"{RATE_LIMIT_TYPE}","type":"{RATE_LIMIT_TYPE}"}}}}"#)
                .into_bytes(),
        ),
        (
            "duplicate error",
            format!(r#"{{"error":{{"type":"{QUOTA_TYPE}"}},"error":{{"type":"{QUOTA_TYPE}"}}}}"#)
                .into_bytes(),
        ),
        (
            "over cap",
            format!(r#"{{"error":{{"type":"{RATE_LIMIT_TYPE}","message":"{pad}"}}}}"#).into_bytes(),
        ),
        ("cr", body(&format!("{RATE_LIMIT_TYPE}\\r"))),
        ("nel", body(&format!("{RATE_LIMIT_TYPE}\u{85}"))),
        ("u2028", body(&format!("{QUOTA_TYPE}\u{2028}"))),
        ("upper", body(&RATE_LIMIT_TYPE.to_uppercase())),
        ("mixed", body("Exceeded_Current_Quota_Error")),
        (
            "top level",
            format!(r#"{{"type":"{RATE_LIMIT_TYPE}"}}"#).into_bytes(),
        ),
        (
            "code field",
            format!(r#"{{"error":{{"code":"{QUOTA_TYPE}"}}}}"#).into_bytes(),
        ),
        (
            "nested",
            format!(r#"{{"error":{{"error":{{"type":"{QUOTA_TYPE}"}}}}}}"#).into_bytes(),
        ),
        (
            "not a string",
            br#"{"error":{"type":["rate_limit_reached_error"]}}"#.to_vec(),
        ),
    ];
    for (name, raw) in cases {
        assert_eq!(parse(429, &raw).len(), 0, "{name}");
    }
}

#[test]
fn a_body_just_under_the_cap_is_read() {
    let head = format!(r#"{{"error":{{"type":"{RATE_LIMIT_TYPE}","message":""#);
    let tail = r#""}}"#;
    let pad = "x".repeat(MAX_JSON_LINE_BYTES - head.len() - tail.len());
    let raw = format!("{head}{pad}{tail}").into_bytes();
    assert_eq!(raw.len(), MAX_JSON_LINE_BYTES);
    assert_eq!(parse(429, &raw).len(), 1);
}

#[test]
fn statuses_map_before_the_body() {
    for code in [500, 502, 503, 529] {
        assert_eq!(parse(code, &body(QUOTA_TYPE)).len(), 0, "{code}");
    }
    for code in [200, 400, 404] {
        assert_eq!(parse(code, &body(RATE_LIMIT_TYPE)).len(), 0, "{code}");
    }
    for code in [401, 403] {
        assert_eq!(
            parse(code, &body(RATE_LIMIT_TYPE)),
            vec![expected(
                LimitStatus::Disabled,
                LimitReason::AuthFailed,
                LimitSource::Header
            )],
            "{code}"
        );
    }
}

fn fixed_clock() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(NOW_MS)
}

#[test]
fn observe_response_keeps_blocking_signals_in_a_bound_sink() {
    let raw = body(QUOTA_TYPE);
    let response = Response {
        status: 429,
        headers: &[],
        body: &raw,
    };
    let unbound = LimitSink::with_clock(fixed_clock);
    assert_eq!(observe_response(&unbound, &response, NOW_MS), 0);
    let sink = LimitSink::with_clock(fixed_clock);
    sink.bind(CredentialKind::KimiPlatformKey);
    assert_eq!(observe_response(&sink, &response, NOW_MS), 1);
    assert!(sink.blocked());
    assert_eq!(sink.drain().limits.len(), 1);
}
