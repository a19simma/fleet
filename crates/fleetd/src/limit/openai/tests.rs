//! Header, hostile-input and status mapping tables of the `OpenAI` and Codex parser.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{LimitReason, LimitSource, LimitStatus, Window};

use super::{
    CODEX_HEADERS, QUOTA_CODES, QUOTA_TYPE, RATE_HEADERS, Response, USAGE_LIMIT_TYPE,
    observe_response, parse_percent_bp, parse_response,
};
use crate::limit::{LimitSink, MAX_HEADER_VALUE_BYTES, MAX_JSON_LINE_BYTES, Signal};

const NOW_MS: u64 = 1_800_000_000_000;
const RESET_AT_S: u64 = 1_800_000_030;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Limit,
    Remaining,
    Duration,
    Percent,
    ResetAt,
}

fn parse(status: u16, headers: &[(&str, &[u8])], body: &[u8]) -> Vec<Signal> {
    parse_response(
        &Response {
            status,
            headers,
            body,
        },
        NOW_MS,
    )
}

fn all_headers() -> Vec<(Window, Field, &'static str)> {
    let mut out = Vec::new();
    for w in RATE_HEADERS {
        out.push((w.window, Field::Limit, w.limit));
        out.push((w.window, Field::Remaining, w.remaining));
        out.push((w.window, Field::Duration, w.reset));
    }
    for w in CODEX_HEADERS {
        out.push((w.window, Field::Percent, w.used_percent));
        out.push((w.window, Field::ResetAt, w.reset_at));
    }
    out
}

const fn good(field: Field) -> &'static str {
    match field {
        Field::Limit => "30000",
        Field::Remaining => "29999",
        Field::Duration => "6m0s",
        Field::Percent => "45.5",
        Field::ResetAt => "1800000030",
    }
}

fn field_of(signal: &Signal, field: Field) -> Option<u64> {
    match field {
        Field::Limit => signal.limit,
        Field::Remaining => signal.remaining,
        Field::Duration | Field::ResetAt => signal.reset_at_ms,
        Field::Percent => signal.utilization_bp.map(u64::from),
    }
}

const fn expected(field: Field) -> u64 {
    match field {
        Field::Limit => 30_000,
        Field::Remaining => 29_999,
        Field::Duration => NOW_MS + 360_000,
        Field::Percent => 4_550,
        Field::ResetAt => RESET_AT_S * 1_000,
    }
}

const fn sibling(field: Field) -> Field {
    match field {
        Field::Limit => Field::Remaining,
        Field::Remaining | Field::Duration => Field::Limit,
        Field::Percent => Field::ResetAt,
        Field::ResetAt => Field::Percent,
    }
}

#[test]
fn the_headers_are_the_ten_sourced_names() {
    let names: Vec<&str> = all_headers().iter().map(|(_, _, n)| *n).collect();
    assert_eq!(
        names,
        vec![
            "x-ratelimit-limit-requests",
            "x-ratelimit-remaining-requests",
            "x-ratelimit-reset-requests",
            "x-ratelimit-limit-tokens",
            "x-ratelimit-remaining-tokens",
            "x-ratelimit-reset-tokens",
            "x-codex-primary-used-percent",
            "x-codex-primary-reset-at",
            "x-codex-secondary-used-percent",
            "x-codex-secondary-reset-at",
        ]
    );
    let windows: Vec<Window> = all_headers().iter().map(|(w, _, _)| *w).collect();
    assert_eq!(
        windows,
        vec![
            Window::Requests,
            Window::Requests,
            Window::Requests,
            Window::Tokens,
            Window::Tokens,
            Window::Tokens,
            Window::Primary,
            Window::Primary,
            Window::Secondary,
            Window::Secondary,
        ]
    );
}

