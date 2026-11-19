//! Caps, hostile-input tables and collector rules of the limit primitives.

use std::time::Duration;

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{
    LimitReason, LimitSource, LimitStatus, MAX_LIMIT_OBSERVATIONS, MAX_RESET_AHEAD, Window,
};
use fleet_proto::v1::{LimitStatus as WireStatus, LimitWindow as WireWindow};

use super::{
    Collector, HeaderDrop, JsonLine, MAX_HEADER_VALUE_BYTES, MAX_JSON_LINE_BYTES, Signal,
    check_header_value, parse_go_duration, parse_rfc3339_ms, parse_u64, read_header_value,
    read_json_line, status_signal,
};

const NOW_MS: u64 = 1_800_000_000_000;

fn hostile(base: &str) -> Vec<(&'static str, String)> {
    let mid = base.len() / 2;
    let (head, tail) = base.split_at(mid);
    vec![
        ("cr", format!("{base}\r")),
        ("lf", format!("{base}\n")),
        ("crlf", format!("{head}\r\n{tail}")),
        ("nul", format!("{base}\0")),
        ("nel", format!("{base}\u{85}")),
        ("u2028", format!("{base}\u{2028}")),
        ("plus", format!("+{base}")),
        ("minus", format!("-{base}")),
        ("empty", String::new()),
        ("lead space", format!(" {base}")),
        ("trail space", format!("{base} ")),
        ("inner space", format!("{head} {tail}")),
        ("tab", format!("\t{base}")),
    ]
}

#[test]
fn parse_u64_accepts_ascii_digits_up_to_u64_max() {
    assert_eq!(parse_u64("42"), Some(42));
    assert_eq!(parse_u64("0"), Some(0));
    assert_eq!(parse_u64("18446744073709551615"), Some(u64::MAX));
}

#[test]
fn parse_u64_drops_every_hostile_input() {
    let mut table = hostile("42");
    table.extend([
        ("arabic-indic digits", "\u{664}\u{662}".to_owned()),
        ("fullwidth digits", "\u{ff14}\u{ff12}".to_owned()),
        ("exponent", "4e2".to_owned()),
        ("upper exponent", "4E2".to_owned()),
        ("overflow", "18446744073709551616".to_owned()),
        ("over-long", "0".repeat(21)),
        ("decimal", "4.2".to_owned()),
        ("hex", "0x2a".to_owned()),
    ]);
    for (label, input) in table {
        assert_eq!(parse_u64(&input), None, "{label}");
    }
}

#[test]
fn parse_rfc3339_reads_utc_offsets_and_fractions() {
    let base = 1_763_555_696_000;
    assert_eq!(parse_rfc3339_ms("2025-11-19T12:34:56Z"), Some(base));
    assert_eq!(parse_rfc3339_ms("2025-11-19t12:34:56z"), Some(base));
    assert_eq!(
        parse_rfc3339_ms("2025-11-19T12:34:56.789Z"),
        Some(base + 789)
    );
    assert_eq!(parse_rfc3339_ms("2025-11-19T12:34:56.7Z"), Some(base + 700));
    assert_eq!(
        parse_rfc3339_ms("2025-11-19T12:34:56.123456789+00:00"),
        Some(base + 123)
    );
    assert_eq!(parse_rfc3339_ms("2025-11-19T14:34:56+02:00"), Some(base));
    assert_eq!(parse_rfc3339_ms("2025-11-19T10:04:56-02:30"), Some(base));
    assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_rfc3339_ms("2024-02-29T00:00:00Z"),
        Some(1_709_164_800_000)
    );
}

