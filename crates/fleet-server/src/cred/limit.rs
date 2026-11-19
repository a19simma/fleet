//! The validated Credential limit observation (ADR-0086).
//!
//! Every field of a wire [`CredentialLimitObservation`] is checked once here, at the boundary.
//! Refusal messages are fixed and never carry the input.

use std::fmt;
use std::time::{Duration, SystemTime};

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{
    LimitReason, LimitSource, LimitStatus, MAX_LIMIT_OBSERVATIONS, MAX_RESET_AHEAD,
    MAX_UTILIZATION_BP, Window,
};
use fleet_proto::pool::{core_reason, core_source, core_status, core_window};
use fleet_proto::v1::CredentialLimitObservation;

use super::clock::unix_ms;

/// Furthest before the server receive time an observation's `observed_at` may lie. An older
/// `observed_at` is clamped up to this floor.
pub const MAX_OBSERVED_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Refusal for an unknown Credential kind.
pub const REASON_KIND: &str = "unknown credential kind in limit observation";
/// Refusal for an unspecified or unknown window.
pub const REASON_WINDOW: &str = "unknown limit window";
/// Refusal for an unspecified or unknown status.
pub const REASON_STATUS: &str = "unknown limit status";
/// Refusal for an unspecified or unknown source.
pub const REASON_SOURCE: &str = "unknown limit source";
/// Refusal for an unspecified or unknown reason.
pub const REASON_REASON: &str = "unknown limit reason";
/// Refusal for `remaining` outside the stored range.
pub const REASON_REMAINING: &str = "limit remaining out of range";
/// Refusal for `limit` outside the stored range.
pub const REASON_LIMIT: &str = "limit value out of range";
/// Refusal for utilization above [`MAX_UTILIZATION_BP`] basis points.
pub const REASON_UTILIZATION: &str = "limit utilization out of range";
/// Refusal for `reset_at` more than [`MAX_RESET_AHEAD`] after receive time.
pub const REASON_RESET_AT: &str = "limit reset too far ahead";
/// Refusal for `observed_at` outside the stored range.
pub const REASON_OBSERVED_AT: &str = "limit observation time out of range";
/// Refusal for an observation with `source = manual` from a Box: manual is server-only.
pub const REASON_MANUAL_FROM_BOX: &str = "manual limit source is server-only";
/// Refusal for a report with too many observations.
pub const REASON_TOO_MANY: &str = "too many limit observations";

/// Why a limit observation or report was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LimitError {
    /// `kind` names no Credential kind.
    Kind,
    /// `window` is unspecified or unknown.
    Window,
    /// `status` is unspecified or unknown.
    Status,
    /// `source` is unspecified or unknown.
    Source,
    /// `reason` is unspecified or unknown.
    Reason,
    /// `remaining` exceeds `i64::MAX`.
    Remaining,
    /// `limit` exceeds `i64::MAX`.
    Limit,
    /// `utilization_bp` exceeds [`MAX_UTILIZATION_BP`].
    Utilization,
    /// `reset_at_ms` lies more than [`MAX_RESET_AHEAD`] after receive time.
    ResetAt,
    /// `observed_at_ms` exceeds `i64::MAX`.
    ObservedAt,
    /// The report holds more observations than the cap.
    TooMany,
    /// A Box sent `source = manual`.
    ManualFromBox,
}

impl LimitError {
    /// The fixed refusal message.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Kind => REASON_KIND,
            Self::Window => REASON_WINDOW,
            Self::Status => REASON_STATUS,
            Self::Source => REASON_SOURCE,
            Self::Reason => REASON_REASON,
            Self::Remaining => REASON_REMAINING,
            Self::Limit => REASON_LIMIT,
            Self::Utilization => REASON_UTILIZATION,
            Self::ResetAt => REASON_RESET_AT,
            Self::ObservedAt => REASON_OBSERVED_AT,
            Self::TooMany => REASON_TOO_MANY,
            Self::ManualFromBox => REASON_MANUAL_FROM_BOX,
        }
    }
}

impl fmt::Display for LimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for LimitError {}

/// One validated limit observation. Times are Unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitObservation {
    kind: CredentialKind,
    window: Window,
    status: LimitStatus,
    remaining: Option<i64>,
    limit: Option<i64>,
    utilization_bp: Option<u16>,
    reset_at_ms: Option<i64>,
    observed_at_ms: i64,
    source: LimitSource,
    reason: LimitReason,
}

