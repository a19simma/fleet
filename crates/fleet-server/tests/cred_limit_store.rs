//! Boundary tests for the Credential limit observation and the limit Clock (ADR-0086).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{
    LimitReason, LimitSource, LimitStatus, MAX_LIMIT_OBSERVATIONS, MAX_RESET_AHEAD,
    MAX_UTILIZATION_BP, Window,
};
use fleet_proto::v1::{self, CredentialLimitObservation};
use fleet_server::cred::clock::{Clock, ManualClock, SystemClock, unix_ms};
use fleet_server::cred::limit::{
    LimitError, LimitObservation, REASON_KIND, REASON_LIMIT, REASON_OBSERVED_AT, REASON_REASON,
    REASON_REMAINING, REASON_RESET_AT, REASON_SOURCE, REASON_STATUS, REASON_TOO_MANY,
    REASON_UTILIZATION, REASON_WINDOW, parse_report, parse_report_capped,
};

const RECEIVED_MS: u64 = 1_800_000_000_000;

fn received() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(RECEIVED_MS)
}

fn ahead_ms() -> u64 {
    u64::try_from(MAX_RESET_AHEAD.as_millis()).unwrap_or(u64::MAX)
}

fn good() -> CredentialLimitObservation {
    CredentialLimitObservation {
        kind: CredentialKind::ClaudeSubscriptionToken
            .wire_name()
            .to_owned(),
        window: v1::LimitWindow::FiveHour as i32,
        status: v1::LimitStatus::Exhausted as i32,
        remaining: Some(0),
        limit: Some(1000),
        utilization_bp: Some(10_000),
        reset_at_ms: Some(RECEIVED_MS + 60_000),
        observed_at_ms: RECEIVED_MS - 1_000,
        source: v1::LimitSource::Header as i32,
        reason: v1::LimitReason::UsageLimit as i32,
    }
}

fn refused(wire: &CredentialLimitObservation, want: LimitError, reason: &str) {
    let got = LimitObservation::from_wire(wire, received());
    assert_eq!(got, Err(want));
    assert_eq!(want.reason(), reason);
    assert_eq!(want.to_string(), reason);
}

#[test]
fn positive_control_accepts_every_field() {
    let obs = LimitObservation::from_wire(&good(), received());
    let want_reset = i64::try_from(RECEIVED_MS + 60_000).ok();
    let want_observed = i64::try_from(RECEIVED_MS - 1_000).ok();
    assert!(obs.is_ok_and(|o| {
        o.kind() == CredentialKind::ClaudeSubscriptionToken
            && o.window() == Window::FiveHour
            && o.status() == LimitStatus::Exhausted
            && o.remaining() == Some(0)
            && o.limit() == Some(1000)
            && o.utilization_bp() == Some(10_000)
            && o.reset_at_ms() == want_reset
            && Some(o.observed_at_ms()) == want_observed
            && o.source() == LimitSource::Header
            && o.reason() == LimitReason::UsageLimit
    }));
}

#[test]
fn optional_fields_absent_are_accepted() {
    let wire = CredentialLimitObservation {
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        ..good()
    };
    let obs = LimitObservation::from_wire(&wire, received());
    assert!(obs.is_ok_and(|o| o.remaining().is_none()
        && o.limit().is_none()
        && o.utilization_bp().is_none()
        && o.reset_at_ms().is_none()));
}

#[test]
fn unknown_kind_is_refused() {
    let wire = CredentialLimitObservation {
        kind: "Claude_Subscription_Token".to_owned(),
        ..good()
    };
    refused(&wire, LimitError::Kind, REASON_KIND);
    let empty = CredentialLimitObservation {
        kind: String::new(),
        ..good()
    };
    refused(&empty, LimitError::Kind, REASON_KIND);
}

#[test]
fn unspecified_and_unknown_window_are_refused() {
    for raw in [0, 999, -1, i32::MAX, i32::MIN] {
        let wire = CredentialLimitObservation {
            window: raw,
            ..good()
        };
        refused(&wire, LimitError::Window, REASON_WINDOW);
    }
}

#[test]
fn unspecified_and_unknown_status_are_refused() {
    for raw in [0, 999, -1, i32::MAX, i32::MIN] {
        let wire = CredentialLimitObservation {
            status: raw,
            ..good()
        };
        refused(&wire, LimitError::Status, REASON_STATUS);
    }
}

#[test]
fn unspecified_and_unknown_source_are_refused() {
    for raw in [0, 999, -1, i32::MAX, i32::MIN] {
        let wire = CredentialLimitObservation {
            source: raw,
            ..good()
        };
        refused(&wire, LimitError::Source, REASON_SOURCE);
    }
}

#[test]
fn unspecified_and_unknown_reason_are_refused() {
    for raw in [0, 999, -1, i32::MAX, i32::MIN] {
        let wire = CredentialLimitObservation {
            reason: raw,
            ..good()
        };
        refused(&wire, LimitError::Reason, REASON_REASON);
    }
}

#[test]
fn remaining_beyond_i64_is_refused_and_i64_max_accepted() {
    let max = CredentialLimitObservation {
        remaining: Some(i64::MAX.unsigned_abs()),
        ..good()
    };
    assert!(
        LimitObservation::from_wire(&max, received())
            .is_ok_and(|o| o.remaining() == Some(i64::MAX))
    );
    for raw in [i64::MAX.unsigned_abs() + 1, u64::MAX] {
        let wire = CredentialLimitObservation {
            remaining: Some(raw),
            ..good()
        };
        refused(&wire, LimitError::Remaining, REASON_REMAINING);
    }
}

