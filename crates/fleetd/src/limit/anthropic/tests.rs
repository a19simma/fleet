//! Header, hostile-input and status mapping tables of the Anthropic API parser.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{LimitReason, LimitSource, LimitStatus, Window};

use super::{
    MAX_HEADER_VALUE_BYTES, RETRY_AFTER, Response, SPEND_LIMIT_CODE, WINDOW_HEADERS,
    observe_response, parse_response,
};
use crate::limit::{LimitSink, MAX_JSON_LINE_BYTES, Signal};

const NOW_MS: u64 = 1_800_000_000_000;
const RESET: &str = "2027-01-15T08:00:30Z";
const RESET_MS: u64 = 1_800_000_030_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Limit,
    Remaining,
    Reset,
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
    WINDOW_HEADERS
        .iter()
        .flat_map(|w| {
            [
                (w.window, Field::Limit, w.limit),
                (w.window, Field::Remaining, w.remaining),
                (w.window, Field::Reset, w.reset),
            ]
        })
        .collect()
}

fn good(field: Field) -> &'static str {
    match field {
        Field::Limit => "4000",
        Field::Remaining => "3999",
        Field::Reset => RESET,
    }
}

fn field_of(signal: &Signal, field: Field) -> Option<u64> {
    match field {
        Field::Limit => signal.limit,
        Field::Remaining => signal.remaining,
        Field::Reset => signal.reset_at_ms,
    }
}

fn expected(field: Field) -> u64 {
    match field {
        Field::Limit => 4000,
        Field::Remaining => 3999,
        Field::Reset => RESET_MS,
    }
}

fn spend_body() -> String {
    format!(
        r#"{{"type":"error","error":{{"type":"rate_limit_error","message":"m","details":{{"error_code":"{SPEND_LIMIT_CODE}"}}}}}}"#
    )
}

fn ok_window(window: Window) -> Signal {
    Signal {
        window,
        status: LimitStatus::Ok,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        observed_at_ms: NOW_MS,
        source: LimitSource::Header,
        reason: LimitReason::None,
    }
}

#[test]
fn the_window_headers_are_the_twelve_documented_names() {
    let names: Vec<&str> = all_headers().iter().map(|(_, _, n)| *n).collect();
    let mut want = Vec::new();
    for window in ["requests", "tokens", "input-tokens", "output-tokens"] {
        for field in ["limit", "remaining", "reset"] {
            want.push(format!("anthropic-ratelimit-{window}-{field}"));
        }
    }
    assert_eq!(names, want);
    let windows: Vec<Window> = WINDOW_HEADERS.iter().map(|w| w.window).collect();
    assert_eq!(
        windows,
        vec![
            Window::Requests,
            Window::Tokens,
            Window::InputTokens,
            Window::OutputTokens
        ]
    );
}