#[test]
fn each_header_alone_maps_to_its_window_and_field() {
    let fields = [
        Field::Limit,
        Field::Remaining,
        Field::Duration,
        Field::Percent,
        Field::ResetAt,
    ];
    for (window, field, name) in all_headers() {
        let signals = parse(200, &[(name, good(field).as_bytes())], b"");
        assert_eq!(signals.len(), 1, "{name}");
        let Some(signal) = signals.first() else {
            continue;
        };
        assert_eq!(signal.window, window, "{name}");
        assert_eq!(signal.status, LimitStatus::Ok, "{name}");
        assert_eq!(signal.reason, LimitReason::None, "{name}");
        assert_eq!(signal.source, LimitSource::Header, "{name}");
        assert_eq!(signal.observed_at_ms, NOW_MS, "{name}");
        for other in fields {
            let shared = matches!(
                (field, other),
                (Field::Duration, Field::ResetAt) | (Field::ResetAt, Field::Duration)
            );
            let want = (other == field || shared).then(|| expected(field));
            assert_eq!(field_of(signal, other), want, "{name} {other:?}");
        }
    }
}

fn hostile(field: Field) -> Vec<(&'static str, Vec<u8>)> {
    let base = good(field);
    let mid = base.len() / 2;
    let (head, tail) = base.split_at(mid);
    let mut rows = vec![
        ("cr", format!("{base}\r").into_bytes()),
        ("lf", format!("{base}\n").into_bytes()),
        ("crlf", format!("{head}\r\n{tail}").into_bytes()),
        ("nul", format!("{base}\0").into_bytes()),
        ("nel", format!("{base}\u{85}").into_bytes()),
        ("u2028", format!("{base}\u{2028}").into_bytes()),
        ("non-ascii digits", "\u{661}\u{662}".as_bytes().to_vec()),
        ("fullwidth digit", "\u{ff16}".as_bytes().to_vec()),
        ("latin1 byte", vec![b'1', 0xe9]),
        ("empty", Vec::new()),
        ("blank", b"   ".to_vec()),
        ("inner space", format!("{head} {tail}").into_bytes()),
        ("plus", format!("+{base}").into_bytes()),
        ("minus", format!("-{base}").into_bytes()),
        (
            "over-long",
            "1".repeat(MAX_HEADER_VALUE_BYTES + 1).into_bytes(),
        ),
    ];
    match field {
        Field::Duration => rows.extend([
            ("bare number", b"5".to_vec()),
            ("negative", b"-1s".to_vec()),
            ("overflow", b"2562047h47m16.854775808s".to_vec()),
            ("huge integer", b"99999999999999999999999h".to_vec()),
            ("unit-less part", b"1m5".to_vec()),
            ("repeated unit", b"1s1s".to_vec()),
            ("units out of order", b"1s1m".to_vec()),
            ("over duration cap", "1".repeat(65).into_bytes()),
            ("unknown unit", b"6d".to_vec()),
            ("micro sign", "6\u{b5}s".as_bytes().to_vec()),
        ]),
        Field::Percent => rows.extend([
            ("over 100", b"100.01".to_vec()),
            ("four digits", b"1000".to_vec()),
            ("leading zeros", b"0045".to_vec()),
            ("exponent", b"4e1".to_vec()),
            ("bare dot", b".".to_vec()),
            ("trailing dot", b"45.".to_vec()),
            ("leading dot", b".5".to_vec()),
            ("too many fraction digits", b"45.0000001".to_vec()),
            ("two dots", b"4.5.5".to_vec()),
        ]),
        Field::Limit | Field::Remaining | Field::ResetAt => rows.extend([
            ("overflow", b"18446744073709551616".to_vec()),
            ("exponent", b"4e3".to_vec()),
            ("fraction", b"4000.5".to_vec()),
            ("separator", b"4,000".to_vec()),
            ("hex", b"0xfa0".to_vec()),
        ]),
    }
    rows
}