#[test]
fn parse_rfc3339_drops_every_hostile_input() {
    let mut table = hostile("2025-11-19T12:34:56Z");
    table.extend([
        ("fullwidth digit", "\u{ff12}025-11-19T12:34:56Z".to_owned()),
        (
            "arabic-indic digit",
            "2025-11-19T12:34:5\u{666}Z".to_owned(),
        ),
        ("exponent", "2025-11-19T12:34:5e1Z".to_owned()),
        ("month overflow", "2025-13-19T12:34:56Z".to_owned()),
        ("day overflow", "2025-02-29T12:34:56Z".to_owned()),
        ("hour overflow", "2025-11-19T24:00:00Z".to_owned()),
        ("leap second", "2025-12-31T23:59:60Z".to_owned()),
        ("offset overflow", "2025-11-19T12:34:56+24:00".to_owned()),
        ("five digit year", "12025-11-19T12:34:56Z".to_owned()),
        ("before epoch", "1969-12-31T23:59:59Z".to_owned()),
        ("space separator", "2025-11-19 12:34:56Z".to_owned()),
        ("no offset", "2025-11-19T12:34:56".to_owned()),
        ("empty fraction", "2025-11-19T12:34:56.Z".to_owned()),
        (
            "ten digit fraction",
            "2025-11-19T12:34:56.1234567890Z".to_owned(),
        ),
        (
            "over-long",
            format!("2025-11-19T12:34:56.123456789+00:00{}", "0"),
        ),
    ]);
    for (label, input) in table {
        assert_eq!(parse_rfc3339_ms(&input), None, "{label}");
    }
}

#[test]
fn parse_go_duration_reads_openai_reset_shapes() {
    assert_eq!(parse_go_duration("6m0s"), Some(Duration::from_secs(360)));
    assert_eq!(parse_go_duration("1h30m"), Some(Duration::from_secs(5_400)));
    assert_eq!(parse_go_duration("250ms"), Some(Duration::from_millis(250)));
    assert_eq!(
        parse_go_duration("1.5s"),
        Some(Duration::from_millis(1_500))
    );
    assert_eq!(parse_go_duration(".5s"), Some(Duration::from_millis(500)));
    assert_eq!(parse_go_duration("20us"), Some(Duration::from_micros(20)));
    assert_eq!(parse_go_duration("7ns"), Some(Duration::from_nanos(7)));
    assert_eq!(parse_go_duration("0"), Some(Duration::ZERO));
    assert_eq!(
        parse_go_duration("2562047h47m16.854775807s"),
        Some(Duration::from_nanos(i64::MAX.unsigned_abs()))
    );
}

#[test]
fn parse_go_duration_drops_every_hostile_input() {
    let mut table = hostile("6m0s");
    table.extend([
        ("arabic-indic digit", "\u{666}s".to_owned()),
        ("fullwidth digit", "\u{ff16}s".to_owned()),
        ("micro sign unit", "6\u{b5}s".to_owned()),
        ("exponent", "6e2s".to_owned()),
        ("overflow", "2562047h47m16.854775808s".to_owned()),
        ("huge integer", "99999999999999999999999h".to_owned()),
        ("over-long", "1s".repeat(33)),
        ("no unit", "6".to_owned()),
        ("bare unit", "s".to_owned()),
        ("bare dot", ".s".to_owned()),
        ("unknown unit", "6d".to_owned()),
        ("upper unit", "6S".to_owned()),
        ("repeated unit", "1s1s".to_owned()),
        ("repeated minute", "1m0s1m".to_owned()),
        ("units out of order", "1s1m".to_owned()),
        ("unit-less tail", "1m5".to_owned()),
        ("negative", "-1s".to_owned()),
        ("bare number", "5".to_owned()),
    ]);
    for (label, input) in table {
        assert_eq!(parse_go_duration(&input), None, "{label}");
    }
}

#[test]
fn header_value_at_cap_is_kept_and_one_byte_over_is_dropped() {
    let at_cap = "a".repeat(8);
    assert_eq!(check_header_value(at_cap.as_bytes(), 8), Ok(at_cap));
    let over = "a".repeat(9);
    assert_eq!(
        check_header_value(over.as_bytes(), 8),
        Err(HeaderDrop::TooLong)
    );
    let chars_under_bytes_over = "\u{e9}".repeat(5);
    assert!(chars_under_bytes_over.chars().count() <= 8);
    assert_eq!(
        check_header_value(chars_under_bytes_over.as_bytes(), 8),
        Err(HeaderDrop::TooLong)
    );
}

#[test]
fn header_value_default_cap_is_256_bytes() {
    let at_cap = "1".repeat(MAX_HEADER_VALUE_BYTES);
    assert_eq!(read_header_value(at_cap.as_bytes()), Some(at_cap));
    let over = "1".repeat(MAX_HEADER_VALUE_BYTES + 1);
    assert_eq!(read_header_value(over.as_bytes()), None);
}

