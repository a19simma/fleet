//! Profile v4: inline subagents, the Platform layer opt-out and the hash domain pick.

use std::error::Error;

use fleet_core::catalog::{MAX_BODY_BYTES, MAX_NAME_BYTES};
use fleet_core::{
    MAX_ENTRIES, MAX_TOTAL_BYTES, PROFILE_HASH_DOMAIN, PROFILE_HASH_DOMAIN_V2,
    PROFILE_HASH_DOMAIN_V3, PROFILE_HASH_DOMAIN_V4, PlatformLayer, Profile, ProfileError,
    ProfileInvalid, Subagent, SubagentError,
};
use sha2::{Digest, Sha256};

type TestResult = Result<(), Box<dyn Error>>;

const V1_JSON: &[u8] = br##"{"claude_md":"# hi","model":"opus"}"##;
const V2_TOML: &str = "model = \"opus\"\n[[tools]]\nname = \"jq\"\nversion = \"1.7.1\"\n";
const V3_JSON: &[u8] = br#"{"model":"opus","selection":[{"item_id":"a","enabled":false}]}"#;

fn domain_hash(domain: &[u8], profile: &Profile) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(profile.canonical_json());
    hasher.finalize().into()
}

fn with_subagents(names: &[&str]) -> Result<Profile, SubagentError> {
    let subagents = names
        .iter()
        .map(|name| Subagent::new(name, "You review diffs."))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Profile {
        model: Some("opus".into()),
        subagents,
        ..Profile::default()
    })
}

fn platform_off() -> Profile {
    Profile {
        model: Some("opus".into()),
        platform_layer: PlatformLayer::Off,
        ..Profile::default()
    }
}

#[test]
fn v4_domain_constant_is_fleet_profile_v4() {
    assert_eq!(PROFILE_HASH_DOMAIN_V4, b"fleet-profile-v4\0");
}

#[test]
fn golden_v1_bytes_and_hash_unchanged() -> TestResult {
    let p = Profile::from_json(V1_JSON)?;
    assert_eq!(p.canonical_json(), V1_JSON);
    assert_eq!(
        p.hash().to_string(),
        "283096079f444ce94112958e6a451fb19273c5fd44d9bd5d1a8e816570b9a36e"
    );
    Ok(())
}

#[test]
fn golden_v2_bytes_and_hash_unchanged() -> TestResult {
    let p = Profile::from_toml(V2_TOML)?;
    assert_eq!(
        p.canonical_json(),
        br#"{"model":"opus","tools":[{"name":"jq","version":"1.7.1"}]}"#
    );
    assert_eq!(
        p.hash().to_string(),
        "b8ed7687547aef463463727b65bc48b3df4a66fdff4b65e6c29e5412b5a394f3"
    );
    Ok(())
}

#[test]
fn golden_v3_bytes_and_hash_unchanged() -> TestResult {
    let p = Profile::from_json(V3_JSON)?;
    assert_eq!(
        p.canonical_json(),
        br#"{"model":"opus","selection":[{"enabled":false,"item_id":"a"}]}"#
    );
    assert_eq!(
        p.hash().to_string(),
        "7ebb0dfa6b5c2d68b8926f47cb10396020d4bd87be96cd71ef655f6449d597ae"
    );
    Ok(())
}

#[test]
fn domain_pick_v1_arm() -> TestResult {
    let p = Profile::from_json(V1_JSON)?;
    assert_eq!(p.hash().as_bytes(), &domain_hash(PROFILE_HASH_DOMAIN, &p));
    Ok(())
}

#[test]
fn domain_pick_v2_arm() -> TestResult {
    let p = Profile::from_toml(V2_TOML)?;
    assert_eq!(
        p.hash().as_bytes(),
        &domain_hash(PROFILE_HASH_DOMAIN_V2, &p)
    );
    Ok(())
}

#[test]
fn domain_pick_v3_arm() -> TestResult {
    let p = Profile::from_json(V3_JSON)?;
    assert_eq!(
        p.hash().as_bytes(),
        &domain_hash(PROFILE_HASH_DOMAIN_V3, &p)
    );
    Ok(())
}

#[test]
fn domain_pick_v4_arm_via_subagents_only() -> TestResult {
    let p = with_subagents(&["reviewer"])?;
    assert_eq!(p.platform_layer, PlatformLayer::On);
    assert!(p.selection.is_empty() && p.tools.is_empty() && p.authored_prompt.is_none());
    assert_eq!(
        p.hash().as_bytes(),
        &domain_hash(PROFILE_HASH_DOMAIN_V4, &p)
    );
    Ok(())
}

