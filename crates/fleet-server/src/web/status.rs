//! The closed set of seven statuses every UI badge, count and sort uses.
//!
//! A status pairs a glyph with a word so colour is never the only signal. The rank orders
//! rows by how soon a person must act. Constructors map the job, box and token states the
//! store already carries.

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no page calls these yet; the page tasks remove this"
    )
)]

use fleet_proto::v1::{BoxStatus, JobState};

const EXPIRY_WARNING_DAYS: i64 = 7;

/// One of seven states, declared in rank order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Status {
    NeedsMe,
    Failed,
    Lost,
    Running,
    Queued,
    Done,
    Inactive,
}

impl Status {
    pub(super) const ALL: [Self; 7] = [
        Self::NeedsMe,
        Self::Failed,
        Self::Lost,
        Self::Running,
        Self::Queued,
        Self::Done,
        Self::Inactive,
    ];

    pub(super) const fn glyph(self) -> &'static str {
        match self {
            Self::NeedsMe => "\u{25b2}",
            Self::Failed | Self::Lost => "\u{2715}",
            Self::Running => "\u{25cf}",
            Self::Queued => "\u{25cb}",
            Self::Done => "\u{2713}",
            Self::Inactive => "\u{2013}",
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::NeedsMe => "Needs me",
            Self::Failed => "Failed",
            Self::Lost => "Lost",
            Self::Running => "Running",
            Self::Queued => "Queued",
            Self::Done => "Done",
            Self::Inactive => "Inactive",
        }
    }

    pub(super) const fn class(self) -> &'static str {
        match self {
            Self::NeedsMe => "status-needs-me",
            Self::Failed => "status-failed",
            Self::Lost => "status-lost",
            Self::Running => "status-running",
            Self::Queued => "status-queued",
            Self::Done => "status-done",
            Self::Inactive => "status-inactive",
        }
    }

    pub(super) const fn rank(self) -> u8 {
        match self {
            Self::NeedsMe => 0,
            Self::Failed => 1,
            Self::Lost => 2,
            Self::Running => 3,
            Self::Queued => 4,
            Self::Done => 5,
            Self::Inactive => 6,
        }
    }

    pub(super) const fn from_job_state(state: JobState) -> Self {
        match state {
            JobState::Running => Self::Running,
            JobState::Succeeded => Self::Done,
            JobState::Failed => Self::Failed,
            JobState::Lost => Self::Lost,
            JobState::Queued => Self::Queued,
            JobState::Cancelled | JobState::Unspecified => Self::Inactive,
        }
    }

    pub(super) const fn from_box(status: BoxStatus, busy: bool) -> Self {
        match status {
            BoxStatus::Live if busy => Self::Running,
            BoxStatus::Live => Self::Done,
            BoxStatus::Lost => Self::Lost,
            BoxStatus::Stale => Self::Inactive,
            BoxStatus::Unknown | BoxStatus::Unspecified => Self::NeedsMe,
        }
    }

    pub(super) fn from_token(state: &str, days_left: i64) -> Self {
        match state {
            "active" if days_left <= EXPIRY_WARNING_DAYS => Self::NeedsMe,
            "active" => Self::Done,
            _ => Self::Inactive,
        }
    }

    pub(super) fn from_str(raw: &str) -> Self {
        let lower = raw.to_ascii_lowercase();
        let word = lower.strip_prefix("job_state_").unwrap_or(&lower);
        match word {
            "running" => Self::Running,
            "succeeded" => Self::Done,
            "failed" => Self::Failed,
            "lost" => Self::Lost,
            "queued" | "pending" | "claimed" => Self::Queued,
            _ => Self::Inactive,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_status_has_its_glyph_label_class_and_rank() {
        let table = [
            (
                Status::NeedsMe,
                "\u{25b2}",
                "Needs me",
                "status-needs-me",
                0,
            ),
            (Status::Failed, "\u{2715}", "Failed", "status-failed", 1),
            (Status::Lost, "\u{2715}", "Lost", "status-lost", 2),
            (Status::Running, "\u{25cf}", "Running", "status-running", 3),
            (Status::Queued, "\u{25cb}", "Queued", "status-queued", 4),
            (Status::Done, "\u{2713}", "Done", "status-done", 5),
            (
                Status::Inactive,
                "\u{2013}",
                "Inactive",
                "status-inactive",
                6,
            ),
        ];
        for (status, glyph, label, class, rank) in table {
            assert_eq!(status.glyph(), glyph, "{status:?}");
            assert_eq!(status.label(), label, "{status:?}");
            assert_eq!(status.class(), class, "{status:?}");
            assert_eq!(status.rank(), rank, "{status:?}");
        }
    }

    #[test]
    fn rank_order_is_strictly_increasing_and_matches_ord() {
        let ranks: Vec<u8> = Status::ALL.iter().map(|s| s.rank()).collect();
        assert_eq!(ranks, [0, 1, 2, 3, 4, 5, 6]);
        let mut sorted = Status::ALL;
        sorted.reverse();
        sorted.sort();
        assert_eq!(sorted, Status::ALL);
    }

    #[test]
    fn every_job_state_maps_to_one_status() {
        let table = [
            (JobState::Unspecified, Status::Inactive),
            (JobState::Queued, Status::Queued),
            (JobState::Running, Status::Running),
            (JobState::Succeeded, Status::Done),
            (JobState::Failed, Status::Failed),
            (JobState::Cancelled, Status::Inactive),
            (JobState::Lost, Status::Lost),
        ];
        for (state, want) in table {
            assert_eq!(Status::from_job_state(state), want, "{state:?}");
        }
    }

    #[test]
    fn a_job_state_never_yields_needs_me() {
        for value in -2..12 {
            let state = JobState::try_from(value).unwrap_or(JobState::Unspecified);
            assert_ne!(Status::from_job_state(state), Status::NeedsMe, "{value}");
        }
    }

    #[test]
    fn job_state_names_parse_and_unknown_strings_are_inactive() {
        let table = [
            ("JOB_STATE_RUNNING", Status::Running),
            ("JOB_STATE_SUCCEEDED", Status::Done),
            ("JOB_STATE_FAILED", Status::Failed),
            ("JOB_STATE_LOST", Status::Lost),
            ("JOB_STATE_CANCELLED", Status::Inactive),
            ("JOB_STATE_UNSPECIFIED", Status::Inactive),
            ("JOB_STATE_QUEUED", Status::Queued),
            ("queued", Status::Queued),
            ("pending", Status::Queued),
            ("claimed", Status::Queued),
            ("cancelled", Status::Inactive),
            ("canceled", Status::Inactive),
            ("", Status::Inactive),
            ("bogus", Status::Inactive),
            ("JOB_STATE_BOGUS", Status::Inactive),
        ];
        for (raw, want) in table {
            assert_eq!(Status::from_str(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn box_mapping_covers_every_status_and_busy_flag() {
        let table = [
            (BoxStatus::Live, false, Status::Done),
            (BoxStatus::Live, true, Status::Running),
            (BoxStatus::Lost, false, Status::Lost),
            (BoxStatus::Lost, true, Status::Lost),
            (BoxStatus::Stale, false, Status::Inactive),
            (BoxStatus::Stale, true, Status::Inactive),
            (BoxStatus::Unknown, false, Status::NeedsMe),
            (BoxStatus::Unspecified, false, Status::NeedsMe),
            (BoxStatus::Unspecified, true, Status::NeedsMe),
        ];
        for (status, busy, want) in table {
            assert_eq!(Status::from_box(status, busy), want, "{status:?} {busy}");
        }
    }

    #[test]
    fn token_mapping_flips_at_seven_days() {
        let table = [
            ("active", 0, Status::NeedsMe),
            ("active", 7, Status::NeedsMe),
            ("active", 8, Status::Done),
            ("active", 365, Status::Done),
            ("expired", 3, Status::Inactive),
            ("revoked", 3, Status::Inactive),
            ("revoked", 30, Status::Inactive),
            ("mystery", 3, Status::Inactive),
            ("", 3, Status::Inactive),
        ];
        for (state, days, want) in table {
            assert_eq!(Status::from_token(state, days), want, "{state} {days}");
        }
    }
}
