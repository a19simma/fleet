//! Fixtures of Claude Code 2.1.289 stream-json limit lines and hostile variants.
//!
//! Every fixture copies the field names and enums of the `rate_limit_event` and `result`
//! schemas inside the Claude Code 2.1.289 binary, the version `deploy/template/box/mise.toml`
//! pins. Values are made up.

use fleet_core::limit::{LimitReason, LimitSource, LimitStatus, MAX_UTILIZATION_BP, Window};

use super::{MODELED_VERSION, parse_line};
use crate::limit::{MAX_JSON_LINE_BYTES, Signal};

const NOW: u64 = 1_700_000_000_000;

const REJECTED_FIVE_HOUR: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1700003600,"rateLimitType":"five_hour","utilization":1,"isUsingOverage":false,"overageStatus":"rejected"},"uuid":"0b5c","session_id":"s1"}"#;

const WARNING_SEVEN_DAY: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1700500000,"rateLimitType":"seven_day","utilization":0.8,"unifiedWindows":{"five_hour":{"utilization":0.1,"resetsAt":1700003600}}},"uuid":"0b5d","session_id":"s1"}"#;

const ALLOWED_BARE: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"},"uuid":"0b5e","session_id":"s1"}"#;

const RESULT_429: &str = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"duration_ms":10,"result":"API Error: 429","session_id":"s1"}"#;

const RESULT_LIMIT_TEXT: &str = "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"api_error_status\":null,\"result\":\"You've hit your session limit \u{b7} resets 3pm (UTC)\",\"session_id\":\"s1\"}";

const CLI_LIMIT_TEXT: &str = "You've hit your limit \u{b7} resets 3pm";