impl LimitObservation {
    /// Validates a wire observation received at `received_at`.
    ///
    /// `observed_at` later than `received_at` is clamped to it, and one more than
    /// [`MAX_OBSERVED_AGE`] before it is clamped up to `received_at` minus that age. A
    /// `reset_at` in the past is kept: the state it describes has ended.
    ///
    /// # Errors
    ///
    /// Refuses unknown enums, values beyond `i64::MAX`, utilization above
    /// [`MAX_UTILIZATION_BP`] basis points and a `reset_at` more than [`MAX_RESET_AHEAD`] after `received_at`.
    pub fn from_wire(
        wire: &CredentialLimitObservation,
        received_at: SystemTime,
    ) -> Result<Self, LimitError> {
        let received_ms = unix_ms(received_at);
        let kind = CredentialKind::from_wire_name(&wire.kind).ok_or(LimitError::Kind)?;
        let window = core_window(wire.window).map_err(|_| LimitError::Window)?;
        let status = core_status(wire.status).map_err(|_| LimitError::Status)?;
        let source = core_source(wire.source).map_err(|_| LimitError::Source)?;
        let reason = core_reason(wire.reason).map_err(|_| LimitError::Reason)?;
        let remaining = wire
            .remaining
            .map(|v| i64::try_from(v).map_err(|_| LimitError::Remaining))
            .transpose()?;
        let limit = wire
            .limit
            .map(|v| i64::try_from(v).map_err(|_| LimitError::Limit))
            .transpose()?;
        let utilization_bp = wire
            .utilization_bp
            .map(|v| {
                if v > MAX_UTILIZATION_BP {
                    return Err(LimitError::Utilization);
                }
                u16::try_from(v).map_err(|_| LimitError::Utilization)
            })
            .transpose()?;
        let reset_limit = i128::from(received_ms)
            + i128::try_from(MAX_RESET_AHEAD.as_millis()).unwrap_or(i128::MAX);
        let reset_at_ms = wire
            .reset_at_ms
            .map(|v| {
                if i128::from(v) > reset_limit {
                    return Err(LimitError::ResetAt);
                }
                i64::try_from(v).map_err(|_| LimitError::ResetAt)
            })
            .transpose()?;
        let floor_ms =
            received_ms.saturating_sub(i64::try_from(MAX_OBSERVED_AGE.as_millis()).unwrap_or(0));
        let observed_at_ms = i64::try_from(wire.observed_at_ms)
            .map_err(|_| LimitError::ObservedAt)?
            .clamp(floor_ms, received_ms);
        Ok(Self {
            kind,
            window,
            status,
            remaining,
            limit,
            utilization_bp,
            reset_at_ms,
            observed_at_ms,
            source,
            reason,
        })
    }

    /// Credential kind the observation is for.
    pub const fn kind(&self) -> CredentialKind {
        self.kind
    }

    /// Limit window.
    pub const fn window(&self) -> Window {
        self.window
    }

    /// State in the window.
    pub const fn status(&self) -> LimitStatus {
        self.status
    }

    /// Provider-reported remaining amount, non-negative.
    pub const fn remaining(&self) -> Option<i64> {
        self.remaining
    }

    /// Provider-reported limit, non-negative.
    pub const fn limit(&self) -> Option<i64> {
        self.limit
    }

    /// Utilization in basis points, at most [`MAX_UTILIZATION_BP`].
    pub const fn utilization_bp(&self) -> Option<u16> {
        self.utilization_bp
    }

    /// When the window resets, at most [`MAX_RESET_AHEAD`] after receive time.
    pub const fn reset_at_ms(&self) -> Option<i64> {
        self.reset_at_ms
    }

    /// The server-made `exhausted` observation with no reset that a Credential limit failure
    /// writes for a picked Credential no blocking observation covers: window `unknown`,
    /// source `cli_event`, reason `cooldown`, observed at `now_ms`.
    pub(crate) const fn cooldown(kind: CredentialKind, now_ms: i64) -> Self {
        Self {
            kind,
            window: Window::Unknown,
            status: LimitStatus::Exhausted,
            remaining: None,
            limit: None,
            utilization_bp: None,
            reset_at_ms: None,
            observed_at_ms: now_ms,
            source: LimitSource::CliEvent,
            reason: LimitReason::Cooldown,
        }
    }

    /// When fleetd saw the signal, never after receive time and never more than
    /// [`MAX_OBSERVED_AGE`] before it.
    pub const fn observed_at_ms(&self) -> i64 {
        self.observed_at_ms
    }

    /// Where the signal came from.
    pub const fn source(&self) -> LimitSource {
        self.source
    }

    /// Why the state holds.
    pub const fn reason(&self) -> LimitReason {
        self.reason
    }
}

/// Validates a report's observations against [`MAX_LIMIT_OBSERVATIONS`].
///
/// # Errors
///
/// Refuses the whole report when it is over the cap or any observation is invalid.
pub fn parse_report(
    wire: &[CredentialLimitObservation],
    received_at: SystemTime,
) -> Result<Vec<LimitObservation>, LimitError> {
    parse_report_capped(wire, received_at, MAX_LIMIT_OBSERVATIONS)
}

/// Validates the observations of a Box `ReportJob` with [`parse_report`] and refuses the whole
/// report when any observation has `source = manual`.
///
/// # Errors
///
/// Every refusal of [`parse_report`], and [`LimitError::ManualFromBox`].
pub fn parse_box_report(
    wire: &[CredentialLimitObservation],
    received_at: SystemTime,
) -> Result<Vec<LimitObservation>, LimitError> {
    let parsed = parse_report(wire, received_at)?;
    if parsed.iter().any(|o| o.source() == LimitSource::Manual) {
        return Err(LimitError::ManualFromBox);
    }
    Ok(parsed)
}

/// [`parse_report`] with an explicit cap, so a test can shrink it.
///
/// # Errors
///
/// Refuses the whole report when it holds more than `cap` entries or any observation is
/// invalid.
pub fn parse_report_capped(
    wire: &[CredentialLimitObservation],
    received_at: SystemTime,
    cap: usize,
) -> Result<Vec<LimitObservation>, LimitError> {
    if wire.len() > cap {
        return Err(LimitError::TooMany);
    }
    wire.iter()
        .map(|w| LimitObservation::from_wire(w, received_at))
        .collect()
}
