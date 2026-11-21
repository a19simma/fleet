//! The marker a real `EnrolBox` refusal carries (ADR-0089).
//!
//! The server answers every enrolment failure `UNAUTHENTICATED`, and a proxy or a restarting
//! server can answer the same code. A refusal that no retry can change carries one
//! [`EnrolRefusal`] in the [`ENROL_REFUSAL_HEADER`] metadata. A client treats a marked status as
//! terminal and every other status as transient, so a reply without the marker, from an older
//! server or a proxy, means retry.

use tonic::Status;
use tonic::metadata::MetadataValue;

/// Metadata key that carries the [`EnrolRefusal`] value of a real refusal.
pub const ENROL_REFUSAL_HEADER: &str = "x-fleet-enrol-refusal";

/// A refusal of `EnrolBox` that no retry can change.
///
/// The identity check and an unrecorded pod are not listed: a key refresh, a clock step, a
/// rotated projected token or a pod that starts before the server records its UID can each end
/// a refusal of those kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrolRefusal {
    /// The pod UID matches a box that records another pod name.
    PodMismatch,
    /// The box is in no state that enrols, or its owner is gone.
    WrongState,
    /// The box is `ready` and the request carried no box token.
    BoxTokenRequired,
    /// The presented box token is malformed, unknown, expired, revoked or bound elsewhere.
    BoxTokenInvalid,
}

impl EnrolRefusal {
    /// Every marker, in wire order.
    pub const ALL: [Self; 4] = [
        Self::PodMismatch,
        Self::WrongState,
        Self::BoxTokenRequired,
        Self::BoxTokenInvalid,
    ];

    /// The header value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PodMismatch => "pod_mismatch",
            Self::WrongState => "wrong_state",
            Self::BoxTokenRequired => "box_token_required",
            Self::BoxTokenInvalid => "box_token_invalid",
        }
    }

    /// The marker for an exact header value, `None` for anything else.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|marker| marker.as_str() == value)
    }

    /// `UNAUTHENTICATED` with the fixed `message` and this marker in the metadata.
    #[must_use]
    pub fn status(self, message: &'static str) -> Status {
        let mut status = Status::unauthenticated(message);
        status.metadata_mut().insert(
            ENROL_REFUSAL_HEADER,
            MetadataValue::from_static(self.as_str()),
        );
        status
    }

    /// The marker of an `UNAUTHENTICATED` status, `None` when the status has no marker, an
    /// unknown or repeated one, or another code.
    #[must_use]
    pub fn from_status(status: &Status) -> Option<Self> {
        if status.code() != tonic::Code::Unauthenticated {
            return None;
        }
        let mut values = status.metadata().get_all(ENROL_REFUSAL_HEADER).iter();
        let value = values.next()?;
        if values.next().is_some() {
            return None;
        }
        value.to_str().ok().and_then(Self::parse)
    }
}
