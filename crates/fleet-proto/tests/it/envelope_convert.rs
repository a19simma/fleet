//! The envelope on the wire: optional fields and the queued event keep their shape.

use fleet_core::{Envelope, EventId, Identity, Source};
use fleet_proto::{queued_event, v1};
use prost::Message;

fn envelope() -> Envelope {
    let identity = Identity {
        box_name: "box-7".into(),
        hostname: "h".into(),
        machine_id: "m".into(),
        boot_id: "b".into(),
    };
    let mut env = Envelope::new(
        &identity,
        EventId::derive("k", &["a"]),
        Source::Hook,
        "hook.stop",
        42,
    );
    env.payload = serde_json::json!({"last_assistant_message": "ok", "n": [1, 2]});
    env
}

#[test]
fn every_optional_shape_survives_the_wire_and_protobuf_encoding() {
    let all_set = {
        let mut env = envelope();
        env.session_id = Some("s".into());
        env.prompt_id = Some("p".into());
        env.workdir = Some("/w".into());
        env.occurred_at = Some(40);
        env
    };
    let empty_session = {
        let mut env = envelope();
        env.session_id = Some(String::new());
        env
    };
    for (case, env) in [
        ("all set", all_set),
        ("none set", envelope()),
        ("empty session id", empty_session),
    ] {
        let bytes = v1::Envelope::from(&env).encode_to_vec();
        let wire = v1::Envelope::decode(bytes.as_slice());
        let back = wire.ok().and_then(|wire| Envelope::try_from(wire).ok());
        assert_eq!(back, Some(env), "{case}");
    }
}

#[test]
fn a_queued_event_carries_its_seq_and_envelope() {
    let env = envelope();
    let queued = queued_event(9, &env);
    assert_eq!(queued.seq, 9);
    assert_eq!(queued.envelope, Some(v1::Envelope::from(&env)));
}