#[test]
fn a_hostile_value_drops_only_its_field() {
    for (window, field, name) in all_headers() {
        let other = sibling(field);
        let other_name = all_headers()
            .into_iter()
            .find(|(w, f, _)| *w == window && *f == other)
            .map(|(_, _, n)| n)
            .unwrap_or_default();
        for (case, value) in hostile(field) {
            let headers: [(&str, &[u8]); 2] = [
                (name, value.as_slice()),
                (other_name, good(other).as_bytes()),
            ];
            let signals = parse(200, &headers, b"");
            assert_eq!(signals.len(), 1, "{name} {case}");
            let Some(signal) = signals.first() else {
                continue;
            };
            assert_eq!(signal.window, window, "{name} {case}");
            assert_eq!(
                field_of(signal, other),
                Some(expected(other)),
                "{name} {case}"
            );
            if matches!(field, Field::Duration | Field::ResetAt) {
                assert_eq!(signal.reset_at_ms, None, "{name} {case}");
            } else {
                assert_eq!(field_of(signal, field), None, "{name} {case}");
            }
        }
    }
}

#[test]
fn a_hostile_value_alone_gives_no_signal_for_its_window() {
    for (_, field, name) in all_headers() {
        for (case, value) in hostile(field) {
            let signals = parse(200, &[(name, value.as_slice())], b"");
            assert_eq!(signals.len(), 0, "{name} {case}");
        }
    }
}

#[test]
fn header_names_match_ascii_case_and_a_repeat_drops_the_field() {
    let upper = parse(200, &[("X-RateLimit-Limit-Requests", b"30000")], b"");
    assert_eq!(upper.first().and_then(|s| s.limit), Some(30_000));
    let kelvin = parse(200, &[("x-ratelimit-limit-re\u{212a}uests", b"30000")], b"");
    assert_eq!(kelvin.len(), 0);
    let repeated = parse(
        200,
        &[
            ("x-codex-primary-used-percent", b"10"),
            ("X-Codex-Primary-Used-Percent", b"10"),
            ("x-codex-primary-reset-at", b"1800000030"),
        ],
        b"",
    );
    assert_eq!(repeated.len(), 1);
    let Some(signal) = repeated.first() else {
        return;
    };
    assert_eq!(signal.utilization_bp, None);
    assert_eq!(signal.reset_at_ms, Some(RESET_AT_S * 1_000));
}

#[test]
fn credential_and_window_minutes_headers_are_never_read() {
    for name in [
        "authorization",
        "openai-organization",
        "x-codex-primary-window-minutes",
        "x-codex-active-limit",
        "x-ratelimit-reset",
    ] {
        assert_eq!(parse(200, &[(name, b"60")], b"").len(), 0, "{name}");
    }
}

#[test]
fn parse_percent_bp_reads_codex_shapes() {
    for (input, want) in [
        ("0", Some(0)),
        ("45", Some(4_500)),
        ("45.5", Some(4_550)),
        ("45.567", Some(4_556)),
        ("99.999999", Some(9_999)),
        ("100", Some(10_000)),
        ("100.000000", Some(10_000)),
        ("100.000001", None),
        ("101", None),
        ("", None),
    ] {
        assert_eq!(parse_percent_bp(input), want, "{input}");
    }
}

