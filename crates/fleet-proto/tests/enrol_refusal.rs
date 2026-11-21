//! The `EnrolBox` refusal marker: round trip of every value, and a hostile-value table that
//! must parse as no marker.

use fleet_proto::{ENROL_REFUSAL_HEADER, EnrolRefusal};
use tonic::metadata::MetadataValue;
use tonic::{Code, Status};

#[test]
fn every_marker_round_trips_through_a_status() {
    for marker in EnrolRefusal::ALL {
        let status = marker.status("fixed");
        assert_eq!(status.code(), Code::Unauthenticated);
        assert_eq!(status.message(), "fixed");
        assert_eq!(EnrolRefusal::from_status(&status), Some(marker));
        assert_eq!(EnrolRefusal::parse(marker.as_str()), Some(marker));
    }
}

#[test]
fn anything_but_one_exact_marker_on_an_unauthenticated_status_is_no_marker() {
    for value in [
        "",
        " pod_mismatch",
        "pod_mismatch ",
        "POD_MISMATCH",
        "pod_mismatch,wrong_state",
        "wrong_state\u{2028}",
        "box_token_required\u{85}",
        "unknown",
    ] {
        assert_eq!(EnrolRefusal::parse(value), None, "{value:?}");
    }
    let mut repeated = Status::unauthenticated("fixed");
    repeated.metadata_mut().append(
        ENROL_REFUSAL_HEADER,
        MetadataValue::from_static("wrong_state"),
    );
    repeated.metadata_mut().append(
        ENROL_REFUSAL_HEADER,
        MetadataValue::from_static("wrong_state"),
    );
    assert_eq!(EnrolRefusal::from_status(&repeated), None);
    assert_eq!(
        EnrolRefusal::from_status(&Status::unauthenticated("x")),
        None
    );
    let mut other_code = Status::internal("x");
    other_code.metadata_mut().insert(
        ENROL_REFUSAL_HEADER,
        MetadataValue::from_static("wrong_state"),
    );
    assert_eq!(EnrolRefusal::from_status(&other_code), None);
}