#[test]
fn header_value_trims_ows_and_drops_control_and_non_ascii_bytes() {
    assert_eq!(
        check_header_value(&b" \t42 \t"[..], 16),
        Ok("42".to_owned())
    );
    for (label, input) in [
        ("cr", "4\r2"),
        ("lf", "4\n2"),
        ("crlf", "42\r\n"),
        ("nul", "4\u{0}2"),
        ("del", "4\u{7f}2"),
        ("nel", "4\u{85}2"),
        ("u2028", "4\u{2028}2"),
        ("non-ascii digit", "\u{664}\u{662}"),
    ] {
        assert_eq!(
            check_header_value(input.as_bytes(), 16),
            Err(HeaderDrop::Hostile),
            "{label}"
        );
    }
}

async fn lines(input: &[u8], cap: usize) -> Vec<JsonLine> {
    let mut reader = tokio::io::BufReader::with_capacity(4, input);
    let mut out = Vec::new();
    for _ in 0..16 {
        match read_json_line(&mut reader, cap).await {
            Ok(JsonLine::Eof) | Err(_) => break,
            Ok(line) => out.push(line),
        }
    }
    out
}

#[tokio::test]
async fn json_line_at_cap_is_kept_and_one_byte_over_is_dropped() {
    assert_eq!(
        lines(b"12345678\n123456789\nnext\n", 8).await,
        [
            JsonLine::Line(b"12345678".to_vec()),
            JsonLine::TooLong,
            JsonLine::Line(b"next".to_vec()),
        ]
    );
}

#[tokio::test]
async fn json_line_cap_counts_bytes_not_chars() {
    let line = format!("{}\nok\n", "\u{e9}".repeat(5));
    assert_eq!(
        lines(line.as_bytes(), 8).await,
        [JsonLine::TooLong, JsonLine::Line(b"ok".to_vec())]
    );
}

#[tokio::test]
async fn json_line_without_newline_obeys_the_cap_at_eof() {
    assert_eq!(
        lines(b"12345678", 8).await,
        [JsonLine::Line(b"12345678".to_vec())]
    );
    assert_eq!(lines(b"123456789", 8).await, [JsonLine::TooLong]);
}

#[tokio::test]
async fn json_line_default_cap_is_64_kib() {
    let at_cap = format!("{}\n", "x".repeat(MAX_JSON_LINE_BYTES));
    let got = lines(at_cap.as_bytes(), MAX_JSON_LINE_BYTES).await;
    assert!(matches!(got.as_slice(), [JsonLine::Line(l)] if l.len() == MAX_JSON_LINE_BYTES));
    let over = format!("{}\n", "x".repeat(MAX_JSON_LINE_BYTES + 1));
    assert_eq!(
        lines(over.as_bytes(), MAX_JSON_LINE_BYTES).await,
        [JsonLine::TooLong]
    );
}

#[test]
fn overload_statuses_produce_no_signal() {
    for code in [500, 502, 503, 504, 529, 599, 200, 400, 404] {
        assert_eq!(status_signal(code), None, "{code}");
    }
    assert_eq!(
        status_signal(429),
        Some((LimitStatus::Exhausted, LimitReason::RateLimited))
    );
    for code in [401, 403] {
        assert_eq!(
            status_signal(code),
            Some((LimitStatus::Disabled, LimitReason::AuthFailed)),
            "{code}"
        );
    }
}

fn signal(window: Window, status: LimitStatus, observed_at_ms: u64) -> Signal {
    Signal {
        window,
        status,
        remaining: Some(0),
        limit: Some(100),
        utilization_bp: Some(5_000),
        reset_at_ms: Some(NOW_MS + 1_000),
        observed_at_ms,
        source: LimitSource::Header,
        reason: LimitReason::RateLimited,
    }
}

fn bound(cap: usize) -> Collector {
    let mut collector = Collector::with_cap(cap);
    collector.bind(CredentialKind::AnthropicApiKey);
    collector
}

#[test]
fn an_unbound_collector_drops_every_signal() {
    let mut collector = Collector::with_cap(MAX_LIMIT_OBSERVATIONS);
    assert!(!collector.observe(
        signal(Window::Requests, LimitStatus::Exhausted, NOW_MS),
        NOW_MS
    ));
    assert!(!collector.blocked());
    assert_eq!(collector.drain().limits.len(), 0);
}

