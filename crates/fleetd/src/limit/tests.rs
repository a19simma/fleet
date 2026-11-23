//! Caps, hostile-input tables and collector rules of the limit primitives.

use fleet_core::limit::{
    LimitReason, LimitSource, LimitStatus, MAX_LIMIT_OBSERVATIONS, MAX_RESET_AHEAD, Window,
};
use fleet_proto::v1::{LimitStatus as WireStatus, LimitWindow as WireWindow};

use super::{
    Collector, JsonLine, MAX_JSON_LINE_BYTES, Signal, parse_u64, read_json_line, status_signal,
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
    collector.bind();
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
fn drained_observations_carry_the_wire_enums() {
    let mut collector = bound(4);
    assert!(collector.observe(
        signal(Window::FiveHour, LimitStatus::Exhausted, NOW_MS),
        NOW_MS
    ));
    let drained = collector.drain();
    let wire = drained.limits.first().copied().unwrap_or_default();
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
