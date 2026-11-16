//! Golden corpus for `profile_apply::load_stamped`.
//!
//! A characterisation test: each fixture pins the Profile hash, the bundle sha256, the argv and
//! the prompt fleetd builds today, and each refusal pins the exact `LoadError` and its reason.
//! Later changes to the fetch, the bundle build or the instruction layers must keep these green.

use fleet_core::Profile;
use fleet_core::catalog::CatalogItem;
use fleet_core::catalog::RunnerKind;
use fleet_core::layer::{BoxLayer as CoreBox, BoxLayerMode as CoreMode, PlatformLayerText};
use fleet_core::model_allowlist::ModelAllowlist;
use fleet_core::profile::PlatformLayer;
use fleet_core::tools::ToolSpec;
use fleet_core::{
    Attribution, ContextFile, ProfileInvalid, PromptText, Selection, Settings, SettingsPermissions,
    Skill,
};
use fleet_proto::v1::{self, GetProfileBlobReply, ProfileRef};
use fleet_proto::{
    LayerPins, MAX_BLOB_CATALOG_ITEMS, MAX_PROFILE_JSON_BYTES, PinnedLayer, catalog_kind_from_wire,
};
use fleetd::agent_config::{Bundle, BundleError};
use fleetd::floor::BoxCeilings;
use fleetd::layers::{self, Instructions, LayerRefusal};
use fleetd::profile_apply::{Applied, ApplyError, LoadError, apply_layered, load_stamped};

const SKILL: i32 = v1::CatalogKind::Skill as i32;
const SUBAGENT: i32 = v1::CatalogKind::Subagent as i32;
const TOOL: i32 = v1::CatalogKind::Tool as i32;
const CONTEXT: i32 = v1::CatalogKind::Context as i32;

const JOB_PROMPT: &str = "fix the build";

fn ceilings() -> BoxCeilings {
    BoxCeilings {
        default_max_turns: 30,
        max_turns: 50,
        default_max_budget_cents: 500,
        max_budget_cents: 1000,
    }
}

fn file(path: &str, text: &str) -> ContextFile {
    ContextFile {
        path: path.to_owned(),
        text: text.to_owned(),
    }
}

fn reference(profile: &Profile) -> ProfileRef {
    ProfileRef {
        name: "golden".to_owned(),
        version: 1,
        hash: profile.hash().to_string(),
    }
}

fn reply(profile: &Profile, catalog: Vec<v1::CatalogItem>) -> GetProfileBlobReply {
    GetProfileBlobReply {
        profile: Some(reference(profile)),
        content: profile.canonical_json(),
        catalog,
    }
}

fn load(
    expected: &ProfileRef,
    reply: &GetProfileBlobReply,
    allowlist: Option<&ModelAllowlist>,
    granted: bool,
) -> Result<Applied, LoadError> {
    load_stamped(
        expected,
        reply,
        &Bundle::default(),
        &ceilings(),
        allowlist,
        granted,
        JOB_PROMPT,
    )
}

fn load_profile(
    profile: &Profile,
    catalog: Vec<v1::CatalogItem>,
    granted: bool,
) -> Result<Applied, LoadError> {
    load(&reference(profile), &reply(profile, catalog), None, granted)
}

fn digest_of(kind: i32, id: &str, name: &str, content: &str) -> Vec<u8> {
    catalog_kind_from_wire(kind)
        .ok()
        .and_then(|k| CatalogItem::new(k, id, name, content).ok())
        .map(|item| item.digest().to_vec())
        .unwrap_or_default()
}

