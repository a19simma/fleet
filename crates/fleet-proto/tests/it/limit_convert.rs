//! Conversions between the ADR-0116 wire enums and the fleet-core limit enums.

use fleet_core::limit::{LimitReason, LimitSource, LimitStatus, Window};
use fleet_proto::limit::{
    ErrorClass, LimitConvertError, core_error_class, core_reason, core_source, core_status,
    core_window, wire_error_class, wire_reason, wire_source, wire_status, wire_window,
};
use fleet_proto::v1;

const UNKNOWN: i32 = 9_999;

#[test]
fn window_maps_every_variant_both_ways() {
    let pairs = [
        (Window::FiveHour, v1::LimitWindow::FiveHour),
        (Window::SevenDay, v1::LimitWindow::SevenDay),
        (Window::SevenDayOpus, v1::LimitWindow::SevenDayOpus),
        (Window::SevenDaySonnet, v1::LimitWindow::SevenDaySonnet),
        (Window::Requests, v1::LimitWindow::Requests),
        (Window::Tokens, v1::LimitWindow::Tokens),
        (Window::InputTokens, v1::LimitWindow::InputTokens),
        (Window::OutputTokens, v1::LimitWindow::OutputTokens),
        (Window::Primary, v1::LimitWindow::Primary),
        (Window::Secondary, v1::LimitWindow::Secondary),
        (Window::Balance, v1::LimitWindow::Balance),
        (Window::Unknown, v1::LimitWindow::Unknown),
    ];
    assert_eq!(pairs.len(), Window::ALL.len());
    for (core, wire) in pairs {
        assert_eq!(wire_window(core), wire);
        assert_eq!(core_window(wire as i32), Ok(core));
    }
}

#[test]
fn window_refuses_unspecified_and_unknown() {
    assert_eq!(
        core_window(v1::LimitWindow::Unspecified as i32),
        Err(LimitConvertError::UnknownWindow)
    );
    assert_eq!(core_window(UNKNOWN), Err(LimitConvertError::UnknownWindow));
}

#[test]
fn status_maps_every_variant_both_ways() {
    let pairs = [
        (LimitStatus::Ok, v1::LimitStatus::Ok),
        (LimitStatus::Warning, v1::LimitStatus::Warning),
        (LimitStatus::Exhausted, v1::LimitStatus::Exhausted),
        (LimitStatus::Disabled, v1::LimitStatus::Disabled),
    ];
    assert_eq!(pairs.len(), LimitStatus::ALL.len());
    for (core, wire) in pairs {
        assert_eq!(wire_status(core), wire);
        assert_eq!(core_status(wire as i32), Ok(core));
    }
}

#[test]
fn status_refuses_unspecified_and_unknown() {
    assert_eq!(
        core_status(v1::LimitStatus::Unspecified as i32),
        Err(LimitConvertError::UnknownStatus)
    );
    assert_eq!(core_status(UNKNOWN), Err(LimitConvertError::UnknownStatus));
}

#[test]
fn source_maps_every_variant_both_ways() {
    let pairs = [
        (LimitSource::Header, v1::LimitSource::Header),
        (LimitSource::CliEvent, v1::LimitSource::CliEvent),
        (LimitSource::ErrorBody, v1::LimitSource::ErrorBody),
        (LimitSource::Probe, v1::LimitSource::Probe),
        (LimitSource::Manual, v1::LimitSource::Manual),
    ];
    assert_eq!(pairs.len(), LimitSource::ALL.len());
    for (core, wire) in pairs {
        assert_eq!(wire_source(core), wire);
        assert_eq!(core_source(wire as i32), Ok(core));
    }
}

#[test]
fn source_refuses_unspecified_and_unknown() {
    assert_eq!(
        core_source(v1::LimitSource::Unspecified as i32),
        Err(LimitConvertError::UnknownSource)
    );
    assert_eq!(core_source(UNKNOWN), Err(LimitConvertError::UnknownSource));
}

#[test]
fn reason_maps_every_variant_both_ways() {
    let pairs = [
        (LimitReason::RateLimited, v1::LimitReason::RateLimited),
        (LimitReason::UsageLimit, v1::LimitReason::UsageLimit),
        (LimitReason::SpendLimit, v1::LimitReason::SpendLimit),
        (
            LimitReason::InsufficientQuota,
            v1::LimitReason::InsufficientQuota,
        ),
        (LimitReason::AuthFailed, v1::LimitReason::AuthFailed),
        (LimitReason::Cooldown, v1::LimitReason::Cooldown),
        (LimitReason::None, v1::LimitReason::None),
    ];
    assert_eq!(pairs.len(), LimitReason::ALL.len());
    for (core, wire) in pairs {
        assert_eq!(wire_reason(core), wire);
        assert_eq!(core_reason(wire as i32), Ok(core));
    }
}

#[test]
fn reason_refuses_unspecified_and_unknown() {
    assert_eq!(
        core_reason(v1::LimitReason::Unspecified as i32),
        Err(LimitConvertError::UnknownReason)
    );
    assert_eq!(core_reason(UNKNOWN), Err(LimitConvertError::UnknownReason));
}

#[test]
fn error_class_maps_credential_limit_both_ways() {
    assert_eq!(
        wire_error_class(ErrorClass::CredentialLimit),
        v1::JobErrorClass::CredentialLimit
    );
    assert_eq!(
        core_error_class(v1::JobErrorClass::CredentialLimit as i32),
        Ok(ErrorClass::CredentialLimit)
    );
}

#[test]
fn error_class_refuses_unspecified_and_unknown() {
    assert_eq!(
        core_error_class(v1::JobErrorClass::Unspecified as i32),
        Err(LimitConvertError::UnknownErrorClass)
    );
    assert_eq!(
        core_error_class(UNKNOWN),
        Err(LimitConvertError::UnknownErrorClass)
    );
}