#[test]
fn domain_pick_v4_arm_via_platform_off_only() {
    let p = platform_off();
    assert_eq!(p.subagents, Vec::<Subagent>::new());
    assert!(p.selection.is_empty() && p.tools.is_empty() && p.authored_prompt.is_none());
    assert_eq!(
        p.hash().as_bytes(),
        &domain_hash(PROFILE_HASH_DOMAIN_V4, &p)
    );
}

#[test]
fn v4_wins_over_v3_and_v2() -> TestResult {
    let mut p = Profile::from_toml(V2_TOML)?;
    p.selection = Profile::from_json(V3_JSON)?.selection;
    p.subagents = with_subagents(&["reviewer"])?.subagents;
    assert_eq!(
        p.hash().as_bytes(),
        &domain_hash(PROFILE_HASH_DOMAIN_V4, &p)
    );
    Ok(())
}

#[test]
fn platform_off_canonical_bytes() -> TestResult {
    let p = Profile::from_json(br#"{"platform_layer":"off"}"#)?;
    assert_eq!(p.platform_layer, PlatformLayer::Off);
    assert_eq!(p.canonical_json(), br#"{"platform_layer":"off"}"#);
    assert_eq!(Profile::from_stored_json(&p.canonical_json())?, p);
    Ok(())
}

#[test]
fn platform_on_is_the_absent_default() -> TestResult {
    let p = Profile::from_json(br#"{"platform_layer":"on"}"#)?;
    assert_eq!(p.canonical_json(), b"{}");
    assert_eq!(p.hash(), Profile::default().hash());
    Ok(())
}

#[test]
fn platform_layer_unknown_value_refused() {
    assert_eq!(
        Profile::from_json(br#"{"platform_layer":"maybe"}"#),
        Err(ProfileError::Malformed)
    );
}

#[test]
fn platform_layer_off_from_toml() -> TestResult {
    let p = Profile::from_toml("platform_layer = \"off\"\n")?;
    assert_eq!(p.platform_layer, PlatformLayer::Off);
    Ok(())
}

#[test]
fn subagents_canonical_bytes_and_round_trip() -> TestResult {
    let p = Profile::from_json(br#"{"subagents":[{"name":"reviewer","body":"Look."}]}"#)?;
    assert_eq!(
        p.canonical_json(),
        br#"{"subagents":[{"body":"Look.","name":"reviewer"}]}"#
    );
    assert_eq!(Profile::from_stored_json(&p.canonical_json())?, p);
    assert_eq!(p.subagents.first().map(Subagent::name), Some("reviewer"));
    assert_eq!(p.subagents.first().map(Subagent::body), Some("Look."));
    Ok(())
}

#[test]
fn subagent_name_at_cap_accepted() {
    let name = "a".repeat(MAX_NAME_BYTES);
    assert!(Subagent::new(&name, "x").is_ok());
}

#[test]
fn subagent_name_over_cap_refused() {
    let name = "a".repeat(MAX_NAME_BYTES + 1);
    let err = Subagent::new(&name, "x");
    assert_eq!(err, Err(SubagentError::InvalidName));
}

#[test]
fn subagent_name_outside_catalog_shape_refused_with_fixed_message() {
    for name in ["Review", "", "-x", "a b", "a/b", "../x", "a\u{2028}b", "é"] {
        let err = Subagent::new(name, "x");
        assert_eq!(err, Err(SubagentError::InvalidName), "{name:?}");
    }
    assert_eq!(
        SubagentError::InvalidName.to_string(),
        "subagent name is invalid"
    );
}

#[test]
fn subagent_body_under_cap_in_chars_at_cap_in_bytes_accepted() {
    let body = "\u{e9}".repeat(MAX_BODY_BYTES / 2);
    assert_eq!(body.len(), MAX_BODY_BYTES);
    assert!(Subagent::new("reviewer", &body).is_ok());
}

#[test]
fn subagent_body_under_cap_in_chars_over_cap_in_bytes_refused() {
    let body = "\u{e9}".repeat(MAX_BODY_BYTES / 2 + 1);
    assert!(body.chars().count() < MAX_BODY_BYTES);
    assert!(body.len() > MAX_BODY_BYTES);
    assert_eq!(
        Subagent::new("reviewer", &body),
        Err(SubagentError::InvalidBody)
    );
    assert_eq!(
        SubagentError::InvalidBody.to_string(),
        "subagent body is empty or too large"
    );
}

#[test]
fn subagent_empty_body_refused() {
    assert_eq!(
        Subagent::new("reviewer", ""),
        Err(SubagentError::InvalidBody)
    );
}

#[test]
fn subagent_bad_name_in_json_is_malformed_and_not_echoed() {
    let err = Profile::from_json(br#"{"subagents":[{"name":"Zqxjmark","body":"x"}]}"#);
    assert_eq!(err, Err(ProfileError::Malformed));
    let shown = format!("{err:?} {}", ProfileError::Malformed);
    assert!(!shown.contains("Zqxjmark"));
}

#[test]
fn subagent_unknown_field_in_json_is_malformed() {
    assert_eq!(
        Profile::from_json(br#"{"subagents":[{"name":"a","body":"x","tools":[]}]}"#),
        Err(ProfileError::Malformed)
    );
}

#[test]
fn distinct_subagent_names_validate() -> TestResult {
    assert_eq!(with_subagents(&["a", "b"])?.validate(), Ok(()));
    Ok(())
}

#[test]
fn duplicate_subagent_name_refused_with_fixed_message() -> TestResult {
    let err = with_subagents(&["reviewer", "reviewer"])?.validate();
    assert_eq!(err, Err(ProfileInvalid::DuplicateSubagent));
    assert_eq!(
        ProfileInvalid::DuplicateSubagent.to_string(),
        "a profile subagent name is repeated"
    );
    Ok(())
}

#[test]
fn subagent_body_secret_is_refused() -> TestResult {
    let p = Profile {
        subagents: vec![Subagent::new("reviewer", "-----BEGIN PRIVATE KEY")?],
        ..Profile::default()
    };
    assert_eq!(p.validate(), Err(ProfileInvalid::SecretLike));
    Ok(())
}

#[test]
fn check_new_version_refuses_selection_with_fixed_message() -> TestResult {
    let p = Profile::from_json(V3_JSON)?;
    assert_eq!(
        p.check_new_version(),
        Err(ProfileError::SelectionNotAllowed)
    );
    assert_eq!(
        ProfileError::SelectionNotAllowed.to_string(),
        "a new profile version cannot carry a selection"
    );
    assert!(!format!("{:?}", p.check_new_version()).contains("\"a\""));
    Ok(())
}

#[test]
fn check_new_version_accepts_empty_selection() -> TestResult {
    assert_eq!(Profile::from_json(V1_JSON)?.check_new_version(), Ok(()));
    assert_eq!(with_subagents(&["a"])?.check_new_version(), Ok(()));
    assert_eq!(platform_off().check_new_version(), Ok(()));
    Ok(())
}

fn with_bodies(bodies: &[String]) -> Result<Profile, SubagentError> {
    let subagents = bodies
        .iter()
        .enumerate()
        .map(|(i, body)| Subagent::new(&format!("s{i}"), body))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Profile {
        subagents,
        ..Profile::default()
    })
}

fn short_bodies(count: usize) -> Vec<String> {
    (0..count).map(|_| "x".to_owned()).collect()
}

fn full_bodies() -> Vec<String> {
    let count = MAX_TOTAL_BYTES / MAX_BODY_BYTES;
    assert_eq!(count * MAX_BODY_BYTES, MAX_TOTAL_BYTES);
    assert!(count < MAX_ENTRIES);
    (0..count).map(|_| "x".repeat(MAX_BODY_BYTES)).collect()
}

#[test]
fn subagent_count_at_entry_cap_accepted() -> TestResult {
    let p = with_bodies(&short_bodies(MAX_ENTRIES))?;
    assert_eq!(p.validate(), Ok(()));
    Ok(())
}

#[test]
fn subagent_count_over_entry_cap_refused() -> TestResult {
    let p = with_bodies(&short_bodies(MAX_ENTRIES + 1))?;
    assert_eq!(p.validate(), Err(ProfileInvalid::TooManyEntries));
    Ok(())
}

#[test]
fn subagent_bodies_at_total_cap_accepted() -> TestResult {
    let p = with_bodies(&full_bodies())?;
    assert_eq!(p.validate(), Ok(()));
    Ok(())
}

#[test]
fn subagent_bodies_over_total_cap_refused() -> TestResult {
    let mut bodies = full_bodies();
    bodies.push("x".to_owned());
    let p = with_bodies(&bodies)?;
    assert_eq!(p.validate(), Err(ProfileInvalid::TotalTooLarge));
    Ok(())
}