fn rate_limit(info: &str) -> String {
    format!(r#"{{"type":"rate_limit_event","rate_limit_info":{info},"uuid":"u","session_id":"s"}}"#)
}

fn result(fields: &str) -> String {
    format!(r#"{{"type":"result","subtype":"success",{fields},"session_id":"s"}}"#)
}

fn parse(line: &str) -> Option<Signal> {
    parse_line(line.as_bytes(), NOW)
}

const fn cli(window: Window, status: LimitStatus, reason: LimitReason) -> Signal {
    Signal {
        window,
        status,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        observed_at_ms: NOW,
        source: LimitSource::CliEvent,
        reason,
    }
}

#[test]
fn fixtures_model_the_pinned_claude_code_version() {
    let pin = include_str!("../../../../../deploy/template/box/mise.toml");
    assert!(pin.contains(&format!("claude = \"{MODELED_VERSION}\"")));
}

#[test]
fn a_rejected_rate_limit_event_maps_window_status_reset_and_utilization() {
    assert_eq!(
        parse(REJECTED_FIVE_HOUR),
        Some(Signal {
            utilization_bp: Some(MAX_UTILIZATION_BP),
            reset_at_ms: Some(1_700_003_600_000),
            ..cli(
                Window::FiveHour,
                LimitStatus::Exhausted,
                LimitReason::UsageLimit
            )
        })
    );
}

#[test]
fn an_allowed_warning_event_is_a_warning_with_no_reason() {
    assert_eq!(
        parse(WARNING_SEVEN_DAY),
        Some(Signal {
            utilization_bp: Some(8_000),
            reset_at_ms: Some(1_700_500_000_000),
            ..cli(Window::SevenDay, LimitStatus::Warning, LimitReason::None)
        })
    );
}

#[test]
fn an_allowed_event_with_no_window_is_ok_in_the_unknown_window() {
    assert_eq!(
        parse(ALLOWED_BARE),
        Some(cli(Window::Unknown, LimitStatus::Ok, LimitReason::None))
    );
}

#[test]
fn every_rate_limit_type_maps_to_one_window() {
    for (name, window) in [
        ("five_hour", Window::FiveHour),
        ("seven_day", Window::SevenDay),
        ("seven_day_opus", Window::SevenDayOpus),
        ("seven_day_sonnet", Window::SevenDaySonnet),
        ("seven_day_overage_included", Window::Unknown),
        ("overage", Window::Unknown),
    ] {
        let line = rate_limit(&format!(
            r#"{{"status":"allowed","rateLimitType":"{name}"}}"#
        ));
        assert_eq!(parse(&line).map(|s| s.window), Some(window), "{name}");
    }
}

#[test]
fn utilization_above_one_saturates_at_the_cap() {
    for (raw, bp) in [("0", 0), ("0.12345", 1_235), ("1", 10_000), ("1.7", 10_000)] {
        let line = rate_limit(&format!(r#"{{"status":"allowed","utilization":{raw}}}"#));
        assert_eq!(
            parse(&line).and_then(|s| s.utilization_bp),
            Some(bp),
            "{raw}"
        );
    }
}

#[test]
fn a_result_with_api_error_status_429_is_exhausted_rate_limited() {
    assert_eq!(
        parse(RESULT_429),
        Some(cli(
            Window::Unknown,
            LimitStatus::Exhausted,
            LimitReason::RateLimited
        ))
    );
}

#[test]
fn a_result_with_529_or_any_5xx_produces_nothing() {
    for code in [500, 502, 503, 529, 599] {
        let line = result(&format!(
            r#""is_error":true,"api_error_status":{code},"result":"You've hit your session limit""#
        ));
        assert_eq!(parse(&line), None, "{code}");
    }
}

#[test]
fn the_limit_text_in_an_error_result_is_exhausted_usage_limit_with_no_reset() {
    assert_eq!(
        parse(RESULT_LIMIT_TEXT),
        Some(cli(
            Window::Unknown,
            LimitStatus::Exhausted,
            LimitReason::UsageLimit
        ))
    );
}

#[test]
fn the_limit_text_as_a_bare_cli_line_is_exhausted_usage_limit_with_no_reset() {
    for line in [
        CLI_LIMIT_TEXT,
        "You've hit your weekly limit",
        "You've hit your Opus limit \u{b7} resets Nov 20",
    ] {
        assert_eq!(
            parse(line),
            Some(cli(
                Window::Unknown,
                LimitStatus::Exhausted,
                LimitReason::UsageLimit
            )),
            "{line}"
        );
    }
}

#[test]
fn the_limit_text_in_a_successful_result_is_not_a_signal() {
    let line = result(r#""is_error":false,"result":"You've hit your session limit""#);
    assert_eq!(parse(&line), None);
}

#[test]
fn other_stream_json_lines_produce_nothing() {
    for line in [
        r#"{"type":"system","subtype":"init","model":"m"}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"You've hit your limit"}]}}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#,
        "",
        "plain output",
    ] {
        assert_eq!(parse(line), None, "{line}");
    }
}

fn padded(len: usize) -> String {
    let head = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"},"pad":""#;
    let tail = r#""}"#;
    format!("{head}{}{tail}", "x".repeat(len - head.len() - tail.len()))
}

#[test]
fn a_line_at_the_cap_parses_and_one_byte_over_drops() {
    let at = padded(MAX_JSON_LINE_BYTES);
    assert_eq!(at.len(), MAX_JSON_LINE_BYTES);
    assert!(parse(&at).is_some());
    let over = padded(MAX_JSON_LINE_BYTES + 1);
    assert_eq!(parse(&over), None);
}

#[test]
fn hostile_lines_drop_without_panicking() {
    let cases = [
        ("negative reset", rate_limit(r#"{"status":"rejected","resetsAt":-1}"#)),
        ("fraction reset", rate_limit(r#"{"status":"rejected","resetsAt":1.5}"#)),
        ("exponent reset", rate_limit(r#"{"status":"rejected","resetsAt":1e9}"#)),
        ("string reset", rate_limit(r#"{"status":"rejected","resetsAt":"1700000000"}"#)),
        ("overflow reset", rate_limit(r#"{"status":"rejected","resetsAt":99999999999999999999999}"#)),
        ("reset ms overflow", rate_limit(r#"{"status":"rejected","resetsAt":18446744073709551615}"#)),
        ("null reset", rate_limit(r#"{"status":"rejected","resetsAt":null}"#)),
        ("negative utilization", rate_limit(r#"{"status":"allowed","utilization":-0.1}"#)),
        ("string utilization", rate_limit(r#"{"status":"allowed","utilization":"0.5"}"#)),
        ("bool utilization", rate_limit(r#"{"status":"allowed","utilization":true}"#)),
        ("huge utilization", rate_limit(r#"{"status":"allowed","utilization":1e400}"#)),
        ("string status code", result(r#""is_error":true,"api_error_status":"429""#)),
        ("float status code", result(r#""is_error":true,"api_error_status":429.0"#)),
        ("negative status code", result(r#""is_error":true,"api_error_status":-429"#)),
        ("wide status code", result(r#""is_error":true,"api_error_status":65965"#)),
        ("info array", rate_limit("[]")),
        ("info string", rate_limit(r#""rejected""#)),
        ("info null", rate_limit("null")),
        ("no info", r#"{"type":"rate_limit_event","uuid":"u"}"#.to_owned()),
        ("numeric status", rate_limit(r#"{"status":1}"#)),
        ("unknown status", rate_limit(r#"{"status":"blocked"}"#)),
        ("status case", rate_limit(r#"{"status":"Rejected"}"#)),
        ("numeric window", rate_limit(r#"{"status":"rejected","rateLimitType":5}"#)),
        ("unknown window", rate_limit(r#"{"status":"rejected","rateLimitType":"hourly"}"#)),
        ("type array", r#"{"type":["rate_limit_event"],"rate_limit_info":{"status":"rejected"}}"#.to_owned()),
        ("nested status object", rate_limit(r#"{"status":{"status":"rejected"}}"#)),
        ("top-level array", format!("[{REJECTED_FIVE_HOUR}]")),
        ("json string", format!("{REJECTED_FIVE_HOUR:?}")),
        ("trailing garbage", format!("{REJECTED_FIVE_HOUR} x")),
        ("two objects", format!("{REJECTED_FIVE_HOUR}{REJECTED_FIVE_HOUR}")),
        ("escaped nel", rate_limit(r#"{"status":"rejected\u0085"}"#)),
        ("raw nel", rate_limit("{\"status\":\"rejected\u{85}\"}")),
        ("escaped line separator", rate_limit(r#"{"status":"rejected\u2028"}"#)),
        ("raw line separator", rate_limit("{\"status\":\"rejected\u{2028}\"}")),
        ("separator in type", "{\"type\":\"rate_limit_event\u{2028}\",\"rate_limit_info\":{\"status\":\"rejected\"}}".to_owned()),
        ("duplicate type", r#"{"type":"system","type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#.to_owned()),
        ("duplicate status", rate_limit(r#"{"status":"allowed","status":"rejected"}"#)),
        ("duplicate nested", rate_limit(r#"{"status":"rejected","unifiedWindows":{"five_hour":{"utilization":0.1,"utilization":0.2}}}"#)),
        ("duplicate in result", result(r#""is_error":true,"api_error_status":200,"api_error_status":429"#)),
        ("deep nesting", rate_limit(&format!("{{\"status\":\"rejected\",\"x\":{}{}}}", "[".repeat(512), "]".repeat(512)))),
        ("text with separator", "You've hit your\u{2028}limit".to_owned()),
        ("text long qualifier", format!("You've hit your {} limit", "a".repeat(80))),
        ("text prefixed", "Xyou've hit your limit".to_owned()),
        ("text glued qualifier", "You've hit your sessionlimit".to_owned()),
        ("text separator in qualifier", "You've hit your se\u{2028}ssion limit".to_owned()),
        ("text limitless", "You've hit your limitation".to_owned()),
        ("text curly apostrophe", "You\u{2019}ve hit your limit".to_owned()),
    ];
    for (name, line) in &cases {
        assert_eq!(parse(line), None, "{name}");
    }
    assert_eq!(
        parse_line(
            b"{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\xff\"}}",
            NOW
        ),
        None
    );
    assert_eq!(parse_line(b"You've hit your \xff limit", NOW), None);
}

const FIVE_HOURS_MS: u64 = 5 * 60 * 60 * 1_000;
const SEVEN_DAYS_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const THIRTY_FIVE_DAYS_S: u64 = 35 * 24 * 60 * 60;
const NOW_S: u64 = NOW / 1_000;

fn reset_of(kind: Option<&str>, resets_at: u64) -> Option<u64> {
    let window = kind.map_or_else(String::new, |k| format!(r#","rateLimitType":"{k}""#));
    let line = rate_limit(&format!(
        r#"{{"status":"rejected","resetsAt":{resets_at}{window}}}"#
    ));
    parse(&line).and_then(|s| s.reset_at_ms)
}

#[test]
fn a_forged_reset_is_capped_at_the_window_length_from_the_observation() {
    let forged = NOW_S + THIRTY_FIVE_DAYS_S;
    for (kind, cap) in [
        (Some("five_hour"), FIVE_HOURS_MS),
        (Some("seven_day"), SEVEN_DAYS_MS),
        (Some("seven_day_opus"), SEVEN_DAYS_MS),
        (Some("seven_day_sonnet"), SEVEN_DAYS_MS),
        (Some("seven_day_overage_included"), FIVE_HOURS_MS),
        (Some("overage"), FIVE_HOURS_MS),
        (None, FIVE_HOURS_MS),
    ] {
        assert_eq!(reset_of(kind, forged), Some(NOW + cap), "{kind:?}");
    }
}

#[test]
fn reset_cap_hostile_table() {
    let five = FIVE_HOURS_MS / 1_000;
    let seven = SEVEN_DAYS_MS / 1_000;
    let rows: [(&str, Option<&str>, u64, Option<u64>); 12] = [
        (
            "five_hour inside",
            Some("five_hour"),
            NOW_S + 60,
            Some(NOW + 60_000),
        ),
        (
            "five_hour at cap",
            Some("five_hour"),
            NOW_S + five,
            Some(NOW + FIVE_HOURS_MS),
        ),
        (
            "five_hour cap plus 1s",
            Some("five_hour"),
            NOW_S + five + 1,
            Some(NOW + FIVE_HOURS_MS),
        ),
        (
            "five_hour 7d",
            Some("five_hour"),
            NOW_S + seven,
            Some(NOW + FIVE_HOURS_MS),
        ),
        (
            "seven_day at cap",
            Some("seven_day"),
            NOW_S + seven,
            Some(NOW + SEVEN_DAYS_MS),
        ),
        (
            "seven_day cap plus 1s",
            Some("seven_day"),
            NOW_S + seven + 1,
            Some(NOW + SEVEN_DAYS_MS),
        ),
        (
            "overage 6h",
            Some("overage"),
            NOW_S + five + 3_600,
            Some(NOW + FIVE_HOURS_MS),
        ),
        (
            "unknown 6h",
            None,
            NOW_S + five + 3_600,
            Some(NOW + FIVE_HOURS_MS),
        ),
        (
            "past reset kept",
            Some("five_hour"),
            NOW_S - 60,
            Some(NOW - 60_000),
        ),
        ("zero reset kept", Some("seven_day"), 0, Some(0)),
        (
            "i64 max seconds",
            Some("seven_day_opus"),
            i64::MAX.unsigned_abs() / 1_000,
            Some(NOW + SEVEN_DAYS_MS),
        ),
        ("u64 overflow drops", Some("five_hour"), u64::MAX, None),
    ];
    for (name, kind, resets_at, want) in rows {
        assert_eq!(reset_of(kind, resets_at), want, "{name}");
    }
}

#[test]
fn the_bare_limit_text_keeps_no_reset_so_the_server_cooldown_applies() {
    assert_eq!(parse(CLI_LIMIT_TEXT).map(|s| s.reset_at_ms), Some(None));
    assert_eq!(parse(RESULT_LIMIT_TEXT).map(|s| s.reset_at_ms), Some(None));
}

#[test]
fn a_401_or_403_result_reports_disabled_auth_failed() {
    for code in [401, 403] {
        let line = result(&format!(r#""is_error":true,"api_error_status":{code}"#));
        assert_eq!(
            parse(&line),
            Some(cli(
                Window::Unknown,
                LimitStatus::Disabled,
                LimitReason::AuthFailed
            )),
            "{code}"
        );
    }
}
