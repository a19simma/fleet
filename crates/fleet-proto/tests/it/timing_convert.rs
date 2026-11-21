//! Timing messages on the wire: span kinds, the summary and shell commands round-trip.

use fleet_core::timing::{Interval, Span, SpanKind, Summary};
use fleet_proto::{ShellCommandRecord, TimingSpanRecord, v1};
use prost::Message;

fn span(kind: SpanKind, start: u64, end: u64) -> Option<TimingSpanRecord> {
    Some(TimingSpanRecord {
        span: Span {
            kind,
            interval: Interval::new(start, end).ok()?,
        },
        name: "n".into(),
        tool_use_id: Some("t".into()),
    })
}

fn command() -> ShellCommandRecord {
    ShellCommandRecord {
        id: "c-1".into(),
        command: "ls".into(),
        background: false,
        started_ms: 10,
        ended_ms: Some(20),
        duration_ms: 10,
        exit_code: Some(0),
        log: "out".into(),
        log_truncated: false,
        ended_by: None,
    }
}

#[test]
fn every_span_kind_round_trips_with_its_wire_value() {
    let rows = [
        (v1::TimingSpanKind::Api, SpanKind::ApiWait, "api"),
        (v1::TimingSpanKind::Tool, SpanKind::Tool, "tool"),
        (v1::TimingSpanKind::Shell, SpanKind::Shell, "shell"),
        (v1::TimingSpanKind::BgShell, SpanKind::BgShell, "bg_shell"),
    ];
    for (wire_kind, core, label) in rows {
        let record = span(core, 5, 9);
        let wire = record
            .as_ref()
            .and_then(|r| v1::TimingSpan::try_from(r).ok());
        assert_eq!(
            wire.as_ref().map(|w| w.kind),
            Some(wire_kind as i32),
            "{label}"
        );
        let bytes = wire.map(|w| w.encode_to_vec()).unwrap_or_default();
        let back = v1::TimingSpan::decode(bytes.as_slice())
            .ok()
            .and_then(|w| TimingSpanRecord::try_from(w).ok());
        assert_eq!(back, record, "{label}");
    }
}

#[test]
fn a_summary_round_trips_and_its_wall_is_the_sum() {
    let wire = v1::TimingSummary {
        wall_ms: 15,
        api_wait_ms: 1,
        tool_ms: 2,
        shell_ms: 3,
        idle_ms: 4,
        overhead_ms: 5,
    };
    let summary = Summary::try_from(wire).ok();
    assert_eq!(summary.as_ref().map(Summary::total_ms), Some(15));
    assert_eq!(summary.as_ref().map(v1::TimingSummary::from), Some(wire));
}

#[test]
fn shell_commands_round_trip_every_optional_shape() {
    let open = ShellCommandRecord {
        ended_ms: None,
        exit_code: None,
        background: true,
        ended_by: Some("job_exit".into()),
        log_truncated: true,
        ..command()
    };
    let negative_exit = ShellCommandRecord {
        exit_code: Some(-9),
        ..command()
    };
    for record in [command(), open, negative_exit] {
        let bytes = v1::ShellCommand::from(&record).encode_to_vec();
        let back = v1::ShellCommand::decode(bytes.as_slice())
            .ok()
            .and_then(|w| ShellCommandRecord::try_from(w).ok());
        assert_eq!(back, Some(record));
    }
}