fn body(error: &str) -> Vec<u8> {
    format!(r#"{{"error":{error}}}"#).into_bytes()
}

fn base(window: Window, status: LimitStatus, reason: LimitReason) -> Signal {
    Signal {
        window,
        status,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        observed_at_ms: NOW_MS,
        source: LimitSource::Header,
        reason,
    }
}

fn quota() -> Signal {
    Signal {
        source: LimitSource::ErrorBody,
        ..base(
            Window::Unknown,
            LimitStatus::Disabled,
            LimitReason::InsufficientQuota,
        )
    }
}

fn usage(reset_at_ms: Option<u64>) -> Signal {
    Signal {
        source: LimitSource::ErrorBody,
        reset_at_ms,
        ..base(
            Window::Unknown,
            LimitStatus::Exhausted,
            LimitReason::UsageLimit,
        )
    }
}

fn bare_429() -> Signal {
    base(
        Window::Unknown,
        LimitStatus::Exhausted,
        LimitReason::RateLimited,
    )
}

struct Case {
    name: &'static str,
    status: u16,
    headers: Vec<(&'static str, &'static [u8])>,
    body: Vec<u8>,
    want: Vec<Signal>,
}

#[expect(clippy::too_many_lines, reason = "one row per status mapping")]
fn mapping_cases() -> Vec<Case> {
    let auth = base(
        Window::Unknown,
        LimitStatus::Disabled,
        LimitReason::AuthFailed,
    );
    let tokens_hit = Signal {
        remaining: Some(0),
        limit: Some(150),
        reset_at_ms: Some(NOW_MS + 2),
        ..base(
            Window::Tokens,
            LimitStatus::Exhausted,
            LimitReason::RateLimited,
        )
    };
    let tokens_ok = Signal {
        status: LimitStatus::Ok,
        reason: LimitReason::None,
        ..tokens_hit
    };
    let primary_hit = Signal {
        utilization_bp: Some(10_000),
        reset_at_ms: Some(RESET_AT_S * 1_000),
        ..base(
            Window::Primary,
            LimitStatus::Exhausted,
            LimitReason::UsageLimit,
        )
    };
    let primary_ok = Signal {
        status: LimitStatus::Ok,
        reason: LimitReason::None,
        ..primary_hit
    };
    let primary_99 = Signal {
        utilization_bp: Some(9_900),
        ..primary_ok
    };
    let tokens: Vec<(&'static str, &'static [u8])> = vec![
        ("x-ratelimit-limit-tokens", b"150"),
        ("x-ratelimit-remaining-tokens", b"0"),
        ("x-ratelimit-reset-tokens", b"2ms"),
    ];
    let primary: Vec<(&'static str, &'static [u8])> = vec![
        ("x-codex-primary-used-percent", b"100"),
        ("x-codex-primary-reset-at", b"1800000030"),
    ];
    let usage_body = body(&format!(
        r#"{{"type":"{USAGE_LIMIT_TYPE}","plan_type":"plus","resets_at":{RESET_AT_S}}}"#
    ));
    let mut cases = vec![
        Case {
            name: "200 zero remaining is ok",
            status: 200,
            headers: tokens.clone(),
            body: Vec::new(),
            want: vec![tokens_ok],
        },
        Case {
            name: "200 codex at 100 is ok",
            status: 200,
            headers: primary.clone(),
            body: Vec::new(),
            want: vec![primary_ok],
        },
        Case {
            name: "401",
            status: 401,
            headers: tokens.clone(),
            body: Vec::new(),
            want: vec![auth],
        },
        Case {
            name: "403",
            status: 403,
            headers: Vec::new(),
            body: Vec::new(),
            want: vec![auth],
        },
        Case {
            name: "500 with quota body",
            status: 500,
            headers: tokens.clone(),
            body: body(r#"{"type":"insufficient_quota"}"#),
            want: Vec::new(),
        },
        Case {
            name: "503",
            status: 503,
            headers: primary.clone(),
            body: Vec::new(),
            want: Vec::new(),
        },
        Case {
            name: "429 bare",
            status: 429,
            headers: Vec::new(),
            body: Vec::new(),
            want: vec![bare_429()],
        },
        Case {
            name: "429 zero remaining",
            status: 429,
            headers: tokens.clone(),
            body: Vec::new(),
            want: vec![tokens_hit],
        },
        Case {
            name: "429 codex at 100",
            status: 429,
            headers: primary.clone(),
            body: Vec::new(),
            want: vec![primary_hit],
        },
        Case {
            name: "429 codex at 99",
            status: 429,
            headers: vec![
                ("x-codex-primary-used-percent", b"99"),
                ("x-codex-primary-reset-at", b"1800000030"),
            ],
            body: Vec::new(),
            want: vec![primary_99, bare_429()],
        },
        Case {
            name: "429 quota type",
            status: 429,
            headers: Vec::new(),
            body: body(&format!(r#"{{"type":"{QUOTA_TYPE}","code":null}}"#)),
            want: vec![quota()],
        },
        Case {
            name: "429 usage limit",
            status: 429,
            headers: primary,
            body: usage_body.clone(),
            want: vec![primary_hit, usage(Some(RESET_AT_S * 1_000))],
        },
        Case {
            name: "200 usage body ignored",
            status: 200,
            headers: Vec::new(),
            body: usage_body,
            want: Vec::new(),
        },
        Case {
            name: "429 usage limit code only",
            status: 429,
            headers: Vec::new(),
            body: body(r#"{"code":"usage_limit_reached"}"#),
            want: vec![bare_429()],
        },
        Case {
            name: "429 quota type nested deeper",
            status: 429,
            headers: Vec::new(),
            body: body(r#"{"details":{"type":"insufficient_quota"}}"#),
            want: vec![bare_429()],
        },
        Case {
            name: "429 duplicate key body",
            status: 429,
            headers: Vec::new(),
            body: br#"{"error":{"type":"insufficient_quota","type":"x"}}"#.to_vec(),
            want: vec![bare_429()],
        },
        Case {
            name: "429 body over cap",
            status: 429,
            headers: Vec::new(),
            body: padded_quota(MAX_JSON_LINE_BYTES + 1),
            want: vec![bare_429()],
        },
    ];
    for code in QUOTA_CODES {
        cases.push(Case {
            name: code,
            status: 429,
            headers: tokens.clone(),
            body: body(&format!(r#"{{"type":"requests","code":"{code}"}}"#)),
            want: vec![tokens_hit, quota()],
        });
    }
    for (name, resets_at) in [
        ("resets_at negative", "-1"),
        ("resets_at fraction", "1.5"),
        ("resets_at string", "\"1800000030\""),
        ("resets_at overflow", "18446744073709551615"),
        ("resets_at missing", "null"),
    ] {
        cases.push(Case {
            name,
            status: 429,
            headers: Vec::new(),
            body: body(&format!(
                r#"{{"type":"{USAGE_LIMIT_TYPE}","resets_at":{resets_at}}}"#
            )),
            want: vec![usage(None)],
        });
    }
    cases
}

#[test]
fn each_status_and_body_maps_to_its_signals() {
    for case in mapping_cases() {
        let headers: Vec<(&str, &[u8])> = case.headers.clone();
        assert_eq!(
            parse(case.status, &headers, &case.body),
            case.want,
            "{}",
            case.name
        );
    }
}

fn padded_quota(len: usize) -> Vec<u8> {
    let mut b = body(r#"{"type":"insufficient_quota","pad":""}"#);
    let at = b.len() - 3;
    let pad = len - b.len();
    b.splice(at..at, std::iter::repeat_n(b'a', pad));
    b
}

#[test]
fn a_body_at_the_cap_is_read() {
    let b = padded_quota(MAX_JSON_LINE_BYTES);
    assert_eq!(b.len(), MAX_JSON_LINE_BYTES);
    assert_eq!(parse(429, &[], &b), vec![quota()]);
    assert_eq!(
        padded_quota(MAX_JSON_LINE_BYTES + 1).len(),
        MAX_JSON_LINE_BYTES + 1
    );
}

fn fixed_clock() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(NOW_MS)
}

#[test]
fn observe_response_keeps_blocking_signals_in_a_bound_sink() {
    let usage_body = body(&format!(
        r#"{{"type":"{USAGE_LIMIT_TYPE}","resets_at":{RESET_AT_S}}}"#
    ));
    let response = Response {
        status: 429,
        headers: &[],
        body: &usage_body,
    };
    let unbound = LimitSink::with_clock(fixed_clock);
    assert_eq!(observe_response(&unbound, &response, NOW_MS), 0);
    let sink = LimitSink::with_clock(fixed_clock);
    sink.bind(CredentialKind::CodexApiKey);
    assert_eq!(observe_response(&sink, &response, NOW_MS), 1);
    assert!(sink.blocked());
    assert_eq!(sink.drain().limits.len(), 1);
}