fn wire(kind: i32, id: &str, name: &str, content: &str, enabled: bool) -> v1::CatalogItem {
    v1::CatalogItem {
        id: id.to_owned(),
        kind,
        name: name.to_owned(),
        content: content.to_owned(),
        digest: digest_of(kind, id, name, content),
        admin_enabled: enabled,
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// The pinned output of one fixture.
struct Golden {
    profile_hash: &'static str,
    bundle_sha256: &'static str,
    argv: &'static [&'static str],
    prompt: &'static str,
    tools: &'static [(&'static str, &'static str)],
}

fn assert_golden(profile: &Profile, applied: &Applied, want: &Golden) {
    let got = (
        profile.hash().to_string(),
        applied.bundle.sha256(),
        applied.argv.clone(),
        applied.prompt.clone(),
        applied
            .tools
            .iter()
            .map(|t: &ToolSpec| (t.name().to_string(), t.version().as_str().to_owned()))
            .collect::<Vec<_>>(),
    );
    let expected = (
        want.profile_hash.to_owned(),
        want.bundle_sha256.to_owned(),
        strings(want.argv),
        want.prompt.to_owned(),
        want.tools
            .iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect::<Vec<_>>(),
    );
    assert_eq!(got, expected);
}

fn v1_full() -> Profile {
    Profile {
        claude_md: Some("be brief".to_owned()),
        context_files: vec![file("a/x.md", "X"), file("y.md", "Y")],
        prompt_prefix: Some("PRE ".to_owned()),
        prompt_template: Some("do: {prompt}!".to_owned()),
        skills: vec![Skill {
            name: "lint".to_owned(),
            files: vec![file("SKILL.md", "S"), file("ref/r.md", "R")],
        }],
        allow: strings(&["Read", "Bash(git push*)"]),
        deny: strings(&["Bash(rm *)"]),
        model: Some("opus".to_owned()),
        max_turns: Some(900),
        max_budget_usd: Some(250),
        settings: Some(Settings {
            permissions: Some(SettingsPermissions {
                allow: strings(&["Grep"]),
                deny: strings(&["WebFetch"]),
            }),
            model: Some("opus".to_owned()),
            attribution: Some(Attribution {
                commit: Some("by fleet".to_owned()),
                pr: None,
            }),
        }),
        ..Profile::default()
    }
}

fn v2_tools() -> Result<Profile, Box<dyn std::error::Error>> {
    Ok(Profile {
        tools: vec![ToolSpec::new("node", "20.11.1")?],
        ..v1_full()
    })
}

fn legacy_snapshot() -> Vec<v1::CatalogItem> {
    vec![
        wire(SKILL, "s1", "fmt", "---\nname: fmt\n---\nformat it", true),
        wire(
            SUBAGENT,
            "a1",
            "review",
            "---\nname: review\n---\nrev",
            true,
        ),
        wire(CONTEXT, "c1", "rules", "CTX", true),
        wire(TOOL, "t1", "jq", "1.7.1", true),
        wire(SKILL, "s2", "gone", "G", false),
        wire(SKILL, "s3", "off", "O", true),
    ]
}

fn v3_selection() -> Result<Profile, Box<dyn std::error::Error>> {
    Ok(Profile {
        selection: Selection::from_json(br#"[{"item_id":"s3"}]"#)?,
        authored_prompt: PromptText::new("authored text")?,
        ..v1_full()
    })
}

#[test]
fn golden_v1_empty_profile() -> Result<(), LoadError> {
    let profile = Profile::default();
    let applied = load_profile(&profile, Vec::new(), false)?;
    assert_golden(
        &profile,
        &applied,
        &Golden {
            profile_hash: "ae3b72b934976ade67b839a89fe9467ab263185bf98f8b4e8bc2640bee3dd85d",
            bundle_sha256: "d6cc5d0c5dd4b66c6132ad6bbd0119d34a6601ece102d683a6670d77f449bd67",
            argv: &[
                "--allowedTools",
                "Read",
                "Glob",
                "Grep",
                "Bash",
                "--disallowedTools",
                "Bash(git push *)",
                "Bash(git push*)",
                "Bash(gh *)",
                "Bash(curl *)",
                "WebFetch",
                "Edit",
                "Write",
                "NotebookEdit",
                "MultiEdit",
                "--max-turns",
                "30",
                "--max-budget-usd",
                "5.00",
            ],
            prompt: "fix the build",
            tools: &[],
        },
    );
    Ok(())
}

#[test]
fn golden_v1_inline_skills_context_and_settings_permissions() -> Result<(), LoadError> {
    let profile = v1_full();
    let applied = load_profile(&profile, Vec::new(), false)?;
    assert_golden(
        &profile,
        &applied,
        &Golden {
            profile_hash: "3d30699659e3e79cb528fce193847d512277bf34605ad4d4fc2c13b8e348cb25",
            bundle_sha256: "fdc68ed643dd42a6098b961c6702b187baf28ad6362c08c60180d0fba8bc9831",
            argv: &[
                "--model",
                "opus",
                "--allowedTools",
                "Read",
                "Grep",
                "--disallowedTools",
                "Bash(git push *)",
                "Bash(git push*)",
                "Bash(gh *)",
                "Bash(curl *)",
                "WebFetch",
                "Edit",
                "Write",
                "NotebookEdit",
                "MultiEdit",
                "Bash(rm *)",
                "--max-turns",
                "50",
                "--max-budget-usd",
                "2.50",
            ],
            prompt: "PRE do: fix the build!",
            tools: &[],
        },
    );
    Ok(())
}

#[test]
fn golden_v2_profile_tools() -> Result<(), Box<dyn std::error::Error>> {
    let profile = v2_tools()?;
    let applied = load_profile(&profile, Vec::new(), true)?;
    assert_golden(
        &profile,
        &applied,
        &Golden {
            profile_hash: "840248788169226b83f68dcfadbecfe75c0afd5e66e3ef57b23c268d2cc954b1",
            bundle_sha256: "fdc68ed643dd42a6098b961c6702b187baf28ad6362c08c60180d0fba8bc9831",
            argv: &[
                "--model",
                "opus",
                "--allowedTools",
                "Read",
                "Grep",
                "--disallowedTools",
                "Bash(git push *)",
                "Bash(git push*)",
                "Bash(gh *)",
                "Bash(curl *)",
                "WebFetch",
                "Edit",
                "Write",
                "NotebookEdit",
                "MultiEdit",
                "Bash(rm *)",
                "--max-turns",
                "50",
                "--max-budget-usd",
                "2.50",
            ],
            prompt: "PRE do: fix the build!",
            tools: &[("node", "20.11.1")],
        },
    );
    Ok(())
}

#[test]
fn golden_v3_selection_with_legacy_snapshot_items() -> Result<(), Box<dyn std::error::Error>> {
    let profile = v3_selection()?;
    let applied = load_profile(&profile, legacy_snapshot(), true)?;
    assert_golden(
        &profile,
        &applied,
        &Golden {
            profile_hash: "530877144ec60c03fe51e1d9d35a5a5e28faac24dae7e35ace2146c1769fc343",
            bundle_sha256: "5e206a42262c34e7d2b1b638abbe5c3ecbbffe47e4f1ba59196ac4da04407ea7",
            argv: &[
                "--model",
                "opus",
                "--allowedTools",
                "Read",
                "Grep",
                "--disallowedTools",
                "Bash(git push *)",
                "Bash(git push*)",
                "Bash(gh *)",
                "Bash(curl *)",
                "WebFetch",
                "Edit",
                "Write",
                "NotebookEdit",
                "MultiEdit",
                "Bash(rm *)",
                "--max-turns",
                "50",
                "--max-budget-usd",
                "2.50",
            ],
            prompt: "PRE do: fix the build!",
            tools: &[("jq", "1.7.1")],
        },
    );
    Ok(())
}

fn refused(result: Result<Applied, LoadError>, want: LoadError, reason: &str) {
    assert_eq!(result.err(), Some(want));
    assert_eq!(want.reason(), reason);
    assert_eq!(want.to_string(), reason);
}

#[test]
fn refuse_fetch() {
    assert_eq!(
        LoadError::Fetch.reason(),
        "profile invalid: profile could not be fetched"
    );
}

#[test]
fn refuse_mismatch() {
    let profile = Profile::default();
    let mut expected = reference(&profile);
    expected.name = "other".to_owned();
    refused(
        load(&expected, &reply(&profile, Vec::new()), None, true),
        LoadError::Mismatch,
        "profile invalid: server sent another profile than the job names",
    );
}

#[test]
fn refuse_ref_hash() {
    let profile = Profile::default();
    let mut expected = reference(&profile);
    expected.hash = "XYZ".to_owned();
    let mut sent = reply(&profile, Vec::new());
    sent.profile = Some(expected.clone());
    refused(
        load(&expected, &sent, None, true),
        LoadError::RefHash,
        "profile invalid: job profile hash is malformed",
    );
}

#[test]
fn refuse_catalog() {
    refused(
        load_profile(
            &Profile::default(),
            vec![wire(99, "s1", "n", "x", true)],
            true,
        ),
        LoadError::Catalog,
        "profile invalid: the catalog snapshot is not valid",
    );
}

#[test]
fn refuse_catalog_too_large() {
    let many = (0..=MAX_BLOB_CATALOG_ITEMS)
        .map(|n| wire(SKILL, &format!("s{n}"), &format!("n{n}"), "x", true))
        .collect();
    refused(
        load_profile(&Profile::default(), many, true),
        LoadError::CatalogTooLarge,
        "profile invalid: the catalog snapshot is too large",
    );
}

#[test]
fn refuse_catalog_duplicate() {
    let twice = vec![
        wire(SKILL, "a", "one", "x", true),
        wire(SKILL, "a", "two", "x", true),
    ];
    refused(
        load_profile(&Profile::default(), twice, true),
        LoadError::CatalogDuplicate,
        "profile invalid: the catalog snapshot repeats an item id",
    );
}

#[test]
fn refuse_catalog_digest() {
    let mut item = wire(SKILL, "a", "one", "x", true);
    item.digest = vec![0; 32];
    refused(
        load_profile(&Profile::default(), vec![item], true),
        LoadError::CatalogDigest,
        "profile invalid: a catalog item digest does not match",
    );
}

#[test]
fn refuse_catalog_name() {
    refused(
        load_profile(
            &Profile::default(),
            vec![wire(SKILL, "a", "Bad Name", "x", true)],
            true,
        ),
        LoadError::CatalogName,
        "profile invalid: a catalog item name is not allowed",
    );
}

#[test]
fn refuse_catalog_body() {
    refused(
        load_profile(
            &Profile::default(),
            vec![wire(SKILL, "a", "one", "", true)],
            true,
        ),
        LoadError::CatalogBody,
        "profile invalid: a catalog item body is not allowed",
    );
}

#[test]
fn refuse_too_large() {
    let profile = Profile::default();
    let mut sent = reply(&profile, Vec::new());
    sent.content = vec![b' '; MAX_PROFILE_JSON_BYTES + 1];
    refused(
        load(&reference(&profile), &sent, None, true),
        LoadError::TooLarge,
        "profile invalid: profile blob is too large",
    );
}

#[test]
fn refuse_tool_entry() {
    let profile = Profile::default();
    let mut sent = reply(&profile, Vec::new());
    sent.content = br#"{"tools":[{"name":"emacs","version":"1"}]}"#.to_vec();
    refused(
        load(&reference(&profile), &sent, None, true),
        LoadError::ToolEntry,
        "profile invalid: a profile tool is not in the registry or its version is not an exact pin",
    );
}

#[test]
fn refuse_malformed() {
    let profile = Profile::default();
    let mut sent = reply(&profile, Vec::new());
    sent.content = b"not json".to_vec();
    refused(
        load(&reference(&profile), &sent, None, true),
        LoadError::Malformed,
        "profile invalid: profile blob is not profile JSON",
    );
}

#[test]
fn refuse_not_canonical() {
    let profile = Profile::default();
    let mut sent = reply(&profile, Vec::new());
    sent.content = b"{ }".to_vec();
    refused(
        load(&reference(&profile), &sent, None, true),
        LoadError::NotCanonical,
        "profile invalid: profile blob is not canonical",
    );
}

#[test]
fn refuse_hash_mismatch() {
    let profile = Profile::default();
    let other = Profile {
        model: Some("opus".to_owned()),
        ..Profile::default()
    };
    let mut sent = reply(&profile, Vec::new());
    sent.content = other.canonical_json();
    refused(
        load(&reference(&profile), &sent, None, true),
        LoadError::HashMismatch,
        "profile invalid: profile hash does not match the job",
    );
}

#[test]
fn refuse_invalid() {
    let profile = Profile {
        max_turns: Some(0),
        ..Profile::default()
    };
    refused(
        load_profile(&profile, Vec::new(), true),
        LoadError::Invalid(ProfileInvalid::MaxTurns),
        "profile invalid: profile max_turns is out of range",
    );
}

#[test]
fn refuse_model_denied() -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile {
        model: Some("claude-haiku-4-5".to_owned()),
        ..Profile::default()
    };
    let list = ModelAllowlist::new(["claude-opus-4-1"])?;
    refused(
        load(
            &reference(&profile),
            &reply(&profile, Vec::new()),
            Some(&list),
            true,
        ),
        LoadError::ModelDenied,
        "profile invalid: profile model is not in the box allowlist",
    );
    Ok(())
}

#[test]
fn refuse_tools_not_granted() -> Result<(), Box<dyn std::error::Error>> {
    let profile = v2_tools()?;
    refused(
        load_profile(&profile, Vec::new(), false),
        LoadError::ToolsNotGranted,
        "profile invalid: profile tools are not granted by the server",
    );
    Ok(())
}

#[test]
fn refuse_apply_collision() {
    let profile = Profile {
        context_files: vec![file("A.md", "x"), file("a.md", "y")],
        ..Profile::default()
    };
    refused(
        load_profile(&profile, Vec::new(), true),
        LoadError::Apply(ApplyError::Collision),
        "profile invalid: profile paths collide when compared without case",
    );
}

#[test]
fn refuse_apply_import_path() {
    let profile = Profile {
        context_files: vec![file("a b.md", "x")],
        ..Profile::default()
    };
    refused(
        load_profile(&profile, Vec::new(), true),
        LoadError::Apply(ApplyError::ImportPath),
        "profile invalid: profile context file path holds whitespace",
    );
}

#[test]
fn refuse_apply_default_path() {
    refused(
        load_profile(
            &Profile::default(),
            vec![wire(SKILL, "a", "fetch", "x", true)],
            true,
        ),
        LoadError::Apply(ApplyError::DefaultPath),
        "profile invalid: profile could not be laid over the bundle",
    );
}

#[test]
fn refuse_apply_subagent() {
    refused(
        load_profile(
            &Profile::default(),
            vec![wire(SUBAGENT, "a", "bad", "---\nmodel: opus\n---\nx", true)],
            true,
        ),
        LoadError::Apply(ApplyError::Subagent),
        "profile invalid: profile could not be laid over the bundle",
    );
}

#[test]
fn refuse_apply_tool() -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile {
        tools: vec![ToolSpec::new("node", "20.11.1")?],
        ..Profile::default()
    };
    refused(
        load_profile(
            &profile,
            vec![wire(TOOL, "t1", "node", "22.1.0", true)],
            true,
        ),
        LoadError::Apply(ApplyError::Tool),
        "profile invalid: profile could not be laid over the bundle",
    );
    Ok(())
}

