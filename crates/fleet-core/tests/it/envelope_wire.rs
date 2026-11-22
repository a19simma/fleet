//! The envelope as JSON: source names, key names, optional fields and old records.

use fleet_core::{Envelope, Error, EventId, Identity, Source};
use serde_json::json;

const SOURCES: [(Source, &str); 6] = [
    (Source::Hook, "hook"),
    (Source::Workmux, "workmux"),
    (Source::Pueue, "pueue"),
    (Source::Job, "job"),
    (Source::Fleetd, "fleetd"),
    (Source::Reconcile, "reconcile"),
];

fn envelope() -> Envelope {
    let identity = Identity {
        box_name: "alpha".into(),
        hostname: "h".into(),
        machine_id: "m".into(),
        boot_id: "b".into(),
    };
    Envelope::new(
        &identity,
        EventId::new(1, 2),
        Source::Fleetd,
        "fleetd.started",
        5,
    )
}

#[test]
fn source_names_match_text_and_json() {
    for (source, name) in SOURCES {
        assert_eq!(source.as_str(), name);
        assert_eq!(name.parse::<Source>(), Ok(source), "{name}");
        assert_eq!(serde_json::to_value(source).ok(), Some(json!(name)));
    }
    assert_eq!(
        "other".parse::<Source>(),
        Err(Error::InvalidSource("other".into()))
    );
}

#[test]
fn optional_fields_appear_only_when_set_and_round_trip() {
    let mut env = envelope();
    let json = serde_json::to_value(&env).unwrap_or_default();
    assert_eq!(json["box"], "alpha");
    assert_eq!(json["source"], "fleetd");
    for key in ["session_id", "prompt_id", "workdir", "occurred_at"] {
        assert!(json.get(key).is_none(), "{key}");
    }
    assert_eq!(
        serde_json::from_value::<Envelope>(json).ok(),
        Some(env.clone())
    );

    env.session_id = Some("s".into());
    env.prompt_id = Some("p".into());
    env.workdir = Some("/work/repo".into());
    env.occurred_at = Some(4);
    let json = serde_json::to_value(&env).unwrap_or_default();
    assert_eq!(json["session_id"], "s");
    assert_eq!(json["prompt_id"], "p");
    assert_eq!(json["workdir"], "/work/repo");
    assert_eq!(json["occurred_at"], 4);
    assert_eq!(serde_json::from_value::<Envelope>(json).ok(), Some(env));
}

#[test]
fn a_record_without_the_newer_fields_still_decodes() {
    let json = json!({
        "id": EventId::new(1, 2).to_string(),
        "box": "alpha",
        "hostname": "h",
        "machine_id": "m",
        "boot_id": "b",
        "source": "hook",
        "kind": "hook.stop",
        "ts": 9,
        "payload": {}
    });
    let env = serde_json::from_value::<Envelope>(json).ok();
    assert_eq!(
        env.as_ref().map(|e| e.schema_version),
        Some(fleet_core::SCHEMA_VERSION)
    );
    assert_eq!(env.as_ref().map(|e| e.workdir.clone()), Some(None));
    assert_eq!(env.map(|e| e.occurred_at), Some(None));
}