#[test]
fn limit_beyond_i64_is_refused_and_i64_max_accepted() {
    let max = CredentialLimitObservation {
        limit: Some(i64::MAX.unsigned_abs()),
        ..good()
    };
    assert!(
        LimitObservation::from_wire(&max, received()).is_ok_and(|o| o.limit() == Some(i64::MAX))
    );
    for raw in [i64::MAX.unsigned_abs() + 1, u64::MAX] {
        let wire = CredentialLimitObservation {
            limit: Some(raw),
            ..good()
        };
        refused(&wire, LimitError::Limit, REASON_LIMIT);
    }
}

#[test]
fn utilization_over_10000_is_refused() {
    for raw in [MAX_UTILIZATION_BP + 1, 65_536, u32::MAX] {
        let wire = CredentialLimitObservation {
            utilization_bp: Some(raw),
            ..good()
        };
        refused(&wire, LimitError::Utilization, REASON_UTILIZATION);
    }
    let zero = CredentialLimitObservation {
        utilization_bp: Some(0),
        ..good()
    };
    assert!(
        LimitObservation::from_wire(&zero, received()).is_ok_and(|o| o.utilization_bp() == Some(0))
    );
}

#[test]
fn reset_at_35_days_ahead_is_accepted() {
    let edge = RECEIVED_MS + ahead_ms();
    let wire = CredentialLimitObservation {
        reset_at_ms: Some(edge),
        ..good()
    };
    let want = i64::try_from(edge).ok();
    assert!(LimitObservation::from_wire(&wire, received()).is_ok_and(|o| o.reset_at_ms() == want));
}

#[test]
fn reset_at_35_days_and_1ms_ahead_is_refused() {
    for raw in [
        RECEIVED_MS + ahead_ms() + 1,
        i64::MAX.unsigned_abs() + 1,
        u64::MAX,
    ] {
        let wire = CredentialLimitObservation {
            reset_at_ms: Some(raw),
            ..good()
        };
        refused(&wire, LimitError::ResetAt, REASON_RESET_AT);
    }
}

#[test]
fn reset_at_in_the_past_is_kept() {
    let wire = CredentialLimitObservation {
        reset_at_ms: Some(0),
        ..good()
    };
    assert!(
        LimitObservation::from_wire(&wire, received()).is_ok_and(|o| o.reset_at_ms() == Some(0))
    );
}

#[test]
fn observed_at_in_the_future_is_clamped_to_receive_time() {
    let want = i64::try_from(RECEIVED_MS).ok();
    for raw in [RECEIVED_MS + 1, i64::MAX.unsigned_abs()] {
        let wire = CredentialLimitObservation {
            observed_at_ms: raw,
            ..good()
        };
        assert!(
            LimitObservation::from_wire(&wire, received())
                .is_ok_and(|o| Some(o.observed_at_ms()) == want)
        );
    }
}

#[test]
fn observed_at_beyond_i64_is_refused() {
    for raw in [i64::MAX.unsigned_abs() + 1, u64::MAX] {
        let wire = CredentialLimitObservation {
            observed_at_ms: raw,
            ..good()
        };
        refused(&wire, LimitError::ObservedAt, REASON_OBSERVED_AT);
    }
}

#[test]
fn report_at_shrunk_cap_is_accepted_and_one_over_refused() {
    let cap = 3;
    let at_cap = vec![good(); cap];
    assert!(parse_report_capped(&at_cap, received(), cap).is_ok_and(|v| v.len() == cap));
    let over = vec![good(); cap + 1];
    assert_eq!(
        parse_report_capped(&over, received(), cap),
        Err(LimitError::TooMany)
    );
    assert_eq!(LimitError::TooMany.reason(), REASON_TOO_MANY);
}

#[test]
fn report_default_cap_is_the_shared_32() {
    assert_eq!(MAX_LIMIT_OBSERVATIONS, 32);
    let at_cap = vec![good(); MAX_LIMIT_OBSERVATIONS];
    assert!(parse_report(&at_cap, received()).is_ok_and(|v| v.len() == MAX_LIMIT_OBSERVATIONS));
    let over = vec![good(); MAX_LIMIT_OBSERVATIONS + 1];
    assert_eq!(parse_report(&over, received()), Err(LimitError::TooMany));
}

#[test]
fn report_with_one_bad_entry_is_refused() {
    let bad = CredentialLimitObservation {
        window: 0,
        ..good()
    };
    assert_eq!(
        parse_report(&[good(), bad], received()),
        Err(LimitError::Window)
    );
}

#[test]
fn refusal_messages_never_carry_input() {
    let hostile = "claude\r\nX-Injected: 1";
    let wire = CredentialLimitObservation {
        kind: hostile.to_owned(),
        ..good()
    };
    let err = LimitObservation::from_wire(&wire, received()).err();
    assert_eq!(err, Some(LimitError::Kind));
    assert!(err.is_some_and(|e| !e.to_string().contains("Injected")));
}

#[test]
fn manual_clock_moves_only_when_told() {
    let clock = ManualClock::at_ms(RECEIVED_MS);
    assert_eq!(clock.now(), received());
    assert_eq!(clock.now_ms(), i64::try_from(RECEIVED_MS).unwrap_or(0));
    clock.advance(Duration::from_millis(5));
    assert_eq!(clock.now_ms(), i64::try_from(RECEIVED_MS + 5).unwrap_or(0));
    clock.set(UNIX_EPOCH);
    assert_eq!(clock.now_ms(), 0);
}

#[test]
fn system_clock_reads_wall_time_and_unix_ms_saturates() {
    assert!(SystemClock.now_ms() > i64::try_from(RECEIVED_MS / 2).unwrap_or(i64::MAX));
    assert_eq!(unix_ms(UNIX_EPOCH - Duration::from_secs(1)), 0);
}