#[test]
fn refuse_apply_bundle() {
    let many = (0..70)
        .map(|n| wire(SKILL, &format!("s{n}"), &format!("n{n}"), "x", true))
        .collect();
    refused(
        load_profile(&Profile::default(), many, true),
        LoadError::Apply(ApplyError::Bundle(BundleError::TooMany)),
        "profile invalid: profile could not be laid over the bundle",
    );
}

#[test]
fn delta_a_legacy_skill_that_case_folds_onto_an_inline_skill_is_refused() {
    let profile = Profile {
        skills: vec![Skill {
            name: "Lint".to_owned(),
            files: vec![file("ref.md", "R")],
        }],
        ..Profile::default()
    };
    refused(
        load_profile(&profile, vec![wire(SKILL, "s1", "lint", "x", true)], true),
        LoadError::Apply(ApplyError::Collision),
        "profile invalid: profile paths collide when compared without case",
    );
}

#[test]
fn delta_a_legacy_item_with_a_windows_device_name_is_refused() {
    for item in [
        wire(SKILL, "s1", "con", "x", true),
        wire(CONTEXT, "c1", "nul", "x", true),
        wire(SUBAGENT, "a1", "aux", "x", true),
    ] {
        let got = load_profile(&Profile::default(), vec![item], true);
        assert_eq!(
            got.err().map(|err| err.reason()),
            Some("profile invalid: a profile path or skill name is not allowed")
        );
    }
}