#[test]
fn each_header_alone_maps_to_its_window_and_field() {
    for (window, field, name) in all_headers() {
        let value = good(field);
        let signals = parse(200, &[(name, value.as_bytes())], b"");
        assert_eq!(signals.len(), 1, "{name}");
        let Some(signal) = signals.first() else {
            continue;
        };
        assert_eq!(signal.window, window, "{name}");
        assert_eq!(signal.status, LimitStatus::Ok, "{name}");
        assert_eq!(signal.reason, LimitReason::None, "{name}");
        assert_eq!(signal.source, LimitSource::Header, "{name}");
        for other in [Field::Limit, Field::Remaining, Field::Reset] {
            let want = (other == field).then(|| expected(field));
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
        Field::Reset => rows.extend([
            ("unix seconds", b"1800000030".to_vec()),
            ("bad month", b"2027-13-15T08:00:30Z".to_vec()),
            ("no zone", b"2027-01-15T08:00:30".to_vec()),
        ]),
        Field::Limit | Field::Remaining => rows.extend([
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
        let sibling = if field == Field::Limit {
            Field::Remaining
        } else {
            Field::Limit
        };
        let sibling_name = all_headers()
            .into_iter()
            .find(|(w, f, _)| *w == window && *f == sibling)
            .map(|(_, _, n)| n)
            .unwrap_or_default();
        for (case, value) in hostile(field) {
            let headers: [(&str, &[u8]); 2] = [
                (name, value.as_slice()),
                (sibling_name, good(sibling).as_bytes()),
            ];
            let signals = parse(200, &headers, b"");
            assert_eq!(signals.len(), 1, "{name} {case}");
            let Some(signal) = signals.first() else {
                continue;
            };
            assert_eq!(field_of(signal, field), None, "{name} {case}");
            assert_eq!(
                field_of(signal, sibling),
                Some(expected(sibling)),
                "{name} {case}"
            );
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
fn a_value_at_the_cap_is_read_and_one_past_is_dropped() {
    let name = "anthropic-ratelimit-requests-limit";
    let at_cap = format!("{}7", " ".repeat(MAX_HEADER_VALUE_BYTES - 1));
    let signals = parse(200, &[(name, at_cap.as_bytes())], b"");
    assert_eq!(signals.first().and_then(|s| s.limit), Some(7));
    let over = format!("{}7", " ".repeat(MAX_HEADER_VALUE_BYTES));
    assert_eq!(parse(200, &[(name, over.as_bytes())], b"").len(), 0);
}

#[test]
fn outer_spaces_and_tabs_are_trimmed_as_header_whitespace() {
    let name = "anthropic-ratelimit-tokens-remaining";
    for value in [" 3999", "3999 ", "\t3999\t"] {
        let signals = parse(200, &[(name, value.as_bytes())], b"");
        assert_eq!(
            signals.first().and_then(|s| s.remaining),
            Some(3999),
            "{value:?}"
        );
    }
}

#[test]
fn header_names_match_ascii_case_insensitively_and_nothing_else() {
    let accepted = [
        "anthropic-ratelimit-requests-limit",
        "Anthropic-Ratelimit-Requests-Limit",
        "ANTHROPIC-RATELIMIT-REQUESTS-LIMIT",
        "anthropic-RateLimit-requests-LIMIT",
    ];
    for name in accepted {
        assert_eq!(parse(200, &[(name, b"5")], b"").len(), 1, "{name}");
    }
    let refused = [
        " anthropic-ratelimit-requests-limit",
        "anthropic-ratelimit-requests-limit ",
        "anthropic_ratelimit_requests_limit",
        "anthropic-ratelimit-requests-limit:",
        "anthropic-ratelimit-requests",
        "anthropic-ratelimit-requests-limits",
        "x-anthropic-ratelimit-requests-limit",
        "anthropic-priority-input-tokens-limit",
        "anthropic-ratelimit-requests-l\u{131}mit",
        "anthropic-ratelimit-requests-limit\r",
        "",
    ];
    for name in refused {
        assert_eq!(parse(200, &[(name, b"5")], b"").len(), 0, "{name:?}");
    }
}

#[test]
fn a_repeated_header_drops_that_field() {
    let name = "anthropic-ratelimit-requests-limit";
    for second in [name, "Anthropic-Ratelimit-Requests-Limit"] {
        let headers: [(&str, &[u8]); 3] = [
            (name, b"5"),
            (second, b"5"),
            ("anthropic-ratelimit-requests-remaining", b"4"),
        ];
        let signals = parse(200, &headers, b"");
        assert_eq!(signals.len(), 1, "{second}");
        assert_eq!(signals.first().and_then(|s| s.limit), None, "{second}");
        assert_eq!(
            signals.first().and_then(|s| s.remaining),
            Some(4),
            "{second}"
        );
    }
}

#[test]
fn credential_headers_are_never_read() {
    let headers: [(&str, &[u8]); 3] = [
        ("x-api-key", b"5"),
        ("authorization", b"5"),
        ("anthropic-ratelimit-requests-limit-x-api-key", b"5"),
    ];
    assert_eq!(parse(200, &headers, b"").len(), 0);
    assert_eq!(parse(429, &headers, b"").len(), 1);
}

struct Case {
    name: &'static str,
    status: u16,
    headers: Vec<(&'static str, &'static [u8])>,
    body: String,
    want: Vec<Signal>,
}

fn exhausted(window: Window, reset_at_ms: Option<u64>) -> Signal {
    Signal {
        status: LimitStatus::Exhausted,
        reason: LimitReason::RateLimited,
        reset_at_ms,
        ..ok_window(window)
    }
}

fn spend() -> Signal {
    Signal {
        status: LimitStatus::Disabled,
        reason: LimitReason::SpendLimit,
        source: LimitSource::ErrorBody,
        ..ok_window(Window::Unknown)
    }
}

fn auth() -> Signal {
    Signal {
        status: LimitStatus::Disabled,
        reason: LimitReason::AuthFailed,
        ..ok_window(Window::Unknown)
    }
}

#[expect(clippy::too_many_lines, reason = "one row per status mapping")]
fn mapping_cases() -> Vec<Case> {
    let zero_tokens: Vec<(&str, &[u8])> = vec![
        ("anthropic-ratelimit-requests-remaining", b"10"),
        ("anthropic-ratelimit-tokens-remaining", b"0"),
        ("anthropic-ratelimit-tokens-reset", RESET.as_bytes()),
        (RETRY_AFTER, b"7"),
    ];
    let with_remaining = |window, remaining| Signal {
        remaining: Some(remaining),
        ..ok_window(window)
    };
    vec![
        Case {
            name: "200 windows ok",
            status: 200,
            headers: zero_tokens.clone(),
            body: String::new(),
            want: vec![
                with_remaining(Window::Requests, 10),
                Signal {
                    remaining: Some(0),
                    reset_at_ms: Some(RESET_MS),
                    ..ok_window(Window::Tokens)
                },
            ],
        },
        Case {
            name: "429 zero window exhausted at its reset",
            status: 429,
            headers: zero_tokens.clone(),
            body: String::new(),
            want: vec![
                with_remaining(Window::Requests, 10),
                Signal {
                    remaining: Some(0),
                    ..exhausted(Window::Tokens, Some(RESET_MS))
                },
            ],
        },
        Case {
            name: "429 zero window without reset takes retry-after",
            status: 429,
            headers: vec![
                ("anthropic-ratelimit-output-tokens-remaining", b"0"),
                (RETRY_AFTER, b"7"),
            ],
            body: String::new(),
            want: vec![Signal {
                remaining: Some(0),
                ..exhausted(Window::OutputTokens, Some(NOW_MS + 7_000))
            }],
        },
        Case {
            name: "429 every window zero",
            status: 429,
            headers: vec![
                ("anthropic-ratelimit-requests-remaining", b"0"),
                ("anthropic-ratelimit-tokens-remaining", b"0"),
                ("anthropic-ratelimit-input-tokens-remaining", b"0"),
                ("anthropic-ratelimit-output-tokens-remaining", b"0"),
            ],
            body: String::new(),
            want: [
                Window::Requests,
                Window::Tokens,
                Window::InputTokens,
                Window::OutputTokens,
            ]
            .into_iter()
            .map(|w| Signal {
                remaining: Some(0),
                ..exhausted(w, None)
            })
            .collect(),
        },
        Case {
            name: "429 no zero window gives unknown at retry-after",
            status: 429,
            headers: vec![
                ("anthropic-ratelimit-requests-remaining", b"3"),
                (RETRY_AFTER, b"30"),
            ],
            body: String::new(),
            want: vec![
                with_remaining(Window::Requests, 3),
                exhausted(Window::Unknown, Some(NOW_MS + 30_000)),
            ],
        },
        Case {
            name: "429 bare",
            status: 429,
            headers: Vec::new(),
            body: String::new(),
            want: vec![exhausted(Window::Unknown, None)],
        },
        Case {
            name: "429 retry-after zero",
            status: 429,
            headers: vec![(RETRY_AFTER, b"0")],
            body: String::new(),
            want: vec![exhausted(Window::Unknown, Some(NOW_MS))],
        },
        Case {
            name: "429 retry-after http date dropped",
            status: 429,
            headers: vec![(RETRY_AFTER, b"Wed, 21 Oct 2026 07:28:00 GMT")],
            body: String::new(),
            want: vec![exhausted(Window::Unknown, None)],
        },
        Case {
            name: "429 retry-after overflow on multiply dropped",
            status: 429,
            headers: vec![(RETRY_AFTER, b"18446744073709551")],
            body: String::new(),
            want: vec![exhausted(Window::Unknown, None)],
        },
        Case {
            name: "429 retry-after overflow on add dropped",
            status: 429,
            headers: vec![(RETRY_AFTER, b"18446744073709550")],
            body: String::new(),
            want: vec![exhausted(Window::Unknown, None)],
        },
        Case {
            name: "429 retry-after repeated dropped",
            status: 429,
            headers: vec![(RETRY_AFTER, b"7"), ("Retry-After", b"7")],
            body: String::new(),
            want: vec![exhausted(Window::Unknown, None)],
        },
        Case {
            name: "429 retry-after case variant read",
            status: 429,
            headers: vec![("RETRY-AFTER", b"7")],
            body: String::new(),
            want: vec![exhausted(Window::Unknown, Some(NOW_MS + 7_000))],
        },
        Case {
            name: "200 retry-after ignored",
            status: 200,
            headers: vec![
                ("anthropic-ratelimit-requests-remaining", b"0"),
                (RETRY_AFTER, b"7"),
            ],
            body: String::new(),
            want: vec![with_remaining(Window::Requests, 0)],
        },
        Case {
            name: "429 spend limit disabled",
            status: 429,
            headers: vec![("anthropic-ratelimit-requests-remaining", b"3")],
            body: spend_body(),
            want: vec![with_remaining(Window::Requests, 3), spend()],
        },
        Case {
            name: "429 spend limit beside a zero window",
            status: 429,
            headers: vec![("anthropic-ratelimit-tokens-remaining", b"0")],
            body: spend_body(),
            want: vec![
                Signal {
                    remaining: Some(0),
                    ..exhausted(Window::Tokens, None)
                },
                spend(),
            ],
        },
        Case {
            name: "200 spend body ignored",
            status: 200,
            headers: Vec::new(),
            body: spend_body(),
            want: Vec::new(),
        },
        Case {
            name: "400 spend body ignored",
            status: 400,
            headers: Vec::new(),
            body: spend_body(),
            want: Vec::new(),
        },
        Case {
            name: "401 auth failed",
            status: 401,
            headers: zero_tokens.clone(),
            body: spend_body(),
            want: vec![auth()],
        },
        Case {
            name: "403 auth failed",
            status: 403,
            headers: zero_tokens.clone(),
            body: String::new(),
            want: vec![auth()],
        },
        Case {
            name: "529 none",
            status: 529,
            headers: zero_tokens.clone(),
            body: spend_body(),
            want: Vec::new(),
        },
        Case {
            name: "500 none",
            status: 500,
            headers: zero_tokens.clone(),
            body: String::new(),
            want: Vec::new(),
        },
        Case {
            name: "503 none",
            status: 503,
            headers: zero_tokens.clone(),
            body: String::new(),
            want: Vec::new(),
        },
        Case {
            name: "499 windows ok",
            status: 499,
            headers: vec![("anthropic-ratelimit-requests-remaining", b"0")],
            body: String::new(),
            want: vec![with_remaining(Window::Requests, 0)],
        },
    ]
}

#[test]
fn each_status_maps_to_its_signals() {
    for case in mapping_cases() {
        let got = parse(case.status, &case.headers, case.body.as_bytes());
        assert_eq!(got, case.want, "{}", case.name);
    }
}

#[test]
fn a_spend_code_only_counts_at_its_documented_path() {
    let bodies = [
        (
            "error.type",
            format!(r#"{{"type":"error","error":{{"type":"{SPEND_LIMIT_CODE}"}}}}"#),
        ),
        (
            "top level",
            format!(r#"{{"error_code":"{SPEND_LIMIT_CODE}"}}"#),
        ),
        (
            "upper case",
            spend_body().replace(SPEND_LIMIT_CODE, &SPEND_LIMIT_CODE.to_uppercase()),
        ),
        (
            "number",
            r#"{"error":{"details":{"error_code":1}}}"#.to_owned(),
        ),
        (
            "duplicate error",
            format!(
                r#"{{"error":{{"details":{{"error_code":"{SPEND_LIMIT_CODE}"}}}},"error":{{}}}}"#
            ),
        ),
        (
            "duplicate code",
            format!(
                r#"{{"error":{{"details":{{"error_code":"x","error_code":"{SPEND_LIMIT_CODE}"}}}}}}"#
            ),
        ),
        (
            "over-long",
            format!(
                "{}{}",
                spend_body(),
                " ".repeat(MAX_JSON_LINE_BYTES + 1 - spend_body().len())
            ),
        ),
        ("truncated", spend_body().split_at(40).0.to_owned()),
        ("not json", SPEND_LIMIT_CODE.to_owned()),
    ];
    for (case, body) in bodies {
        let got = parse(429, &[], body.as_bytes());
        assert_eq!(got, vec![exhausted(Window::Unknown, None)], "{case}");
    }
    let at_cap = format!(
        "{}{}",
        spend_body(),
        " ".repeat(MAX_JSON_LINE_BYTES - spend_body().len())
    );
    assert_eq!(parse(429, &[], at_cap.as_bytes()), vec![spend()]);
}

fn fixed_clock() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(NOW_MS)
}

#[test]
fn observe_response_keeps_blocking_signals_in_a_bound_sink() {
    let sink = LimitSink::with_clock(fixed_clock);
    let response = Response {
        status: 429,
        headers: &[("anthropic-ratelimit-tokens-remaining", b"0")],
        body: b"",
    };
    assert_eq!(observe_response(&sink, &response, NOW_MS), 0);
    sink.bind(CredentialKind::AnthropicApiKey);
    assert_eq!(observe_response(&sink, &response, NOW_MS), 1);
    assert!(sink.blocked());
    let ok = Response {
        status: 529,
        headers: &[],
        body: b"",
    };
    assert_eq!(observe_response(&sink, &ok, NOW_MS), 0);
}