#[test]
fn signals_outside_the_wire_ranges_are_dropped_and_edges_kept() {
    let reset_edge = NOW_MS + u64::try_from(MAX_RESET_AHEAD.as_millis()).unwrap_or(u64::MAX);
    let wire_max = i64::MAX.unsigned_abs();
    let base = signal(Window::Requests, LimitStatus::Ok, NOW_MS);
    let kept = [
        Signal {
            utilization_bp: Some(10_000),
            ..base
        },
        Signal {
            reset_at_ms: Some(reset_edge),
            ..base
        },
        Signal {
            remaining: Some(wire_max),
            ..base
        },
        Signal {
            limit: Some(wire_max),
            ..base
        },
        Signal {
            source: LimitSource::Probe,
            ..base
        },
    ];
    for (index, sig) in kept.into_iter().enumerate() {
        assert!(bound(1).observe(sig, NOW_MS), "kept {index}");
    }
    let dropped = [
        (
            "manual",
            Signal {
                source: LimitSource::Manual,
                ..base
            },
        ),
        (
            "utilization",
            Signal {
                utilization_bp: Some(10_001),
                ..base
            },
        ),
        (
            "reset ahead",
            Signal {
                reset_at_ms: Some(reset_edge + 1),
                ..base
            },
        ),
        (
            "remaining",
            Signal {
                remaining: Some(wire_max + 1),
                ..base
            },
        ),
        (
            "limit",
            Signal {
                limit: Some(wire_max + 1),
                ..base
            },
        ),
        (
            "observed",
            Signal {
                observed_at_ms: wire_max + 1,
                ..base
            },
        ),
    ];
    for (label, sig) in dropped {
        let mut collector = bound(1);
        assert!(!collector.observe(sig, NOW_MS), "{label}");
        assert_eq!(collector.drain().limits.len(), 0, "{label}");
    }
}

#[test]
fn the_newest_signal_per_window_wins() {
    let mut collector = bound(MAX_LIMIT_OBSERVATIONS);
    assert!(collector.observe(signal(Window::Tokens, LimitStatus::Ok, NOW_MS), NOW_MS));
    assert!(!collector.observe(
        signal(Window::Tokens, LimitStatus::Exhausted, NOW_MS - 1),
        NOW_MS
    ));
    assert!(!collector.blocked());
    assert!(collector.observe(
        signal(Window::Tokens, LimitStatus::Warning, NOW_MS + 1),
        NOW_MS
    ));
    let drained = collector.drain();
    assert_eq!(drained.limits.len(), 1);
    assert_eq!(
        drained.limits.first().map(|l| l.status),
        Some(WireStatus::Warning.into())
    );
}

#[test]
fn a_full_collector_evicts_the_oldest_window_and_never_passes_its_cap() {
    let mut collector = bound(2);
    assert!(collector.observe(
        signal(Window::Requests, LimitStatus::Ok, NOW_MS + 5),
        NOW_MS
    ));
    assert!(collector.observe(signal(Window::Tokens, LimitStatus::Ok, NOW_MS + 1), NOW_MS));
    assert!(!collector.observe(signal(Window::Balance, LimitStatus::Ok, NOW_MS), NOW_MS));
    assert!(collector.observe(
        signal(Window::InputTokens, LimitStatus::Ok, NOW_MS + 9),
        NOW_MS
    ));
    let mut windows: Vec<i32> = collector.drain().limits.iter().map(|l| l.window).collect();
    windows.sort_unstable();
    let mut want = vec![
        i32::from(WireWindow::Requests),
        i32::from(WireWindow::InputTokens),
    ];
    want.sort_unstable();
    assert_eq!(windows, want);
}

#[test]
fn every_window_fits_under_the_shared_report_cap() {
    let mut collector = bound(MAX_LIMIT_OBSERVATIONS);
    for (offset, window) in (0_u64..).zip(Window::ALL) {
        assert!(collector.observe(signal(*window, LimitStatus::Ok, NOW_MS + offset), NOW_MS));
    }
    let drained = collector.drain();
    assert_eq!(drained.limits.len(), Window::ALL.len());
    assert!(drained.limits.len() <= MAX_LIMIT_OBSERVATIONS);
    assert_eq!(collector.drain().limits.len(), 0);
}