fn layer_reply(mode: CoreMode) -> Result<v1::GetJobLayersReply, Box<dyn std::error::Error>> {
    let platform = PlatformLayerText::new("platform rules".to_owned())?;
    let boxed = CoreBox::new(mode, "box rules".to_owned())?;
    let wire_mode = match mode {
        CoreMode::Append => v1::BoxLayerMode::Append,
        CoreMode::Replace => v1::BoxLayerMode::Replace,
    };
    Ok(v1::GetJobLayersReply {
        platform: Some(v1::PlatformLayer {
            version: 1,
            text: platform.text().to_owned(),
            hash: platform.hash().to_string(),
        }),
        box_layer: Some(v1::BoxLayer {
            version: 1,
            mode: wire_mode.into(),
            text: boxed.text().to_owned(),
            hash: boxed.hash().to_string(),
        }),
    })
}

fn wire_pin(version: i32, hash: &str) -> Result<PinnedLayer, Box<dyn std::error::Error>> {
    Ok(PinnedLayer::new(u32::try_from(version)?, hash)?)
}

fn reply_pins(reply: &v1::GetJobLayersReply) -> Result<LayerPins, Box<dyn std::error::Error>> {
    let platform = reply
        .platform
        .as_ref()
        .map(|l| wire_pin(l.version, &l.hash))
        .transpose()?;
    let box_layer = reply
        .box_layer
        .as_ref()
        .map(|l| wire_pin(l.version, &l.hash))
        .transpose()?;
    Ok(LayerPins::new(platform, false, box_layer)?)
}

