//! Maps the limit wire enums to and from [`fleet_core::limit`].
//!
//! `UNSPECIFIED` and any number the generated enum does not know map to a
//! [`LimitConvertError`], never to a default variant.

use std::fmt;

use fleet_core::limit::{LimitReason, LimitSource, LimitStatus, Window};

use crate::v1;

/// A wire enum value with no fleet-core counterpart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LimitConvertError {
    /// `LimitWindow` is unspecified or unknown.
    UnknownWindow,
    /// `LimitStatus` is unspecified or unknown.
    UnknownStatus,
    /// `LimitSource` is unspecified or unknown.
    UnknownSource,
    /// `LimitReason` is unspecified or unknown.
    UnknownReason,
    /// `JobErrorClass` is unspecified or unknown.
    UnknownErrorClass,
}

impl fmt::Display for LimitConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnknownWindow => "unknown limit window",
            Self::UnknownStatus => "unknown limit status",
            Self::UnknownSource => "unknown limit source",
            Self::UnknownReason => "unknown limit reason",
            Self::UnknownErrorClass => "unknown job error class",
        })
    }
}

impl std::error::Error for LimitConvertError {}

/// Why a failed Job failed, when fleetd knows a class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    /// The agent stopped on a Claude limit; the server backs the login off and may requeue the Job.
    CredentialLimit,
}

macro_rules! enum_map {
    ($to:ident, $from:ident, $core:ty, $wire:ty, $err:expr, { $($c:ident => $w:ident,)+ }) => {
        /// Maps the fleet-core value to its wire enum.
        pub const fn $to(value: $core) -> $wire {
            match value {
                $(<$core>::$c => <$wire>::$w,)+
            }
        }

        /// Maps a raw wire value to fleet-core.
        ///
        /// # Errors
        ///
        /// Refuses `UNSPECIFIED` and values the wire enum does not define.
        pub fn $from(raw: i32) -> Result<$core, LimitConvertError> {
            match <$wire>::try_from(raw) {
                $(Ok(<$wire>::$w) => Ok(<$core>::$c),)+
                Ok(<$wire>::Unspecified) | Err(_) => Err($err),
            }
        }
    };
}

enum_map!(wire_window, core_window, Window, v1::LimitWindow, LimitConvertError::UnknownWindow, {
    FiveHour => FiveHour,
    SevenDay => SevenDay,
    SevenDayOpus => SevenDayOpus,
    SevenDaySonnet => SevenDaySonnet,
    Requests => Requests,
    Tokens => Tokens,
    InputTokens => InputTokens,
    OutputTokens => OutputTokens,
    Primary => Primary,
    Secondary => Secondary,
    Balance => Balance,
    Unknown => Unknown,
});

enum_map!(wire_status, core_status, LimitStatus, v1::LimitStatus, LimitConvertError::UnknownStatus, {
    Ok => Ok,
    Warning => Warning,
    Exhausted => Exhausted,
    Disabled => Disabled,
});

enum_map!(wire_source, core_source, LimitSource, v1::LimitSource, LimitConvertError::UnknownSource, {
    Header => Header,
    CliEvent => CliEvent,
    ErrorBody => ErrorBody,
    Probe => Probe,
    Manual => Manual,
});

enum_map!(wire_reason, core_reason, LimitReason, v1::LimitReason, LimitConvertError::UnknownReason, {
    RateLimited => RateLimited,
    UsageLimit => UsageLimit,
    SpendLimit => SpendLimit,
    InsufficientQuota => InsufficientQuota,
    AuthFailed => AuthFailed,
    Cooldown => Cooldown,
    None => None,
});

enum_map!(wire_error_class, core_error_class, ErrorClass, v1::JobErrorClass, LimitConvertError::UnknownErrorClass, {
    CredentialLimit => CredentialLimit,
});