#[test]
fn only_exhausted_or_disabled_before_exit_blocks() {
    for (status, blocks) in [
        (LimitStatus::Ok, false),
        (LimitStatus::Warning, false),
        (LimitStatus::Exhausted, true),
        (LimitStatus::Disabled, true),
    ] {
        let mut before = bound(4);
        assert!(before.observe(signal(Window::Requests, status, NOW_MS), NOW_MS));
        before.mark_exit();
        assert_eq!(before.blocked(), blocks, "{status}");
        assert_eq!(before.drain().blocked, blocks, "{status}");
        let mut after = bound(4);
        after.mark_exit();
        assert!(after.observe(signal(Window::Requests, status, NOW_MS), NOW_MS));
        assert!(!after.blocked(), "{status}");
    }
}

#[test]
fn drained_observations_carry_the_bound_kind_and_wire_enums() {
    let mut collector = bound(4);
    assert!(collector.observe(
        signal(Window::FiveHour, LimitStatus::Exhausted, NOW_MS),
        NOW_MS
    ));
    let drained = collector.drain();
    let wire = drained.limits.first().cloned().unwrap_or_default();
    assert_eq!(wire.kind, "anthropic_api_key");
    assert_eq!(wire.window, i32::from(WireWindow::FiveHour));
    assert_eq!(wire.status, i32::from(WireStatus::Exhausted));
    assert_eq!(wire.source, i32::from(fleet_proto::v1::LimitSource::Header));
    assert_eq!(
        wire.reason,
        i32::from(fleet_proto::v1::LimitReason::RateLimited)
    );
    assert_eq!(wire.remaining, Some(0));
    assert_eq!(wire.limit, Some(100));
    assert_eq!(wire.utilization_bp, Some(5_000));
    assert_eq!(wire.reset_at_ms, Some(NOW_MS + 1_000));
    assert_eq!(wire.observed_at_ms, NOW_MS);
    assert!(drained.blocked);
}

#[test]
fn a_disabled_auth_failed_observation_is_kept_but_never_blocks() {
    let mut collector = bound(4);
    let auth = Signal {
        reason: LimitReason::AuthFailed,
        ..signal(Window::Unknown, LimitStatus::Disabled, NOW_MS)
    };
    assert!(collector.observe(auth, NOW_MS));
    collector.mark_exit();
    assert!(!collector.blocked());
    let drained = collector.drain();
    assert!(!drained.blocked);
    assert_eq!(drained.limits.len(), 1);
    assert_eq!(
        drained.limits.first().map(|l| l.status),
        Some(WireStatus::Disabled.into())
    );
}

#[test]
fn a_disabled_observation_with_another_reason_still_blocks() {
    for reason in [LimitReason::SpendLimit, LimitReason::InsufficientQuota] {
        let mut collector = bound(4);
        let signal = Signal {
            reason,
            ..signal(Window::Unknown, LimitStatus::Disabled, NOW_MS)
        };
        assert!(collector.observe(signal, NOW_MS));
        assert!(collector.blocked(), "{reason}");
    }
}

#[test]
fn a_later_non_blocking_signal_never_replaces_a_blocking_one_under_the_same_key() {
    for held in [LimitStatus::Exhausted, LimitStatus::Disabled] {
        for later in [LimitStatus::Ok, LimitStatus::Warning] {
            let mut collector = bound(4);
            assert!(collector.observe(signal(Window::Unknown, held, NOW_MS), NOW_MS));
            assert!(!collector.observe(signal(Window::Unknown, later, NOW_MS + 1), NOW_MS + 1));
            assert!(collector.blocked(), "{held} then {later}");
            let drained = collector.drain();
            assert_eq!(drained.limits.len(), 1);
            assert_eq!(
                drained.limits.first().map(|l| l.observed_at_ms),
                Some(NOW_MS),
                "{held} then {later}"
            );
        }
    }
}

#[test]
fn a_later_blocking_signal_still_replaces_a_blocking_one_under_the_same_key() {
    let mut collector = bound(4);
    assert!(collector.observe(
        signal(Window::Unknown, LimitStatus::Exhausted, NOW_MS),
        NOW_MS
    ));
    assert!(collector.observe(
        signal(Window::Unknown, LimitStatus::Disabled, NOW_MS + 1),
        NOW_MS + 1
    ));
    assert_eq!(
        collector.drain().limits.first().map(|l| l.status),
        Some(WireStatus::Disabled.into())
    );
}