fn layered(mode: CoreMode, runner: RunnerKind) -> Result<Instructions, Box<dyn std::error::Error>> {
    let reply = layer_reply(mode)?;
    Ok(Instructions {
        layers: layers::verify(&reply, &reply_pins(&reply)?)?,
        runner,
    })
}

fn layered_sha(
    profile: &Profile,
    instructions: &Instructions,
) -> Result<String, Box<dyn std::error::Error>> {
    let applied = apply_layered(
        profile,
        &[],
        &Bundle::default(),
        &ceilings(),
        JOB_PROMPT,
        instructions,
    )?;
    Ok(applied.bundle.sha256())
}

#[test]
fn golden_layers_empty_keep_the_v1_full_bundle() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        layered_sha(&v1_full(), &Instructions::default())?,
        "fdc68ed643dd42a6098b961c6702b187baf28ad6362c08c60180d0fba8bc9831"
    );
    Ok(())
}

#[test]
fn golden_layers_v1_full_claude_platform_and_append_box() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(
        layered_sha(&v1_full(), &layered(CoreMode::Append, RunnerKind::Claude)?)?,
        "edb6545fee5edd2af412911caef5efdbb53fcd75bf52e28bf5c25d44b68f59ee"
    );
    Ok(())
}

#[test]
fn golden_layers_v1_full_codex_agents_md() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        layered_sha(&v1_full(), &layered(CoreMode::Append, RunnerKind::Codex)?)?,
        "4dea663ce712b0c9e68f815b68a46b8167641940767d20a7054d57dd535eff27"
    );
    Ok(())
}

