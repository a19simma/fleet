//! Ask spec and outcome validation: the one boundary for job-supplied text (ADR-0101).

use fleet_core::Redactor;
use fleet_core::ask::{
    AskError, AskKind, AskSpec, AskState, MAX_REROLLS, MAX_SPEC_JSON_BYTES, MAX_TTL_S, MIN_TTL_S,
    Outcome, StepAction, reroll_allowed,
};
use serde_json::{Value, json};

type Case = (&'static str, Box<dyn Fn(&mut Value)>, AskError);

fn redactor() -> Redactor {
    Redactor::new(["s3cr3t-token-value"])
}

fn decision_json() -> Value {
    json!({
        "kind": "decision",
        "key": "db",
        "question": "Which database?",
        "why": "The schema needs a home.",
        "options": [
            {"key": "pg", "label": "Postgres", "detail": "Already deployed.", "consequence": "One more table."},
            {"key": "sqlite", "label": "SQLite", "detail": "", "consequence": ""}
        ],
        "recommended_key": "pg",
        "default_key": "pg",
        "expires_in_s": 600
    })
}

fn plan_json() -> Value {
    json!({
        "kind": "plan",
        "summary": "Add asks.",
        "steps": [
            {"key": "proto", "title": "Proto", "files": ["a.proto"], "risk": "low"},
            {"key": "server", "title": "Server", "risk": "high", "depends_on": ["proto"]}
        ],
        "sections": ["Background."],
        "risks": ["Wire drift."],
        "open_decisions": [{
            "key": "store",
            "question": "Where to store?",
            "options": [
                {"key": "pg", "label": "Postgres"},
                {"key": "mem", "label": "Memory"}
            ],
            "affects_step_keys": ["server"]
        }]
    })
}

fn parse(value: &Value) -> Result<AskSpec, AskError> {
    AskSpec::from_json(value.to_string().as_bytes(), &redactor())
}

fn outcome(spec: &AskSpec, value: &Value) -> Result<Outcome, AskError> {
    Outcome::from_json(value.to_string().as_bytes(), spec, &redactor())
}

#[test]
fn a_decision_and_a_plan_parse_and_round_trip_canonically() {
    for value in [decision_json(), plan_json()] {
        let spec = parse(&value).unwrap();
        let canonical = spec.to_canonical_json().unwrap();
        let again = AskSpec::from_json(&canonical, &redactor()).unwrap();
        assert_eq!(again, spec);
        assert_eq!(again.to_canonical_json().unwrap(), canonical);
    }
    assert_eq!(parse(&decision_json()).unwrap().kind(), AskKind::Decision);
    assert_eq!(parse(&decision_json()).unwrap().ttl_s(), 600);
    assert_eq!(parse(&plan_json()).unwrap().ttl_s(), 2 * 60 * 60);
}

#[test]
fn every_job_string_is_filtered_and_redacted() {
    let mut value = decision_json();
    value["question"] = json!("Which\u{202E} database?\u{200B}\r\n s3cr3t-token-value");
    value["options"][0]["label"] = json!("Post\u{0085}gres");
    value["options"][0]["detail"] = json!("line one\nline\u{2028}two");
    let AskSpec::Decision(spec) = parse(&value).unwrap() else {
        panic!("decision");
    };
    assert!(!spec.question.contains(['\u{202E}', '\u{200B}', '\r', '\n']));
    assert!(!spec.question.contains("s3cr3t-token-value"));
    assert_eq!(spec.options[0].label, "Postgres");
    assert_eq!(spec.options[0].detail, "line one\nlinetwo");
}

#[test]
fn a_spec_that_breaks_a_rule_is_refused_with_a_fixed_error() {
    let cases: Vec<Case> = vec![
        (
            "one option",
            Box::new(|v| {
                v["options"].as_array_mut().unwrap().truncate(1);
            }),
            AskError::Count("options"),
        ),
        (
            "six options",
            Box::new(|v| {
                let extra = (0..4)
                    .map(|i| json!({"key": format!("o{i}"), "label": "x"}))
                    .collect::<Vec<_>>();
                v["options"].as_array_mut().unwrap().extend(extra);
            }),
            AskError::Count("options"),
        ),
        (
            "duplicate option key",
            Box::new(|v| v["options"][1]["key"] = json!("pg")),
            AskError::DuplicateKey("options"),
        ),
        (
            "uppercase key",
            Box::new(|v| v["options"][1]["key"] = json!("SQL")),
            AskError::BadKey("option key"),
        ),
        (
            "path key",
            Box::new(|v| v["options"][1]["key"] = json!("../x")),
            AskError::BadKey("option key"),
        ),
        (
            "unknown default",
            Box::new(|v| v["default_key"] = json!("nope")),
            AskError::UnknownKey("recommended or default key"),
        ),
        (
            "empty question",
            Box::new(|v| v["question"] = json!(" \u{200B} ")),
            AskError::Empty("question"),
        ),
        (
            "long question",
            Box::new(|v| v["question"] = json!("q".repeat(501))),
            AskError::TooLong("question"),
        ),
        (
            "huge label",
            Box::new(|v| v["options"][0]["label"] = json!("x".repeat(10_000))),
            AskError::TooLong("label"),
        ),
        (
            "unknown field",
            Box::new(|v| v["extra"] = json!(1)),
            AskError::Malformed,
        ),
        (
            "image while off",
            Box::new(|v| v["options"][0]["image"] = json!({"hash": "0".repeat(64), "alt": "a"})),
            AskError::ImagesDisabled,
        ),
    ];
    for (name, change, want) in cases {
        let mut value = decision_json();
        change(&mut value);
        assert_eq!(parse(&value), Err(want), "{name}");
    }
}

#[test]
fn a_plan_that_breaks_a_rule_is_refused() {
    let cases: Vec<Case> = vec![
        (
            "no steps",
            Box::new(|v| v["steps"] = json!([])),
            AskError::Count("steps"),
        ),
        (
            "duplicate step",
            Box::new(|v| v["steps"][1]["key"] = json!("proto")),
            AskError::DuplicateKey("steps"),
        ),
        (
            "forward dependency",
            Box::new(|v| v["steps"][0]["depends_on"] = json!(["server"])),
            AskError::BadDependency,
        ),
        (
            "self dependency",
            Box::new(|v| v["steps"][1]["depends_on"] = json!(["server"])),
            AskError::BadDependency,
        ),
        (
            "unknown affected step",
            Box::new(|v| v["open_decisions"][0]["affects_step_keys"] = json!(["ghost"])),
            AskError::UnknownKey("affects step keys"),
        ),
        (
            "duplicate decision",
            Box::new(|v| {
                let first = v["open_decisions"][0].clone();
                v["open_decisions"].as_array_mut().unwrap().push(first);
            }),
            AskError::DuplicateKey("open decisions"),
        ),
        (
            "hostile file",
            Box::new(|v| v["steps"][0]["files"] = json!(["\u{200B}\u{202E}"])),
            AskError::Empty("file"),
        ),
        (
            "bad risk",
            Box::new(|v| v["steps"][0]["risk"] = json!("extreme")),
            AskError::Malformed,
        ),
    ];
    for (name, change, want) in cases {
        let mut value = plan_json();
        change(&mut value);
        assert_eq!(parse(&value), Err(want), "{name}");
    }
}

#[test]
fn an_oversize_or_malformed_document_is_refused() {
    let big = vec![b' '; MAX_SPEC_JSON_BYTES + 1];
    assert_eq!(
        AskSpec::from_json(&big, &redactor()),
        Err(AskError::TooLarge)
    );
    for bad in [&b""[..], b"{", b"[]", b"{\"kind\":\"vote\"}", b"null"] {
        assert_eq!(
            AskSpec::from_json(bad, &redactor()),
            Err(AskError::Malformed)
        );
    }
}

#[test]
fn a_decision_takes_a_pick_and_refuses_what_does_not_fit() {
    let spec = parse(&decision_json()).unwrap();
    let pick = outcome(
        &spec,
        &json!({"outcome": "pick", "key": "sqlite", "note": "keep it small\u{202E}"}),
    )
    .unwrap();
    assert_eq!(pick.name(), "pick");
    assert_eq!(pick.resulting_state(), AskState::Answered);
    assert_eq!(
        outcome(&spec, &json!({"outcome": "pick", "key": "mongo"})),
        Err(AskError::UnknownKey("pick"))
    );
    assert_eq!(
        outcome(&spec, &json!({"outcome": "approve"})),
        Err(AskError::WrongKind)
    );
    assert_eq!(
        outcome(&spec, &json!({"outcome": "expired"})),
        Err(AskError::ServerOnly)
    );
    assert_eq!(
        outcome(&spec, &json!({"outcome": "reroll", "feedback": "more"}))
            .unwrap()
            .resulting_state(),
        AskState::Rerolling
    );
    assert_eq!(
        outcome(&spec, &json!({"outcome": "dismiss"}))
            .unwrap()
            .resulting_state(),
        AskState::Dismissed
    );
}

#[test]
fn a_plan_takes_a_steer_and_refuses_foreign_keys() {
    let spec = parse(&plan_json()).unwrap();
    let steer = outcome(
        &spec,
        &json!({
            "outcome": "steer",
            "text": "go on",
            "step_edits": [
                {"key": "proto", "action": "skip"},
                {"key": "server", "action": "edit", "text": "add a test"}
            ],
            "decision_answers": [{"decision_key": "store", "key": "pg"}]
        }),
    )
    .unwrap();
    let Outcome::Steer {
        step_edits,
        decision_answers,
        ..
    } = &steer
    else {
        panic!("steer");
    };
    assert_eq!(step_edits[0].action, StepAction::Skip);
    assert_eq!(decision_answers.len(), 1);
    let refused = [
        json!({"outcome": "steer", "step_edits": [{"key": "ghost", "action": "skip"}]}),
        json!({"outcome": "steer", "step_edits": [{"key": "proto", "action": "skip"}, {"key": "proto", "action": "keep"}]}),
        json!({"outcome": "steer", "decision_answers": [{"decision_key": "store", "key": "redis"}]}),
        json!({"outcome": "steer", "decision_answers": [{"decision_key": "other", "key": "pg"}]}),
        json!({"outcome": "steer", "step_edits": [{"key": "proto", "action": "edit", "text": "\u{200B}"}]}),
    ];
    for value in refused {
        assert!(outcome(&spec, &value).is_err(), "{value}");
    }
    assert_eq!(
        outcome(&spec, &json!({"outcome": "pick", "key": "pg"})),
        Err(AskError::WrongKind)
    );
    assert_eq!(
        outcome(&spec, &json!({"outcome": "approve"}))
            .unwrap()
            .resulting_state(),
        AskState::Answered
    );
    assert_eq!(
        outcome(&spec, &json!({"outcome": "reject"}))
            .unwrap()
            .resulting_state(),
        AskState::Dismissed
    );
}

#[test]
fn expiry_takes_a_decision_default_and_never_approves_a_plan() {
    let decision = parse(&decision_json()).unwrap();
    let Outcome::Expired { default_key } = Outcome::expired(&decision) else {
        panic!("expired");
    };
    assert_eq!(default_key.unwrap().as_str(), "pg");
    let plan = parse(&plan_json()).unwrap();
    assert_eq!(
        Outcome::expired(&plan),
        Outcome::Expired { default_key: None }
    );
    assert_eq!(Outcome::expired(&plan).resulting_state(), AskState::Expired);
}

#[test]
fn the_state_machine_allows_only_the_listed_moves() {
    use AskState::{Answered, Cancelled, Dismissed, Expired, Open, Rerolling};
    let allowed = [
        (Open, Answered),
        (Open, Rerolling),
        (Open, Dismissed),
        (Open, Expired),
        (Open, Cancelled),
        (Rerolling, Open),
        (Rerolling, Expired),
        (Rerolling, Cancelled),
    ];
    for from in AskState::ALL {
        for to in AskState::ALL {
            assert_eq!(
                from.can_become(to),
                allowed.contains(&(from, to)),
                "{from:?} to {to:?}"
            );
        }
        assert_eq!(AskState::parse(from.as_str()), Some(from));
    }
    assert!(Expired.can_reopen(AskKind::Plan, 0));
    assert!(!Expired.can_reopen(AskKind::Decision, 0));
    assert!(!Expired.can_reopen(AskKind::Plan, MAX_REROLLS));
    assert!(!Answered.can_reopen(AskKind::Plan, 0));
    assert!(reroll_allowed(MAX_REROLLS - 1));
    assert!(!reroll_allowed(MAX_REROLLS));
}

#[test]
fn the_time_to_live_is_clamped() {
    assert_eq!(AskKind::Decision.ttl_s(None), 1800);
    assert_eq!(AskKind::Decision.ttl_s(Some(0)), 1800);
    assert_eq!(AskKind::Decision.ttl_s(Some(1)), MIN_TTL_S);
    assert_eq!(AskKind::Plan.ttl_s(Some(u32::MAX)), MAX_TTL_S);
}

#[test]
fn an_unknown_field_is_refused_at_every_nesting_level() {
    let mut embedded = plan_json();
    embedded["open_decisions"][0]["bogus"] = json!(1);
    assert_eq!(parse(&embedded).unwrap_err(), AskError::Malformed);

    let mut step = plan_json();
    step["steps"][0]["bogus"] = json!(1);
    assert_eq!(parse(&step).unwrap_err(), AskError::Malformed);

    let spec = parse(&plan_json()).unwrap();
    let edit = json!({"outcome": "steer", "step_edits": [{"key": "proto", "action": "keep", "text": "x"}]});
    assert_eq!(outcome(&spec, &edit).unwrap_err(), AskError::Malformed);
    let answer = json!({"outcome": "steer", "decision_answers": [{"decision_key": "store", "key": "pg", "bogus": 1}]});
    assert_eq!(outcome(&spec, &answer).unwrap_err(), AskError::Malformed);
}

#[test]
fn blank_looking_text_counts_as_empty() {
    for filler in ["\u{3164}", "\u{115F}", "\u{2800}", "\u{17B4}"] {
        let mut value = decision_json();
        value["question"] = json!(filler);
        assert_eq!(
            parse(&value).unwrap_err(),
            AskError::Empty("question"),
            "{filler:?}"
        );
        let mut label = decision_json();
        label["options"][0]["label"] = json!(filler);
        assert_eq!(
            parse(&label).unwrap_err(),
            AskError::Empty("label"),
            "{filler:?}"
        );
    }
}

#[test]
fn a_repeated_key_in_a_key_list_is_refused() {
    let mut depends = plan_json();
    depends["steps"][1]["depends_on"] = json!(["proto", "proto"]);
    assert_eq!(
        parse(&depends).unwrap_err(),
        AskError::DuplicateKey("depends on")
    );
    let mut affects = plan_json();
    affects["open_decisions"][0]["affects_step_keys"] = json!(["server", "server"]);
    assert_eq!(
        parse(&affects).unwrap_err(),
        AskError::DuplicateKey("affects step keys")
    );
}