#[test]
fn golden_layers_v1_full_platform_off_kimi_replace() -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile {
        platform_layer: PlatformLayer::Off,
        ..v1_full()
    };
    assert_eq!(
        layered_sha(&profile, &layered(CoreMode::Replace, RunnerKind::Kimi)?)?,
        "da25f259ca0c520930a8ef0492e7164117e8566c293c9e917989e3d3c1750d09"
    );
    Ok(())
}

#[test]
fn golden_layers_no_profile_codex() -> Result<(), Box<dyn std::error::Error>> {
    let bundle = apply_layered(
        &Profile::default(),
        &[],
        &Bundle::default(),
        &ceilings(),
        JOB_PROMPT,
        &layered(CoreMode::Append, RunnerKind::Codex)?,
    )?
    .bundle;
    assert_eq!(
        bundle.sha256(),
        "0d82cdbb5e4869d76b7a83cb5b02b5f3ed751606fdf1efd88d5882a561f898e6"
    );
    Ok(())
}

#[test]
fn golden_layers_refusal_reasons() {
    let rows = [
        (
            LayerRefusal::Fetch,
            "instruction layers could not be fetched",
        ),
        (
            LayerRefusal::NotFound,
            "instruction layers were not found for this job",
        ),
        (
            LayerRefusal::PinMismatch,
            "instruction layer does not match its pin",
        ),
        (LayerRefusal::Hash, "instruction layer hash is malformed"),
        (LayerRefusal::Mode, "box layer mode is not set"),
        (LayerRefusal::TooLarge, "instruction layer is too large"),
        (LayerRefusal::Compose, "instructions could not be composed"),
    ];
    for (refusal, reason) in rows {
        assert_eq!(LoadError::Layers(refusal).reason(), reason);
    }
}

fn big_context() -> Profile {
    let text = "c".repeat(200 * 1024);
    Profile {
        context_files: vec![file("a.md", &text), file("b.md", &text)],
        ..Profile::default()
    }
}

#[test]
fn claude_job_with_context_over_the_instruction_cap_applies()
-> Result<(), Box<dyn std::error::Error>> {
    apply_layered(
        &big_context(),
        &[],
        &Bundle::default(),
        &ceilings(),
        JOB_PROMPT,
        &layered(CoreMode::Append, RunnerKind::Claude)?,
    )?;
    Ok(())
}

#[test]
fn codex_job_with_context_over_the_instruction_cap_is_refused()
-> Result<(), Box<dyn std::error::Error>> {
    let result = apply_layered(
        &big_context(),
        &[],
        &Bundle::default(),
        &ceilings(),
        JOB_PROMPT,
        &layered(CoreMode::Append, RunnerKind::Codex)?,
    );
    assert!(matches!(
        result,
        Err(ApplyError::Bundle(BundleError::TooLarge))
    ));
    Ok(())
}
