//! Tests for `fleet_core::profile::projection`: capture and the apply plan of ADR-0076.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

use fleet_core::catalog::{CatalogItem, CatalogKind, RunnerKind};
use fleet_core::profile::local_path::{LocalPath, LocalPathRefusal};
use fleet_core::profile::projection::{
    BLOCK_BEGIN, BLOCK_END, CaptureError, Captured, ClaudeMd, ClaudeMdOwnership, DropReason,
    Dropped, FrontmatterGrant, JOB_CTX_DIR, MAX_YAML_ALIASES, MAX_YAML_DEPTH, Newline, Owned,
    PermissionIntent, Plan, PlanError, PlanInput, Prior, TargetKind, TargetSnapshot, Trust,
    apply_plan, capture, frontmatter_grants,
};
use fleet_core::text::is_hostile;
use fleet_core::tools::ToolSpec;
use fleet_core::{
    Attribution, Composed, ContextFile, PlatformLayer, Profile, Settings, SettingsPermissions,
    Skill, Subagent, compose,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

fn snapshot(files: &[(&str, &str)], settings: Option<Value>) -> TargetSnapshot {
    TargetSnapshot {
        files: files
            .iter()
            .map(|(p, t)| ((*p).to_owned(), t.as_bytes().to_vec()))
            .collect(),
        settings,
    }
}

fn plan_with(
    profile: &Profile,
    target: &TargetSnapshot,
    owned: &Owned,
    trust: Trust,
    composed: Option<&Composed>,
) -> Result<Plan, PlanError> {
    apply_plan(&PlanInput {
        kind: TargetKind::User,
        profile,
        target,
        owned,
        trust,
        composed,
        legacy: &[],
    })
}

fn plan(profile: &Profile, target: &TargetSnapshot, trust: Trust) -> Result<Plan, PlanError> {
    plan_with(profile, target, &Owned::default(), trust, None)
}

fn capture_user(target: &TargetSnapshot) -> Result<Captured, Box<dyn Error>> {
    Ok(capture(TargetKind::User, target)?)
}

fn file(path: &str, text: &str) -> ContextFile {
    ContextFile {
        path: path.to_owned(),
        text: text.to_owned(),
    }
}

fn text_of(snapshot: &TargetSnapshot, path: &str) -> Result<String, Box<dyn Error>> {
    let bytes = snapshot.files.get(path).ok_or("file missing")?;
    Ok(String::from_utf8(bytes.clone())?)
}

fn rules(settings: &Value, key: &str) -> Vec<String> {
    settings
        .pointer(&format!("/permissions/{key}"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn full_profile() -> Result<Profile, Box<dyn Error>> {
    Ok(Profile {
        claude_md: Some("# Notes\n\nBe brief.\n".to_owned()),
        context_files: vec![
            file("guide.md", "guide text\n"),
            file("ref/api.md", "api\n"),
        ],
        skills: vec![
            Skill {
                name: "lint".to_owned(),
                files: vec![file("SKILL.md", "lint skill\n"), file("ref/x.md", "x\n")],
            },
            Skill {
                name: "review".to_owned(),
                files: vec![file("SKILL.md", "review skill\n")],
            },
        ],
        subagents: vec![
            Subagent::new("planner", "plan things\n")?,
            Subagent::new("tester", "test things\n")?,
        ],
        model: Some("sonnet".to_owned()),
        allow: vec!["Bash(ls:*)".to_owned(), "Read".to_owned()],
        deny: vec!["WebFetch".to_owned()],
        settings: Some(Settings {
            attribution: Some(Attribution {
                commit: Some("by fleet".to_owned()),
                pr: Some("pr by fleet".to_owned()),
            }),
            ..Settings::default()
        }),
        ..Profile::default()
    })
}

#[test]
fn round_trip_capture_apply_capture_is_equal_per_field() -> TestResult {
    let original = full_profile()?;
    let empty = TargetSnapshot::default();
    let first = plan(&original, &empty, Trust::Trusted)?.apply_to(&empty);
    let captured = capture_user(&first)?;
    let again = plan(&captured.profile, &empty, Trust::Trusted)?.apply_to(&empty);
    let recaptured = capture_user(&again)?;
    for profile in [&captured.profile, &recaptured.profile] {
        assert_eq!(profile.claude_md, original.claude_md);
        assert_eq!(profile.context_files, original.context_files);
        assert_eq!(profile.skills, original.skills);
        assert_eq!(profile.subagents, original.subagents);
        assert_eq!(profile.model, original.model);
        assert_eq!(profile.allow, original.allow);
        assert_eq!(profile.deny, original.deny);
        assert_eq!(profile.settings, original.settings);
    }
    assert_eq!(captured.dropped, Vec::new());
    assert_eq!(first, again);
    Ok(())
}

#[test]
fn subagents_project_to_agents_name_md() -> TestResult {
    let profile = Profile {
        subagents: vec![Subagent::new("planner", "plan things\n")?],
        ..Profile::default()
    };
    let plan = plan(&profile, &TargetSnapshot::default(), Trust::Untrusted)?;
    let paths: Vec<&str> = plan
        .writes
        .iter()
        .flat_map(|w| w.files.iter().map(|f| f.path.as_str()))
        .collect();
    assert_eq!(paths, vec!["agents/planner.md"]);
    assert_eq!(
        plan.owned.files,
        BTreeSet::from(["agents/planner.md".to_owned()])
    );
    Ok(())
}

fn dropped_for(key: &str) -> Result<Vec<Dropped>, Box<dyn Error>> {
    let mut settings = serde_json::Map::new();
    settings.insert(key.to_owned(), json!({"x": "secret-ish"}));
    settings.insert("model".to_owned(), json!("sonnet"));
    let captured = capture_user(&snapshot(&[], Some(Value::Object(settings))))?;
    assert_eq!(captured.profile.model.as_deref(), Some("sonnet"));
    Ok(captured.dropped)
}

#[test]
fn capture_drops_hooks() -> TestResult {
    assert_eq!(
        dropped_for("hooks")?,
        vec![Dropped {
            item: "hooks".to_owned(),
            reason: DropReason::Hooks
        }]
    );
    Ok(())
}

#[test]
fn capture_drops_mcp_servers() -> TestResult {
    assert_eq!(
        dropped_for("mcpServers")?,
        vec![Dropped {
            item: "mcpServers".to_owned(),
            reason: DropReason::McpServers
        }]
    );
    Ok(())
}

#[test]
fn capture_drops_env() -> TestResult {
    assert_eq!(
        dropped_for("env")?,
        vec![Dropped {
            item: "env".to_owned(),
            reason: DropReason::Env
        }]
    );
    Ok(())
}

#[test]
fn capture_drops_api_key_helper() -> TestResult {
    assert_eq!(
        dropped_for("apiKeyHelper")?,
        vec![Dropped {
            item: "apiKeyHelper".to_owned(),
            reason: DropReason::ApiKeyHelper
        }]
    );
    Ok(())
}

#[test]
fn capture_drops_unknown_key() -> TestResult {
    assert_eq!(
        dropped_for("statusLine")?,
        vec![Dropped {
            item: "statusLine".to_owned(),
            reason: DropReason::UnknownKey
        }]
    );
    Ok(())
}

#[test]
fn capture_drops_unknown_permissions_key() -> TestResult {
    let captured = capture_user(&snapshot(
        &[],
        Some(json!({"permissions": {"allow": ["Read"], "defaultMode": "acceptEdits"}})),
    ))?;
    assert_eq!(captured.profile.allow, vec!["Read".to_owned()]);
    assert_eq!(
        captured.dropped,
        vec![Dropped {
            item: "permissions.defaultMode".to_owned(),
            reason: DropReason::UnknownKey
        }]
    );
    Ok(())
}

#[test]
fn capture_sanitises_hostile_settings_keys() -> TestResult {
    let hostile = [
        "a\rb",
        "a\r\nb",
        "a\u{85}b",
        "a\u{2028}b",
        "a\u{202e}b",
        "a\u{e0041}b",
        "a\0b",
        "a\nb",
    ];
    for key in hostile {
        let mut settings = serde_json::Map::new();
        settings.insert(key.to_owned(), json!(1));
        let captured = capture_user(&snapshot(&[], Some(Value::Object(settings))))?;
        assert_eq!(
            captured.dropped,
            vec![Dropped {
                item: "ab".to_owned(),
                reason: DropReason::UnknownKey
            }],
            "{key:?}"
        );
    }
    let long = "k".repeat(4096);
    let mut settings = serde_json::Map::new();
    settings.insert(long, json!(1));
    let captured = capture_user(&snapshot(&[], Some(Value::Object(settings))))?;
    let item = &captured.dropped.first().ok_or("no drop")?.item;
    assert_eq!(item.len(), fleet_core::MAX_PATH_BYTES);
    assert!(!item.chars().any(is_hostile));
    Ok(())
}

#[test]
fn capture_drops_an_uppercase_subagent_name() -> TestResult {
    let captured = capture_user(&snapshot(
        &[
            ("agents/Review.md", "review\n"),
            ("agents/planner.md", "plan\n"),
        ],
        None,
    ))?;
    assert_eq!(
        captured
            .profile
            .subagents
            .iter()
            .map(Subagent::name)
            .collect::<Vec<_>>(),
        vec!["planner"]
    );
    assert_eq!(
        captured.dropped,
        vec![Dropped {
            item: "agents/Review.md".to_owned(),
            reason: DropReason::SubagentName
        }]
    );
    Ok(())
}

#[test]
fn capture_drops_non_subagent_files_and_binary_and_dot_files() -> TestResult {
    let mut target = snapshot(
        &[
            ("agents/x/y.md", "nested\n"),
            ("agents/notes.txt", "txt\n"),
            ("skills/lint/.hidden", "dot\n"),
            ("skills/stray.md", "stray\n"),
            ("skills/Bad Name/SKILL.md", "x\n"),
            ("history.jsonl", "{}\n"),
        ],
        None,
    );
    target
        .files
        .insert("skills/lint/bin.dat".to_owned(), vec![0xff, 0xfe, 0x00]);
    let captured = capture_user(&target)?;
    assert_eq!(captured.profile, Profile::default());
    let reasons: BTreeMap<String, DropReason> = captured
        .dropped
        .into_iter()
        .map(|d| (d.item, d.reason))
        .collect();
    assert_eq!(
        reasons,
        BTreeMap::from([
            ("agents/x/y.md".to_owned(), DropReason::NotSubagentFile),
            ("agents/notes.txt".to_owned(), DropReason::NotSubagentFile),
            (
                "skills/lint/.hidden".to_owned(),
                DropReason::Path(LocalPathRefusal::LeadingDot)
            ),
            ("skills/stray.md".to_owned(), DropReason::NotInSkill),
            (
                "skills/Bad Name/SKILL.md".to_owned(),
                DropReason::SkillName(LocalPathRefusal::SkillName)
            ),
            ("skills/lint/bin.dat".to_owned(), DropReason::Binary),
        ])
    );
    Ok(())
}

#[test]
fn deny_applies_without_trust() -> TestResult {
    let profile = Profile {
        deny: vec!["WebFetch".to_owned()],
        ..Profile::default()
    };
    let plan = plan(&profile, &TargetSnapshot::default(), Trust::Untrusted)?;
    let settings = plan.settings.ok_or("settings unchanged")?;
    assert_eq!(rules(&settings, "deny"), vec!["WebFetch".to_owned()]);
    Ok(())
}

#[test]
fn allow_is_withheld_without_trust() -> TestResult {
    let profile = Profile {
        allow: vec!["Bash".to_owned()],
        settings: Some(Settings {
            permissions: Some(SettingsPermissions {
                allow: vec!["Read".to_owned()],
                deny: Vec::new(),
            }),
            ..Settings::default()
        }),
        ..Profile::default()
    };
    let plan = plan(&profile, &TargetSnapshot::default(), Trust::Untrusted)?;
    assert_eq!(plan.settings, None);
    assert_eq!(
        plan.withheld_allow,
        vec!["Bash".to_owned(), "Read".to_owned()]
    );
    assert_eq!(plan.owned.allow, Vec::<String>::new());
    Ok(())
}

#[test]
fn allow_applies_with_trust() -> TestResult {
    let profile = Profile {
        allow: vec!["Bash".to_owned()],
        ..Profile::default()
    };
    let plan = plan(&profile, &TargetSnapshot::default(), Trust::Trusted)?;
    let settings = plan.settings.ok_or("settings unchanged")?;
    assert_eq!(rules(&settings, "allow"), vec!["Bash".to_owned()]);
    assert_eq!(plan.withheld_allow, Vec::<String>::new());
    assert_eq!(plan.owned.allow, vec!["Bash".to_owned()]);
    Ok(())
}

#[test]
fn user_permission_entries_survive_apply_and_switch() -> TestResult {
    let target = snapshot(
        &[],
        Some(json!({
            "permissions": {"allow": ["Read", "Bash(git:*)"], "deny": ["Edit"], "ask": ["Write"]},
            "hooks": {"x": 1},
        })),
    );
    let first = Profile {
        allow: vec!["Read".to_owned(), "Grep".to_owned()],
        deny: vec!["WebFetch".to_owned()],
        ..Profile::default()
    };
    let one = plan(&first, &target, Trust::Trusted)?;
    let applied = one.apply_to(&target);
    let settings = applied.settings.clone().ok_or("no settings")?;
    assert_eq!(
        rules(&settings, "allow"),
        vec![
            "Read".to_owned(),
            "Bash(git:*)".to_owned(),
            "Grep".to_owned()
        ]
    );
    assert_eq!(
        rules(&settings, "deny"),
        vec!["Edit".to_owned(), "WebFetch".to_owned()]
    );
    assert_eq!(one.owned.allow, vec!["Grep".to_owned()]);
    assert_eq!(settings.get("hooks"), Some(&json!({"x": 1})));
    assert_eq!(
        settings.pointer("/permissions/ask"),
        Some(&json!(["Write"]))
    );
    let two = plan_with(
        &Profile::default(),
        &applied,
        &one.owned,
        Trust::Trusted,
        None,
    )?;
    let after = two.apply_to(&applied).settings.ok_or("no settings")?;
    assert_eq!(
        rules(&after, "allow"),
        vec!["Read".to_owned(), "Bash(git:*)".to_owned()]
    );
    assert_eq!(rules(&after, "deny"), vec!["Edit".to_owned()]);
    Ok(())
}

fn ctx_profile(paths: &[&str]) -> Profile {
    Profile {
        context_files: paths.iter().map(|p| file(p, "ctx\n")).collect(),
        ..Profile::default()
    }
}

#[test]
fn managed_block_is_inserted_into_an_unowned_claude_md() -> TestResult {
    let target = snapshot(&[("CLAUDE.md", "user text\n")], None);
    let plan = plan(&ctx_profile(&["a.md"]), &target, Trust::Untrusted)?;
    let after = plan.apply_to(&target);
    assert_eq!(
        text_of(&after, "CLAUDE.md")?,
        format!("user text\n\n{BLOCK_BEGIN}\n@fleet-ctx/a.md\n{BLOCK_END}\n")
    );
    let write = plan.writes.first().ok_or("no write")?;
    assert_eq!(write.prior, Prior::BlockEdit);
    assert_eq!(plan.owned.claude_md, Some(ClaudeMdOwnership::Block));
    Ok(())
}

#[test]
fn managed_block_is_replaced_in_place() -> TestResult {
    let target = snapshot(&[("CLAUDE.md", "user text\n")], None);
    let one = plan(&ctx_profile(&["a.md"]), &target, Trust::Untrusted)?;
    let mut applied = one.apply_to(&target);
    let edited = format!("{}more user text\n", text_of(&applied, "CLAUDE.md")?);
    applied
        .files
        .insert("CLAUDE.md".to_owned(), edited.into_bytes());
    let two = plan_with(
        &ctx_profile(&["b.md"]),
        &applied,
        &one.owned,
        Trust::Untrusted,
        None,
    )?;
    let after = two.apply_to(&applied);
    assert_eq!(
        text_of(&after, "CLAUDE.md")?,
        format!("user text\n\n{BLOCK_BEGIN}\n@fleet-ctx/b.md\n{BLOCK_END}\nmore user text\n")
    );
    assert_eq!(two.removes, vec!["fleet-ctx/a.md".to_owned()]);
    assert!(!after.files.contains_key("fleet-ctx/a.md"));
    Ok(())
}

#[test]
fn managed_block_is_removed_when_no_context_remains() -> TestResult {
    let target = snapshot(&[("CLAUDE.md", "user text\n")], None);
    let one = plan(&ctx_profile(&["a.md"]), &target, Trust::Untrusted)?;
    let applied = one.apply_to(&target);
    let two = plan_with(
        &Profile::default(),
        &applied,
        &one.owned,
        Trust::Untrusted,
        None,
    )?;
    let after = two.apply_to(&applied);
    assert_eq!(text_of(&after, "CLAUDE.md")?, "user text\n");
    assert_eq!(two.owned.claude_md, None);
    Ok(())
}

#[test]
fn composed_text_without_profile_text_fills_the_block_and_keeps_user_text() -> TestResult {
    let user = format!("above\n\n{BLOCK_BEGIN}\nold\n{BLOCK_END}\nbelow\n");
    let target = snapshot(&[("CLAUDE.md", user.as_str())], None);
    let profile = ctx_profile(&["a.md"]);
    let one = plan(&profile, &target, Trust::Untrusted)?;
    let applied = one.apply_to(&target);
    let composed = compose(
        None,
        PlatformLayer::On,
        "layered text\n",
        None,
        JOB_CTX_DIR,
        &[],
    )?;
    let two = plan_with(
        &profile,
        &applied,
        &one.owned,
        Trust::Untrusted,
        Some(&composed),
    )?;
    assert_eq!(
        text_of(&two.apply_to(&applied), "CLAUDE.md")?,
        format!("above\n\n{BLOCK_BEGIN}\nlayered text\n{BLOCK_END}\nbelow\n")
    );
    assert_eq!(two.owned.claude_md, Some(ClaudeMdOwnership::Block));
    Ok(())
}

#[test]
fn whole_owned_claude_md_is_removed_when_the_profile_drops_it() -> TestResult {
    let profile = Profile {
        claude_md: Some("mine\n".to_owned()),
        ..Profile::default()
    };
    let empty = TargetSnapshot::default();
    let one = plan(&profile, &empty, Trust::Untrusted)?;
    let applied = one.apply_to(&empty);
    let two = plan_with(
        &Profile::default(),
        &applied,
        &one.owned,
        Trust::Untrusted,
        None,
    )?;
    assert_eq!(two.removes, vec!["CLAUDE.md".to_owned()]);
    assert!(!two.apply_to(&applied).files.contains_key("CLAUDE.md"));
    Ok(())
}

#[test]
fn a_marker_line_in_claude_md_is_refused() {
    for marker in [BLOCK_BEGIN, BLOCK_END] {
        let profile = Profile {
            claude_md: Some(format!("text\n  {marker}\nmore\n")),
            ..Profile::default()
        };
        assert_eq!(
            plan(&profile, &TargetSnapshot::default(), Trust::Trusted),
            Err(PlanError::MarkerInText)
        );
    }
}

#[test]
fn an_import_outside_the_target_needs_trust() -> TestResult {
    for line in [
        "@/etc/x",
        "@~/.ssh/id_ed25519",
        "@../x",
        "@a/../../x",
        "@C:\\x",
        "@\\\\server\\x",
    ] {
        let profile = Profile {
            claude_md: Some(format!("text\n{line}\n")),
            ..Profile::default()
        };
        assert_eq!(
            plan(&profile, &TargetSnapshot::default(), Trust::Untrusted),
            Err(PlanError::ImportNeedsTrust),
            "{line}"
        );
        plan(&profile, &TargetSnapshot::default(), Trust::Trusted)?;
    }
    let inside = Profile {
        claude_md: Some("@fleet-ctx/a.md\n".to_owned()),
        ..Profile::default()
    };
    plan(&inside, &TargetSnapshot::default(), Trust::Untrusted)?;
    Ok(())
}

#[test]
fn capture_never_emits_tools() -> TestResult {
    let captured = capture_user(&snapshot(
        &[("CLAUDE.md", "x\n")],
        Some(json!({"tools": [{"name": "t", "command": ["true"]}]})),
    ))?;
    assert_eq!(captured.profile.tools, Vec::new());
    assert_eq!(
        captured.dropped,
        vec![Dropped {
            item: "tools".to_owned(),
            reason: DropReason::UnknownKey
        }]
    );
    Ok(())
}

#[test]
fn apply_plan_never_writes_tools() -> TestResult {
    let with_tools = Profile {
        tools: vec![ToolSpec::new("jq", "1.7")?],
        model: Some("sonnet".to_owned()),
        ..Profile::default()
    };
    let without = Profile {
        model: Some("sonnet".to_owned()),
        ..Profile::default()
    };
    let target = TargetSnapshot::default();
    assert_eq!(
        plan(&with_tools, &target, Trust::Trusted)?,
        plan(&without, &target, Trust::Trusted)?
    );
    Ok(())
}

#[test]
fn an_unowned_same_name_skill_is_overwritten_baseline_first() -> TestResult {
    let target = snapshot(
        &[
            ("skills/review/SKILL.md", "local review\n"),
            ("skills/review/extra.md", "local extra\n"),
        ],
        None,
    );
    let profile = Profile {
        skills: vec![Skill {
            name: "review".to_owned(),
            files: vec![file("SKILL.md", "profile review\n")],
        }],
        ..Profile::default()
    };
    let plan = plan(&profile, &target, Trust::Untrusted)?;
    let write = plan.writes.first().ok_or("no write")?;
    assert_eq!(write.unit, "skills/review");
    assert_eq!(write.prior, Prior::BaselineFirst);
    let after = plan.apply_to(&target);
    assert_eq!(
        text_of(&after, "skills/review/SKILL.md")?,
        "profile review\n"
    );
    assert!(!after.files.contains_key("skills/review/extra.md"));
    Ok(())
}

#[test]
fn a_case_variant_skill_dir_with_an_invalid_file_is_baseline_first() -> TestResult {
    let target = snapshot(&[("Skills/Review/notes.md.", "local\n")], None);
    let profile = Profile {
        skills: vec![Skill {
            name: "review".to_owned(),
            files: vec![file("SKILL.md", "profile review\n")],
        }],
        ..Profile::default()
    };
    let plan = plan(&profile, &target, Trust::Untrusted)?;
    let write = plan.writes.first().ok_or("no write")?;
    assert_eq!(write.prior, Prior::BaselineFirst);
    assert!(
        !plan
            .apply_to(&target)
            .files
            .contains_key("Skills/Review/notes.md.")
    );
    Ok(())
}

#[test]
fn skill_priors_cover_absent_identical_and_owned() -> TestResult {
    let profile = Profile {
        skills: vec![Skill {
            name: "review".to_owned(),
            files: vec![file("SKILL.md", "same\n")],
        }],
        ..Profile::default()
    };
    let prior = |target: &TargetSnapshot, owned: &Owned| -> Result<Prior, Box<dyn Error>> {
        let plan = plan_with(&profile, target, owned, Trust::Untrusted, None)?;
        Ok(plan.writes.first().ok_or("no write")?.prior)
    };
    let same = snapshot(&[("skills/review/SKILL.md", "same\n")], None);
    let other = snapshot(&[("skills/review/SKILL.md", "other\n")], None);
    let owned = Owned {
        skill_dirs: BTreeSet::from(["skills/review".to_owned()]),
        ..Owned::default()
    };
    assert_eq!(
        prior(&TargetSnapshot::default(), &Owned::default())?,
        Prior::Absent
    );
    assert_eq!(prior(&same, &Owned::default())?, Prior::Identical);
    assert_eq!(prior(&other, &owned)?, Prior::Owned);
    assert_eq!(prior(&other, &Owned::default())?, Prior::BaselineFirst);
    Ok(())
}

#[test]
fn file_priors_cover_absent_identical_owned_and_conflict() -> TestResult {
    let profile = ctx_profile(&["a.md"]);
    let prior = |target: &TargetSnapshot, owned: &Owned| -> Result<Prior, Box<dyn Error>> {
        let plan = plan_with(&profile, target, owned, Trust::Untrusted, None)?;
        Ok(plan
            .writes
            .iter()
            .find(|w| w.unit == "fleet-ctx/a.md")
            .ok_or("no write")?
            .prior)
    };
    let same = snapshot(&[("fleet-ctx/a.md", "ctx\n")], None);
    let other = snapshot(&[("fleet-ctx/a.md", "other\n")], None);
    let owned = Owned {
        files: BTreeSet::from(["fleet-ctx/a.md".to_owned()]),
        ..Owned::default()
    };
    assert_eq!(
        prior(&TargetSnapshot::default(), &Owned::default())?,
        Prior::Absent
    );
    assert_eq!(prior(&same, &Owned::default())?, Prior::Identical);
    assert_eq!(prior(&other, &owned)?, Prior::Owned);
    assert_eq!(prior(&other, &Owned::default())?, Prior::Conflict);
    Ok(())
}

#[test]
fn composed_text_replaces_the_managed_block() -> TestResult {
    let profile = Profile {
        claude_md: Some("profile text\n".to_owned()),
        context_files: vec![file("a.md", "ctx\n")],
        ..Profile::default()
    };
    let composed = compose(
        None,
        PlatformLayer::On,
        "layered text\n",
        None,
        JOB_CTX_DIR,
        &[],
    )?;
    let target = TargetSnapshot::default();
    let plan = plan_with(
        &profile,
        &target,
        &Owned::default(),
        Trust::Untrusted,
        Some(&composed),
    )?;
    let after = plan.apply_to(&target);
    assert_eq!(
        text_of(&after, "CLAUDE.md")?,
        format!("{BLOCK_BEGIN}\nlayered text\n{BLOCK_END}\n")
    );
    assert_eq!(text_of(&after, "fleet-ctx/a.md")?, "ctx\n");
    let without = plan_with(&profile, &target, &Owned::default(), Trust::Untrusted, None)?;
    assert_eq!(
        text_of(&without.apply_to(&target), "CLAUDE.md")?,
        format!("profile text\n\n{BLOCK_BEGIN}\n@fleet-ctx/a.md\n{BLOCK_END}\n")
    );
    Ok(())
}

#[test]
fn composed_text_with_a_marker_line_is_refused() -> TestResult {
    let composed = compose(None, PlatformLayer::On, BLOCK_END, None, JOB_CTX_DIR, &[])?;
    assert_eq!(
        plan_with(
            &Profile::default(),
            &TargetSnapshot::default(),
            &Owned::default(),
            Trust::Trusted,
            Some(&composed),
        ),
        Err(PlanError::MarkerInText)
    );
    Ok(())
}

const HOSTILE_PATHS: [(&str, LocalPathRefusal); 14] = [
    ("../x", LocalPathRefusal::Traversal),
    ("a/../../x", LocalPathRefusal::Traversal),
    ("/etc/passwd", LocalPathRefusal::Absolute),
    ("C:\\x", LocalPathRefusal::Absolute),
    ("a\\b", LocalPathRefusal::Backslash),
    ("a//b", LocalPathRefusal::EmptyComponent),
    ("a/", LocalPathRefusal::EmptyComponent),
    ("./a", LocalPathRefusal::DotComponent),
    (".git/config", LocalPathRefusal::LeadingDot),
    ("a\u{2028}b", LocalPathRefusal::Hostile),
    ("a\rb", LocalPathRefusal::Hostile),
    ("CON", LocalPathRefusal::WindowsReserved),
    ("notes/a:b", LocalPathRefusal::StreamSeparator),
    ("a.", LocalPathRefusal::TrailingDotOrSpace),
];

fn refused(profile: &Profile) -> Result<PlanError, Box<dyn Error>> {
    match plan(profile, &TargetSnapshot::default(), Trust::Trusted) {
        Ok(_) => Err("plan accepted a hostile path".into()),
        Err(err) => Ok(err),
    }
}

#[test]
fn hostile_context_paths_are_refused() -> TestResult {
    for (path, refusal) in HOSTILE_PATHS {
        assert_eq!(
            refused(&ctx_profile(&[path]))?,
            PlanError::Path(refusal),
            "{path:?}"
        );
    }
    let long = "é".repeat(129);
    assert_eq!(
        refused(&ctx_profile(&[&long]))?,
        PlanError::Path(LocalPathRefusal::TooLong)
    );
    Ok(())
}

#[test]
fn hostile_skill_file_paths_are_refused() -> TestResult {
    for (path, refusal) in HOSTILE_PATHS {
        let profile = Profile {
            skills: vec![Skill {
                name: "lint".to_owned(),
                files: vec![file(path, "x\n")],
            }],
            ..Profile::default()
        };
        assert_eq!(refused(&profile)?, PlanError::Path(refusal), "{path:?}");
    }
    Ok(())
}

#[test]
fn hostile_skill_names_are_refused() -> TestResult {
    let rows = [
        ("../x", LocalPathRefusal::SkillName),
        ("a/b", LocalPathRefusal::SkillName),
        (".x", LocalPathRefusal::SkillName),
        ("", LocalPathRefusal::SkillName),
        ("a b", LocalPathRefusal::SkillName),
        ("CON", LocalPathRefusal::WindowsReserved),
    ];
    let long = "a".repeat(65);
    for (name, refusal) in rows
        .into_iter()
        .chain([(long.as_str(), LocalPathRefusal::SkillName)])
    {
        let profile = Profile {
            skills: vec![Skill {
                name: name.to_owned(),
                files: vec![file("SKILL.md", "x\n")],
            }],
            ..Profile::default()
        };
        assert_eq!(refused(&profile)?, PlanError::Path(refusal), "{name:?}");
    }
    Ok(())
}

#[test]
fn composed_paths_that_collide_are_refused() -> TestResult {
    let case = Profile {
        skills: ["Review", "review"]
            .into_iter()
            .map(|name| Skill {
                name: name.to_owned(),
                files: vec![file("SKILL.md", "x\n")],
            })
            .collect(),
        ..Profile::default()
    };
    assert_eq!(
        refused(&case)?,
        PlanError::Path(LocalPathRefusal::CaseCollision)
    );
    let nfc = ctx_profile(&["caf\u{e9}.md", "cafe\u{301}.md"]);
    assert_eq!(
        refused(&nfc)?,
        PlanError::Path(LocalPathRefusal::NormalizationCollision)
    );
    let fold = ctx_profile(&["Notes.md", "notes.md"]);
    assert_eq!(
        refused(&fold)?,
        PlanError::Path(LocalPathRefusal::CaseCollision)
    );
    Ok(())
}

#[test]
fn skill_files_that_fold_onto_one_file_are_refused() -> TestResult {
    let profile = Profile {
        skills: vec![Skill {
            name: "fmt".to_owned(),
            files: vec![file("Notes.md", "1\n"), file("notes.md", "2\n")],
        }],
        ..Profile::default()
    };
    assert_eq!(
        refused(&profile)?,
        PlanError::Path(LocalPathRefusal::CaseCollision)
    );
    Ok(())
}

#[test]
fn job_bundle_refuses_a_legacy_subagent_on_an_inline_subagent_file() -> TestResult {
    let profile = Profile {
        subagents: vec![Subagent::new("planner", "plan things\n")?],
        ..Profile::default()
    };
    let legacy = vec![CatalogItem::new(
        CatalogKind::Subagent,
        "a1",
        "planner",
        "body",
    )?];
    assert_eq!(
        job(
            &profile,
            RunnerKind::Claude,
            Some(&empty_composed()),
            &legacy
        ),
        Err(PlanError::Path(LocalPathRefusal::Duplicate))
    );
    Ok(())
}

#[test]
fn a_composed_path_over_the_byte_cap_is_refused() -> TestResult {
    let path = ["a", "b", "c", "d"].map(|c| c.repeat(61)).join("/");
    assert_eq!(path.len(), 247);
    assert_eq!(
        refused(&ctx_profile(&[&path]))?,
        PlanError::Path(LocalPathRefusal::TooLong)
    );
    Ok(())
}

#[test]
fn capture_refuses_a_malformed_managed_block() {
    for text in [
        format!("x\n{BLOCK_BEGIN}\n@fleet-ctx/a.md\n"),
        format!("x\n{BLOCK_END}\n"),
        format!("{BLOCK_BEGIN}\n{BLOCK_END}\n{BLOCK_BEGIN}\n{BLOCK_END}\n"),
    ] {
        assert_eq!(
            capture(TargetKind::User, &snapshot(&[("CLAUDE.md", &text)], None)),
            Err(CaptureError::ManagedBlock)
        );
    }
}

const OUTSIDE_IMPORTS: [&str; 9] = [
    "@~/.ssh/id_ed25519\n",
    "see @~/.ssh/id_ed25519 first\n",
    "@../x\n",
    "@/etc/passwd\n",
    "read @fleet-ctx\\..\\x now\n",
    "use `@~/.ssh/id_ed25519` here\n",
    "```\n@~/.ssh/id_ed25519\n```\n",
    "\t@/etc/passwd\n",
    "(@~/x)\n",
];

const INSIDE_IMPORTS: [&str; 3] = [
    "@fleet-ctx/notes.md\n",
    "see @fleet-ctx/notes.md for more\n",
    "mail a@b.com or first.last@example.com\n",
];

fn import_verdict(profile: &Profile, composed: Option<&Composed>) -> Result<(), PlanError> {
    plan_with(
        profile,
        &TargetSnapshot::default(),
        &Owned::default(),
        Trust::Untrusted,
        composed,
    )
    .map(|_| ())
}

#[test]
fn any_import_token_in_claude_md_outside_the_target_needs_trust() -> TestResult {
    for text in OUTSIDE_IMPORTS {
        let profile = Profile {
            claude_md: Some(format!("intro\n{text}")),
            ..Profile::default()
        };
        assert_eq!(
            import_verdict(&profile, None),
            Err(PlanError::ImportNeedsTrust),
            "{text:?}"
        );
        plan(&profile, &TargetSnapshot::default(), Trust::Trusted)?;
    }
    for text in INSIDE_IMPORTS {
        let profile = Profile {
            claude_md: Some(text.to_owned()),
            ..Profile::default()
        };
        import_verdict(&profile, None)?;
    }
    Ok(())
}

#[test]
fn an_outside_import_in_a_context_file_needs_trust() -> TestResult {
    for text in OUTSIDE_IMPORTS {
        let profile = Profile {
            context_files: vec![file("a.md", text)],
            ..Profile::default()
        };
        assert_eq!(
            import_verdict(&profile, None),
            Err(PlanError::ImportNeedsTrust),
            "{text:?}"
        );
        plan(&profile, &TargetSnapshot::default(), Trust::Trusted)?;
    }
    for text in INSIDE_IMPORTS {
        import_verdict(&ctx_profile_text("a.md", text), None)?;
    }
    Ok(())
}

fn ctx_profile_text(path: &str, text: &str) -> Profile {
    Profile {
        context_files: vec![file(path, text)],
        ..Profile::default()
    }
}

#[test]
fn an_outside_import_in_composed_text_needs_trust() -> TestResult {
    for text in OUTSIDE_IMPORTS {
        let composed = compose(None, PlatformLayer::On, text, None, JOB_CTX_DIR, &[])?;
        assert_eq!(
            import_verdict(&Profile::default(), Some(&composed)),
            Err(PlanError::ImportNeedsTrust),
            "{text:?}"
        );
    }
    for text in INSIDE_IMPORTS {
        let composed = compose(None, PlatformLayer::On, text, None, JOB_CTX_DIR, &[])?;
        import_verdict(&Profile::default(), Some(&composed))?;
    }
    Ok(())
}

fn first_prior(
    profile: &Profile,
    target: &TargetSnapshot,
    unit: &str,
) -> Result<Prior, Box<dyn Error>> {
    let plan = plan(profile, target, Trust::Untrusted)?;
    Ok(plan
        .writes
        .iter()
        .find(|w| w.unit == unit)
        .ok_or("no write")?
        .prior)
}

#[test]
fn a_case_variant_local_subagent_is_the_same_file() -> TestResult {
    let profile = Profile {
        subagents: vec![Subagent::new("review", "profile review\n")?],
        ..Profile::default()
    };
    let other = snapshot(&[("agents/Review.md", "local review\n")], None);
    let same = snapshot(&[("AGENTS/REVIEW.md", "profile review\n")], None);
    assert_eq!(
        first_prior(&profile, &other, "agents/review.md")?,
        Prior::Conflict
    );
    assert_eq!(
        first_prior(&profile, &same, "agents/review.md")?,
        Prior::Identical
    );
    let owned = Owned {
        files: BTreeSet::from(["agents/Review.md".to_owned()]),
        ..Owned::default()
    };
    let plan = plan_with(&profile, &other, &owned, Trust::Untrusted, None)?;
    assert_eq!(plan.writes.first().ok_or("no write")?.prior, Prior::Owned);
    assert_eq!(plan.removes, Vec::<String>::new());
    let after = plan.apply_to(&other);
    assert_eq!(
        after.files.keys().collect::<Vec<_>>(),
        vec!["agents/review.md"]
    );
    Ok(())
}

#[test]
fn a_case_or_normalisation_variant_context_file_is_the_same_file() -> TestResult {
    let profile = ctx_profile_text("caf\u{e9}.md", "ctx\n");
    let other = snapshot(&[("FLEET-CTX/Cafe\u{301}.md", "other\n")], None);
    let same = snapshot(&[("fleet-ctx/CAF\u{c9}.md", "ctx\n")], None);
    assert_eq!(
        first_prior(&profile, &other, "fleet-ctx/caf\u{e9}.md")?,
        Prior::Conflict
    );
    assert_eq!(
        first_prior(&profile, &same, "fleet-ctx/caf\u{e9}.md")?,
        Prior::Identical
    );
    Ok(())
}

#[test]
fn a_case_variant_skill_dir_is_the_same_unit() -> TestResult {
    let profile = Profile {
        skills: vec![Skill {
            name: "review".to_owned(),
            files: vec![file("SKILL.md", "same\n")],
        }],
        ..Profile::default()
    };
    let same = snapshot(&[("Skills/Review/skill.md", "same\n")], None);
    let other = snapshot(
        &[
            ("skills/Review/SKILL.md", "other\n"),
            ("skills/Review/extra.md", "x\n"),
            ("skills/reviewer/SKILL.md", "keep\n"),
        ],
        None,
    );
    assert_eq!(
        first_prior(&profile, &same, "skills/review")?,
        Prior::Identical
    );
    assert_eq!(
        first_prior(&profile, &other, "skills/review")?,
        Prior::BaselineFirst
    );
    let owned = Owned {
        skill_dirs: BTreeSet::from(["skills/REVIEW".to_owned()]),
        ..Owned::default()
    };
    let kept = plan_with(&profile, &other, &owned, Trust::Untrusted, None)?;
    assert_eq!(kept.writes.first().ok_or("no write")?.prior, Prior::Owned);
    assert_eq!(kept.removes, Vec::<String>::new());
    let after = kept.apply_to(&other);
    assert_eq!(
        after.files.keys().collect::<Vec<_>>(),
        vec!["skills/review/SKILL.md", "skills/reviewer/SKILL.md"]
    );
    let dropped = plan_with(&Profile::default(), &other, &owned, Trust::Untrusted, None)?;
    assert_eq!(dropped.removes, vec!["skills/REVIEW".to_owned()]);
    assert_eq!(
        dropped.apply_to(&other).files.keys().collect::<Vec<_>>(),
        vec!["skills/reviewer/SKILL.md"]
    );
    Ok(())
}

#[test]
fn a_tampered_manifest_path_refuses_the_plan() -> TestResult {
    let target = snapshot(&[("x", "keep\n")], None);
    for (path, refusal) in [
        ("../x", LocalPathRefusal::Traversal),
        ("/etc/passwd", LocalPathRefusal::Absolute),
        ("CON", LocalPathRefusal::WindowsReserved),
    ] {
        for owned in [
            Owned {
                files: BTreeSet::from([path.to_owned()]),
                ..Owned::default()
            },
            Owned {
                skill_dirs: BTreeSet::from([path.to_owned()]),
                ..Owned::default()
            },
        ] {
            assert_eq!(
                plan_with(&Profile::default(), &target, &owned, Trust::Trusted, None),
                Err(PlanError::Path(refusal)),
                "{path:?}"
            );
        }
    }
    let valid = Owned {
        files: BTreeSet::from(["fleet-ctx/old.md".to_owned()]),
        ..Owned::default()
    };
    let plan = plan_with(&Profile::default(), &target, &valid, Trust::Trusted, None)?;
    assert_eq!(plan.removes, vec!["fleet-ctx/old.md".to_owned()]);
    Ok(())
}

fn job(
    profile: &Profile,
    runner: RunnerKind,
    composed: Option<&Composed>,
    legacy: &[CatalogItem],
) -> Result<Plan, PlanError> {
    apply_plan(&PlanInput {
        kind: TargetKind::JobBundle { runner },
        profile,
        target: &TargetSnapshot::default(),
        owned: &Owned::default(),
        trust: Trust::Trusted,
        composed,
        legacy,
    })
}

fn job_composed(profile: &Profile, legacy: &[CatalogItem]) -> Result<Composed, Box<dyn Error>> {
    let legacy_ctx: Vec<String> = legacy
        .iter()
        .filter(|i| i.kind() == CatalogKind::Context)
        .map(|i| format!("{}.md", i.name()))
        .collect();
    let context: Vec<(&str, &str)> = profile
        .context_files
        .iter()
        .map(|c| (c.path.as_str(), c.text.as_str()))
        .chain(
            legacy_ctx
                .iter()
                .zip(legacy.iter().filter(|i| i.kind() == CatalogKind::Context))
                .map(|(path, item)| (path.as_str(), item.body())),
        )
        .collect();
    Ok(compose(
        None,
        PlatformLayer::On,
        profile.claude_md.as_deref().unwrap_or(""),
        None,
        JOB_CTX_DIR,
        &context,
    )?)
}

fn written(plan: &Plan) -> BTreeMap<String, String> {
    plan.writes
        .iter()
        .flat_map(|w| w.files.iter())
        .map(|f| {
            (
                f.path.clone(),
                String::from_utf8_lossy(&f.bytes).into_owned(),
            )
        })
        .collect()
}

fn owned_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
        .collect()
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn golden_v1_full() -> Profile {
    Profile {
        claude_md: Some("be brief".to_owned()),
        context_files: vec![file("a/x.md", "X"), file("y.md", "Y")],
        prompt_prefix: Some("PRE ".to_owned()),
        prompt_template: Some("do: {prompt}!".to_owned()),
        skills: vec![Skill {
            name: "lint".to_owned(),
            files: vec![file("SKILL.md", "S"), file("ref/r.md", "R")],
        }],
        allow: strs(&["Read", "Bash(git push*)"]),
        deny: strs(&["Bash(rm *)"]),
        model: Some("opus".to_owned()),
        max_turns: Some(900),
        max_budget_usd: Some(250),
        settings: Some(Settings {
            permissions: Some(SettingsPermissions {
                allow: strs(&["Grep"]),
                deny: strs(&["WebFetch"]),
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

fn golden_legacy_effective() -> Result<Vec<CatalogItem>, Box<dyn Error>> {
    Ok(vec![
        CatalogItem::new(
            CatalogKind::Skill,
            "s1",
            "fmt",
            "---\nname: fmt\n---\nformat it",
        )?,
        CatalogItem::new(
            CatalogKind::Subagent,
            "a1",
            "review",
            "---\nname: review\n---\nrev",
        )?,
        CatalogItem::new(CatalogKind::Context, "c1", "rules", "CTX")?,
        CatalogItem::new(CatalogKind::Tool, "t1", "jq", "1.7.1")?,
    ])
}

#[test]
fn job_bundle_matches_the_c1_golden_v1_layout() -> TestResult {
    let profile = golden_v1_full();
    let composed = job_composed(&profile, &[])?;
    let plan = job(&profile, RunnerKind::Claude, Some(&composed), &[])?;
    assert_eq!(
        written(&plan),
        owned_map(&[
            (
                "CLAUDE.md",
                "be brief\n@.claude/ctx/a/x.md\n@.claude/ctx/y.md\n"
            ),
            (".claude/ctx/a/x.md", "X"),
            (".claude/ctx/y.md", "Y"),
            ("skills/lint/SKILL.md", "S"),
            ("skills/lint/ref/r.md", "R"),
        ])
    );
    assert_eq!(plan.settings, None);
    assert_eq!(plan.withheld_allow, Vec::<String>::new());
    assert_eq!(
        plan.permissions,
        Some(PermissionIntent {
            allow: strs(&["Read", "Bash(git push*)", "Grep"]),
            deny: strs(&["Bash(rm *)", "WebFetch"]),
        })
    );
    Ok(())
}

#[test]
fn job_bundle_lays_legacy_snapshot_items_at_the_c1_golden_v3_paths() -> TestResult {
    let profile = golden_v1_full();
    let legacy = golden_legacy_effective()?;
    let composed = job_composed(&profile, &legacy)?;
    let plan = job(&profile, RunnerKind::Claude, Some(&composed), &legacy)?;
    assert_eq!(
        written(&plan),
        owned_map(&[
            (
                "CLAUDE.md",
                "be brief\n@.claude/ctx/a/x.md\n@.claude/ctx/y.md\n@.claude/ctx/rules.md\n"
            ),
            (".claude/ctx/a/x.md", "X"),
            (".claude/ctx/y.md", "Y"),
            (".claude/ctx/rules.md", "CTX"),
            ("skills/lint/SKILL.md", "S"),
            ("skills/lint/ref/r.md", "R"),
            ("skills/fmt/SKILL.md", "---\nname: fmt\n---\nformat it"),
            ("agents/review.md", "---\nname: review\n---\nrev"),
        ])
    );
    Ok(())
}

#[test]
fn job_bundle_writes_inline_subagents_at_agents_name_md() -> TestResult {
    let profile = Profile {
        subagents: vec![Subagent::new("planner", "plan things\n")?],
        ..Profile::default()
    };
    let composed = job_composed(&profile, &[])?;
    let plan = job(&profile, RunnerKind::Claude, Some(&composed), &[])?;
    assert_eq!(
        written(&plan),
        owned_map(&[("CLAUDE.md", ""), ("agents/planner.md", "plan things\n")])
    );
    Ok(())
}

#[test]
fn job_bundle_writes_agents_md_for_runners_other_than_claude() -> TestResult {
    let profile = golden_v1_full();
    let composed = job_composed(&profile, &[])?;
    for runner in [RunnerKind::Codex, RunnerKind::Kimi] {
        let files = written(&job(&profile, runner, Some(&composed), &[])?);
        assert_eq!(files.get("AGENTS.md"), Some(&composed.agents_md));
        assert_eq!(files.get("CLAUDE.md"), Some(&composed.claude_md));
    }
    let claude = written(&job(&profile, RunnerKind::Claude, Some(&composed), &[])?);
    assert_eq!(claude.get("AGENTS.md"), None);
    Ok(())
}

#[test]
fn job_bundle_without_composed_text_is_refused() {
    assert_eq!(
        job(&golden_v1_full(), RunnerKind::Claude, None, &[]),
        Err(PlanError::KindMismatch)
    );
}

#[test]
fn job_bundle_with_a_prior_manifest_is_refused() -> TestResult {
    let profile = Profile::default();
    let composed = job_composed(&profile, &[])?;
    let owned = Owned {
        files: BTreeSet::from(["agents/old.md".to_owned()]),
        ..Owned::default()
    };
    let got = apply_plan(&PlanInput {
        kind: TargetKind::JobBundle {
            runner: RunnerKind::Claude,
        },
        profile: &profile,
        target: &TargetSnapshot::default(),
        owned: &owned,
        trust: Trust::Trusted,
        composed: Some(&composed),
        legacy: &[],
    });
    assert_eq!(got, Err(PlanError::KindMismatch));
    Ok(())
}

#[test]
fn user_target_refuses_legacy_snapshot_items() -> TestResult {
    let legacy = golden_legacy_effective()?;
    let got = apply_plan(&PlanInput {
        kind: TargetKind::User,
        profile: &Profile::default(),
        target: &TargetSnapshot::default(),
        owned: &Owned::default(),
        trust: Trust::Trusted,
        composed: None,
        legacy: &legacy,
    });
    assert_eq!(got, Err(PlanError::KindMismatch));
    Ok(())
}

#[test]
fn job_bundle_fixed_prefix_skips_the_path_guard() -> TestResult {
    assert_eq!(
        LocalPath::new(".claude/ctx/a/x.md").err(),
        Some(LocalPathRefusal::LeadingDot)
    );
    let profile = Profile {
        context_files: vec![file("a/x.md", "X")],
        ..Profile::default()
    };
    let composed = job_composed(&profile, &[])?;
    let plan = job(&profile, RunnerKind::Claude, Some(&composed), &[])?;
    assert!(written(&plan).contains_key(".claude/ctx/a/x.md"));
    Ok(())
}

fn empty_composed() -> Composed {
    Composed {
        claude_md: String::new(),
        agents_md: String::new(),
    }
}

fn job_ctx(path: &str) -> Result<Plan, PlanError> {
    let profile = Profile {
        context_files: vec![file(path, "t")],
        ..Profile::default()
    };
    let composed = Composed {
        claude_md: format!("@.claude/ctx/{path}\n"),
        agents_md: String::new(),
    };
    job(&profile, RunnerKind::Claude, Some(&composed), &[])
}

fn job_skill(name: &str, path: &str) -> Result<Plan, PlanError> {
    let profile = Profile {
        skills: vec![Skill {
            name: name.to_owned(),
            files: vec![file(path, "t")],
        }],
        ..Profile::default()
    };
    let composed = empty_composed();
    job(&profile, RunnerKind::Claude, Some(&composed), &[])
}

#[test]
fn job_bundle_hostile_profile_segments_are_refused_by_the_path_guard() {
    let long = "a".repeat(5000);
    let table: &[(&str, &str, LocalPathRefusal)] = &[
        ("ctx empty", "", LocalPathRefusal::Empty),
        ("ctx over-long", &long, LocalPathRefusal::TooLong),
        ("ctx absolute", "/etc/x.md", LocalPathRefusal::Absolute),
        ("ctx drive", "C:/x.md", LocalPathRefusal::Absolute),
        ("ctx backslash", "a\\x.md", LocalPathRefusal::Backslash),
        ("ctx traversal", "../x.md", LocalPathRefusal::Traversal),
        ("ctx dot", "a/./x.md", LocalPathRefusal::DotComponent),
        (
            "ctx empty label",
            "a//x.md",
            LocalPathRefusal::EmptyComponent,
        ),
        (
            "ctx dot-leading",
            ".github/x.md",
            LocalPathRefusal::LeadingDot,
        ),
        ("ctx CR", "a\rx.md", LocalPathRefusal::Hostile),
        ("ctx CRLF", "a\r\nx.md", LocalPathRefusal::Hostile),
        ("ctx NEL", "a\u{85}x.md", LocalPathRefusal::Hostile),
        ("ctx U+2028", "a\u{2028}x.md", LocalPathRefusal::Hostile),
        (
            "ctx drive-like stream",
            "a:b.md",
            LocalPathRefusal::Absolute,
        ),
        ("ctx stream", "ab:c.md", LocalPathRefusal::StreamSeparator),
        (
            "ctx trailing dot",
            "x.",
            LocalPathRefusal::TrailingDotOrSpace,
        ),
        (
            "ctx trailing space",
            "x.md ",
            LocalPathRefusal::TrailingDotOrSpace,
        ),
        ("ctx reserved", "CON", LocalPathRefusal::WindowsReserved),
        (
            "ctx reserved ext",
            "nul.md",
            LocalPathRefusal::WindowsReserved,
        ),
    ];
    for (row, path, want) in table {
        assert_eq!(job_ctx(path), Err(PlanError::Path(*want)), "{row}");
    }
    let skills: &[(&str, &str, &str, LocalPathRefusal)] = &[
        (
            "skill name traversal",
            "..",
            "SKILL.md",
            LocalPathRefusal::SkillName,
        ),
        (
            "skill name slash",
            "a/b",
            "SKILL.md",
            LocalPathRefusal::SkillName,
        ),
        (
            "skill name dot",
            ".hidden",
            "SKILL.md",
            LocalPathRefusal::SkillName,
        ),
        (
            "skill file traversal",
            "lint",
            "../x.md",
            LocalPathRefusal::Traversal,
        ),
        (
            "skill file dot",
            "lint",
            ".env",
            LocalPathRefusal::LeadingDot,
        ),
        (
            "skill file backslash",
            "lint",
            "a\\b.md",
            LocalPathRefusal::Backslash,
        ),
    ];
    for (row, name, path, want) in skills {
        assert_eq!(job_skill(name, path), Err(PlanError::Path(*want)), "{row}");
    }
}

#[test]
fn job_bundle_refuses_profile_paths_that_fold_onto_one_file() {
    let profile = Profile {
        context_files: vec![file("A.md", "1"), file("a.md", "2")],
        ..Profile::default()
    };
    let composed = Composed {
        claude_md: "@.claude/ctx/A.md\n@.claude/ctx/a.md\n".to_owned(),
        agents_md: String::new(),
    };
    assert_eq!(
        job(&profile, RunnerKind::Claude, Some(&composed), &[]),
        Err(PlanError::Path(LocalPathRefusal::CaseCollision))
    );
    let nfc = Profile {
        context_files: vec![file("caf\u{e9}.md", "1"), file("cafe\u{301}.md", "2")],
        ..Profile::default()
    };
    let composed = Composed {
        claude_md: "@.claude/ctx/caf\u{e9}.md\n@.claude/ctx/cafe\u{301}.md\n".to_owned(),
        agents_md: String::new(),
    };
    assert_eq!(
        job(&nfc, RunnerKind::Claude, Some(&composed), &[]),
        Err(PlanError::Path(LocalPathRefusal::NormalizationCollision))
    );
}

#[test]
fn job_bundle_refuses_a_legacy_skill_on_an_inline_skill_directory() -> TestResult {
    let profile = Profile {
        skills: vec![Skill {
            name: "Fmt".to_owned(),
            files: vec![file("ref.md", "r")],
        }],
        ..Profile::default()
    };
    let legacy = vec![CatalogItem::new(CatalogKind::Skill, "s1", "fmt", "body")?];
    assert_eq!(
        job(
            &profile,
            RunnerKind::Claude,
            Some(&empty_composed()),
            &legacy
        ),
        Err(PlanError::Path(LocalPathRefusal::CaseCollision))
    );
    Ok(())
}

#[test]
fn job_bundle_keeps_marker_lines_in_composed_text() -> TestResult {
    let profile = Profile {
        claude_md: Some(format!("{BLOCK_BEGIN}\nx\n{BLOCK_END}\n")),
        ..Profile::default()
    };
    let composed = job_composed(&profile, &[])?;
    let plan = job(&profile, RunnerKind::Claude, Some(&composed), &[])?;
    assert_eq!(written(&plan).get("CLAUDE.md"), Some(&composed.claude_md));
    Ok(())
}

#[test]
fn capture_refuses_a_job_bundle_target() {
    assert_eq!(
        capture(
            TargetKind::JobBundle {
                runner: RunnerKind::Claude
            },
            &TargetSnapshot::default()
        ),
        Err(CaptureError::KindMismatch)
    );
}

fn block_owned() -> Owned {
    Owned {
        files: BTreeSet::from(["fleet-ctx/a.md".to_owned()]),
        claude_md: Some(ClaudeMdOwnership::Block),
        ..Owned::default()
    }
}

#[test]
fn switching_from_block_to_whole_with_user_text_is_a_conflict() -> TestResult {
    let text = format!("user text\n{BLOCK_BEGIN}\n@fleet-ctx/a.md\n{BLOCK_END}\nbelow\n");
    let target = snapshot(&[("CLAUDE.md", text.as_str())], None);
    let profile = Profile {
        claude_md: Some("profile text\n".to_owned()),
        ..ctx_profile(&["a.md"])
    };
    let plan = plan_with(&profile, &target, &block_owned(), Trust::Untrusted, None)?;
    let write = plan.writes.first().ok_or("no write")?;
    assert_eq!(write.unit, "CLAUDE.md");
    assert_eq!(write.prior, Prior::Conflict);
    Ok(())
}

#[test]
fn switching_from_block_to_whole_without_user_text_stays_owned() -> TestResult {
    let text = format!("{BLOCK_BEGIN}\n@fleet-ctx/a.md\n{BLOCK_END}\n");
    let target = snapshot(&[("CLAUDE.md", text.as_str())], None);
    let profile = Profile {
        claude_md: Some("profile text\n".to_owned()),
        ..ctx_profile(&["a.md"])
    };
    let plan = plan_with(&profile, &target, &block_owned(), Trust::Untrusted, None)?;
    let write = plan.writes.first().ok_or("no write")?;
    assert_eq!(write.prior, Prior::Owned);
    assert_eq!(plan.owned.claude_md, Some(ClaudeMdOwnership::Whole));
    Ok(())
}

#[test]
fn removing_the_block_keeps_the_line_break_between_user_lines() -> TestResult {
    let text = format!("A\n{BLOCK_BEGIN}\n@fleet-ctx/a.md\n{BLOCK_END}\nB");
    let target = snapshot(
        &[("CLAUDE.md", text.as_str()), ("fleet-ctx/a.md", "ctx\n")],
        None,
    );
    let plan = plan_with(
        &Profile::default(),
        &target,
        &block_owned(),
        Trust::Untrusted,
        None,
    )?;
    assert_eq!(text_of(&plan.apply_to(&target), "CLAUDE.md")?, "A\nB");
    Ok(())
}

#[test]
fn capture_keeps_the_line_break_between_user_lines_around_the_block() -> TestResult {
    let text = format!("A\n{BLOCK_BEGIN}\n@fleet-ctx/a.md\n{BLOCK_END}\nB\n");
    let captured = capture_user(&snapshot(&[("CLAUDE.md", text.as_str())], None))?;
    assert_eq!(captured.profile.claude_md.as_deref(), Some("A\nB\n"));
    Ok(())
}

#[test]
fn an_import_token_with_trailing_punctuation_stays_inside_the_target() {
    for text in [
        "ask @alice.\n",
        "ask @alice, then @bob.\n",
        "ping @alice!\n",
        "(see @fleet-ctx/notes.md).\n",
        "ask @alice?\n",
    ] {
        let profile = Profile {
            claude_md: Some(text.to_owned()),
            ..Profile::default()
        };
        assert_eq!(import_verdict(&profile, None), Ok(()), "{text:?}");
    }
    for text in ["@~/x.\n", "@../x,\n", "@/etc/passwd.\n", "@.\n"] {
        let profile = Profile {
            claude_md: Some(text.to_owned()),
            ..Profile::default()
        };
        assert_eq!(
            import_verdict(&profile, None),
            Err(PlanError::ImportNeedsTrust),
            "{text:?}"
        );
    }
}

fn claude_md_inputs() -> Vec<(String, ClaudeMd)> {
    let befores = ["", "A\n", "A\n\n", "# T\n\nbody\n"];
    let bodies = [None, Some(""), Some("@fleet-ctx/a.md\n"), Some("l1\nl2\n")];
    let afters = ["", "B", "B\n", "\nB\n"];
    let mut out = Vec::new();
    for newline in [Newline::Lf, Newline::CrLf] {
        let eol = |t: &str| t.replace('\n', newline.as_str());
        for before in befores.iter().chain(&["no newline"]) {
            for body in bodies {
                for after in afters {
                    if body.is_none() && !after.is_empty() {
                        continue;
                    }
                    let text = body.map_or_else(
                        || eol(before),
                        |body| {
                            format!(
                                "{}{BLOCK_BEGIN}{n}{}{BLOCK_END}{n}{}",
                                eol(before),
                                eol(body),
                                eol(after),
                                n = newline.as_str()
                            )
                        },
                    );
                    if body.is_some() && *before == "no newline" {
                        continue;
                    }
                    let first = text.find('\n').map(|at| text[..at].ends_with('\r'));
                    let expected = ClaudeMd {
                        before: eol(before),
                        block: body.map(eol),
                        after: eol(after),
                        newline: match (body, first) {
                            (Some(_), _) | (None, Some(_)) => newline,
                            (None, None) => Newline::Lf,
                        },
                    };
                    out.push((text, expected));
                }
            }
        }
    }
    out
}

#[test]
fn claude_md_render_of_parse_is_the_input() -> TestResult {
    let inputs = claude_md_inputs();
    assert!(inputs.len() > 50);
    assert!(
        inputs
            .iter()
            .any(|(t, d)| t.contains("\r\n") && d.block.is_some())
    );
    assert!(inputs.iter().any(|(_, d)| d.block.is_none()));
    for (text, expected) in inputs {
        let parsed = ClaudeMd::parse(&text).map_err(|e| format!("{text:?}: {e}"))?;
        assert_eq!(parsed, expected, "{text:?}");
        assert_eq!(parsed.render(), text, "{text:?}");
    }
    Ok(())
}

#[test]
fn claude_md_parse_refuses_a_malformed_block() {
    for text in [
        format!("x\n{BLOCK_BEGIN}\n@fleet-ctx/a.md\n"),
        format!("x\n{BLOCK_END}\n"),
        format!("{BLOCK_END}\n{BLOCK_BEGIN}\n"),
        format!("{BLOCK_BEGIN}\n{BLOCK_END}\n{BLOCK_BEGIN}\n{BLOCK_END}\n"),
    ] {
        assert!(ClaudeMd::parse(&text).is_err(), "{text:?}");
    }
}

#[test]
fn removing_a_crlf_block_keeps_the_line_break_between_user_lines() -> TestResult {
    let text = format!("A\r\n{BLOCK_BEGIN}\r\n@fleet-ctx/a.md\r\n{BLOCK_END}\r\nB");
    let doc = ClaudeMd::parse(&text)?;
    assert_eq!(doc.newline, Newline::CrLf);
    assert_eq!(doc.with_block(None).render(), "A\r\nB");
    Ok(())
}

#[test]
fn adding_a_block_separates_it_from_user_text_with_one_line_ending() -> TestResult {
    for (user, expected) in [
        ("", format!("{BLOCK_BEGIN}\nx\n{BLOCK_END}\n")),
        ("u", format!("u\n{BLOCK_BEGIN}\nx\n{BLOCK_END}\n")),
        ("u\n", format!("u\n\n{BLOCK_BEGIN}\nx\n{BLOCK_END}\n")),
        (
            "u\r\n",
            format!("u\r\n\r\n{BLOCK_BEGIN}\r\nx\n{BLOCK_END}\r\n"),
        ),
    ] {
        let doc = ClaudeMd::parse(user)?.with_block(Some("x\n".to_owned()));
        assert_eq!(doc.render(), expected, "{user:?}");
        assert_eq!(doc.outside(), user, "{user:?}");
    }
    Ok(())
}

#[test]
fn switching_from_block_to_whole_with_the_same_bytes_is_identical() -> TestResult {
    let text = format!("profile text\n\n{BLOCK_BEGIN}\n@fleet-ctx/a.md\n{BLOCK_END}\n");
    let target = snapshot(&[("CLAUDE.md", text.as_str())], None);
    let profile = Profile {
        claude_md: Some("profile text\n".to_owned()),
        ..ctx_profile(&["a.md"])
    };
    let plan = plan_with(&profile, &target, &block_owned(), Trust::Untrusted, None)?;
    let write = plan.writes.first().ok_or("no write")?;
    assert_eq!(write.prior, Prior::Identical);
    Ok(())
}

#[test]
fn outside_drops_only_the_separator_line_ending() -> TestResult {
    for (text, expected) in [
        (
            format!("above\n\n{BLOCK_BEGIN}\nx\n{BLOCK_END}\nbelow\n"),
            "above\nbelow\n",
        ),
        (format!("A\n{BLOCK_BEGIN}\nx\n{BLOCK_END}\nB\n"), "A\nB\n"),
        (format!("A\n{BLOCK_BEGIN}\nx\n{BLOCK_END}\n"), "A"),
        (format!("{BLOCK_BEGIN}\nx\n{BLOCK_END}\nB\n"), "B\n"),
    ] {
        assert_eq!(ClaudeMd::parse(&text)?.outside(), expected, "{text:?}");
    }
    Ok(())
}

#[test]
fn an_unowned_claude_md_with_a_malformed_block_is_a_conflict_for_whole_text() -> TestResult {
    let text = format!("user\n{BLOCK_BEGIN}\n");
    let target = snapshot(&[("CLAUDE.md", text.as_str())], None);
    let profile = Profile {
        claude_md: Some("profile text\n".to_owned()),
        ..Profile::default()
    };
    let plan = plan(&profile, &target, Trust::Untrusted)?;
    let write = plan.writes.first().ok_or("no write")?;
    assert_eq!(write.prior, Prior::Conflict);
    Ok(())
}

#[test]
fn claude_md_newline_follows_the_opening_marker_line() -> TestResult {
    let text = format!("a\n{BLOCK_BEGIN}\r\nx\r\n{BLOCK_END}\r\n");
    let doc = ClaudeMd::parse(&text)?;
    assert_eq!(doc.newline, Newline::CrLf);
    assert_eq!(doc.render(), text);
    Ok(())
}

#[test]
fn claude_md_render_puts_the_opening_marker_on_its_own_line() {
    let doc = ClaudeMd {
        before: "u".to_owned(),
        block: Some("x".to_owned()),
        after: String::new(),
        newline: Newline::Lf,
    };
    assert_eq!(doc.render(), format!("u\n{BLOCK_BEGIN}\nx\n{BLOCK_END}\n"));
}

#[test]
fn agents_md_over_the_instruction_cap_is_refused_only_where_written() -> Result<(), PlanError> {
    let at_cap = Composed {
        claude_md: "P\n".to_owned(),
        agents_md: "a".repeat(fleet_core::layer::MAX_INSTRUCTION_BYTES),
    };
    let over = Composed {
        agents_md: "a".repeat(fleet_core::layer::MAX_INSTRUCTION_BYTES + 1),
        ..at_cap.clone()
    };
    let profile = Profile::default();
    job(&profile, RunnerKind::Codex, Some(&at_cap), &[])?;
    job(&profile, RunnerKind::Claude, Some(&over), &[])?;
    assert_eq!(
        job(&profile, RunnerKind::Codex, Some(&over), &[]),
        Err(PlanError::ComposedTooLarge)
    );
    Ok(())
}

fn grants_in_skill(text: &str) -> BTreeSet<FrontmatterGrant> {
    frontmatter_grants(&Profile {
        skills: vec![Skill {
            name: "lint".to_owned(),
            files: vec![file("SKILL.md", text)],
        }],
        ..Profile::default()
    })
}

fn grants_in_agent(text: &str) -> Result<BTreeSet<FrontmatterGrant>, Box<dyn Error>> {
    Ok(frontmatter_grants(&Profile {
        subagents: vec![Subagent::new("planner", text)?],
        ..Profile::default()
    }))
}

/// Hostile frontmatter rows: name, skill text, expected grants.
const HOSTILE_FRONTMATTER: &[(&str, &str, &[FrontmatterGrant])] = &[
    (
        "plain allowed-tools",
        "---\nallowed-tools: Bash\n---\nbody\n",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "plain permissionMode",
        "---\npermissionMode: bypassPermissions\n---\n",
        &[FrontmatterGrant::PermissionMode],
    ),
    (
        "plain hooks",
        "---\nhooks:\n  Stop: []\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "title case",
        "---\nAllowed-Tools: Bash\n---\n",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "underscore",
        "---\nallowed_tools: Bash\n---\n",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "upper",
        "---\nPERMISSIONMODE: x\n---\n",
        &[FrontmatterGrant::PermissionMode],
    ),
    (
        "double quoted",
        "---\n\"allowed-tools\": Bash\n---\n",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "single quoted",
        "---\n'hooks': {}\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "inner space",
        "---\nallowed tools: Bash\n---\n",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "space before colon",
        "---\nhooks  : {}\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "leading indent",
        "---\n   permissionMode: x\n---\n",
        &[FrontmatterGrant::PermissionMode],
    ),
    (
        "nested",
        "---\nmetadata:\n  hooks:\n    Stop: []\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "flow mapping",
        "---\nmeta: {a: 1, allowed-tools: Bash}\n---\n",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "complex key",
        "---\n? permissionMode\n: x\n---\n",
        &[FrontmatterGrant::PermissionMode],
    ),
    (
        "duplicate",
        "---\nhooks: {}\nhooks: {}\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "all three",
        "---\nallowed-tools: x\npermissionMode: y\nhooks: z\n---\n",
        &[
            FrontmatterGrant::AllowedTools,
            FrontmatterGrant::PermissionMode,
            FrontmatterGrant::Hooks,
        ],
    ),
    (
        "crlf",
        "---\r\nallowed-tools: Bash\r\n---\r\n",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "bare cr",
        "---\rallowed-tools: Bash\r---\r",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "nel",
        "---\u{85}hooks: x\u{85}---\u{85}",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "line separator",
        "---\u{2028}hooks: x\u{2028}---",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "bom",
        "\u{feff}---\nhooks: x\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "blank lines first",
        "\n\n---\nhooks: x\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "unclosed",
        "---\nname: a\nhooks: x\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "escaped key",
        "---\n\"allowed\\x2dtools\": Bash\n---\n",
        &[FrontmatterGrant::AllowedTools, FrontmatterGrant::Unreadable],
    ),
    (
        "block scalar fake close",
        "---\ndescription: |\n  ---\nhooks:\n  Stop: [x]\n---\nbody",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "quoted fake close with spaces",
        "---\ndescription: \"x\n --- \n y\"\nallowed-tools: Bash\n---\n",
        &[FrontmatterGrant::AllowedTools],
    ),
    (
        "quoted fake close with cr",
        "---\ndescription: \"x\r---\r\"\npermissionMode: bypassPermissions\n---\n",
        &[
            FrontmatterGrant::PermissionMode,
            FrontmatterGrant::Unreadable,
        ],
    ),
    (
        "tag on key",
        "---\n!!str hooks: x\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "anchor on key",
        "---\n&a hooks: x\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "merge key",
        "---\nbase: &x\n  hooks: y\nother:\n  <<: *x\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "tab separated key",
        "---\n\thooks:\tx\n---\n",
        &[FrontmatterGrant::Hooks, FrontmatterGrant::Unreadable],
    ),
    (
        "close with trailing spaces",
        "---\nname: a\n---  \nhooks: x\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "close with trailing tab",
        "---\nname: a\n---\t\nhooks: x\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "close after bare cr",
        "---\nname: a\r---\nhooks: x\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "indented close",
        "---\nname: a\n ---\nhooks: x\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "four dashes",
        "---\nname: a\n----\nhooks: x\n",
        &[FrontmatterGrant::Hooks, FrontmatterGrant::Unreadable],
    ),
    (
        "close with comment",
        "---\nname: a\n--- # end\nhooks: x\n",
        &[FrontmatterGrant::Hooks],
    ),
    ("close with cr", "---\nname: a\n---\r\nhooks: x\n", &[]),
    (
        "dots do not close",
        "---\nname: a\n...\nhooks: x\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "after close",
        "---\nname: a\n---\nallowed-tools: Bash\nhooks: x\n",
        &[],
    ),
    (
        "in body fence",
        "---\nname: a\n---\n```yaml\npermissionMode: x\n```\n",
        &[],
    ),
    ("fence first", "```\n---\nhooks: x\n---\n```\n", &[]),
    ("no frontmatter", "allowed-tools: Bash\n", &[]),
    (
        "value only",
        "---\ndescription: runs hooks and allowed-tools\n---\n",
        &[],
    ),
    ("cyrillic o", "---\nh\u{43e}\u{43e}ks: x\n---\n", &[]),
    (
        "alias key with anchor in value",
        "---\nx: &k hooks\n*k : {Stop: []}\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "verbatim tag with comma and colon",
        "---\n!<tag:yaml.org,2002:str> hooks: x\n---\n",
        &[FrontmatterGrant::Hooks],
    ),
    (
        "shorthand tag with colon",
        "---\n!e:x permissionMode: bypassPermissions\n---\n",
        &[FrontmatterGrant::PermissionMode],
    ),
    (
        "collection alias as key",
        "---\nx: &k {hooks: 1}\n? *k\n: y\n---\n",
        &[FrontmatterGrant::Hooks, FrontmatterGrant::Unreadable],
    ),
    ("alias bomb", ALIAS_BOMB, &[FrontmatterGrant::Unreadable]),
    (
        "crlf quoted fake close",
        "---\r\nname: \"a\r\n---\r\nhooks: x\"\r\n---\r\n",
        &[FrontmatterGrant::Unreadable],
    ),
    (
        "collection as key",
        "---\n? [hooks]\n: x\n---\n",
        &[FrontmatterGrant::Hooks, FrontmatterGrant::Unreadable],
    ),
];

const ALIAS_BOMB: &str = "---\na: &a [x, x, x, x, x, x, x, x, x]\nb: &b [*a, *a, *a, *a, *a, *a, *a, *a, *a]\nc: &c [*b, *b, *b, *b, *b, *b, *b, *b, *b]\nd: &d [*c, *c, *c, *c, *c, *c, *c, *c, *c]\ne: &e [*d, *d, *d, *d, *d, *d, *d, *d, *d]\nf: &f [*e, *e, *e, *e, *e, *e, *e, *e, *e]\ng: &g [*f, *f, *f, *f, *f, *f, *f, *f, *f]\nh: &h [*g, *g, *g, *g, *g, *g, *g, *g, *g]\ni: &i [*h, *h, *h, *h, *h, *h, *h, *h, *h]\n---\n";

#[test]
fn frontmatter_grants_alias_cap_boundary() {
    let aliases = |n: usize| {
        let refs = vec!["*a"; n].join(", ");
        format!("---\na: &a x\nb: [{refs}]\n---\n")
    };
    assert_eq!(grants_in_skill(&aliases(MAX_YAML_ALIASES)), BTreeSet::new());
    assert_eq!(
        grants_in_skill(&aliases(MAX_YAML_ALIASES + 1)),
        BTreeSet::from([FrontmatterGrant::Unreadable])
    );
}

#[test]
fn frontmatter_grants_depth_cap_boundary() {
    let nested = |n: usize| format!("---\na: {}{}\n---\n", "[".repeat(n), "]".repeat(n));
    assert_eq!(
        grants_in_skill(&nested(MAX_YAML_DEPTH - 1)),
        BTreeSet::new()
    );
    assert_eq!(
        grants_in_skill(&nested(MAX_YAML_DEPTH)),
        BTreeSet::from([FrontmatterGrant::Unreadable])
    );
}

#[test]
fn frontmatter_grants_hostile_table() {
    let failed: Vec<String> = HOSTILE_FRONTMATTER
        .iter()
        .filter_map(|(name, text, want)| {
            let want: BTreeSet<FrontmatterGrant> = want.iter().copied().collect();
            let got = grants_in_skill(text);
            (got != want).then(|| format!("{name}: got {got:?}, want {want:?}"))
        })
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

#[test]
fn frontmatter_grants_scan_every_skill_file_and_subagents() -> TestResult {
    let profile = Profile {
        skills: vec![Skill {
            name: "lint".to_owned(),
            files: vec![
                file("SKILL.md", "---\nname: lint\n---\n"),
                file("ref/x.md", "---\nhooks: x\n---\n"),
            ],
        }],
        ..Profile::default()
    };
    assert_eq!(
        frontmatter_grants(&profile),
        BTreeSet::from([FrontmatterGrant::Hooks])
    );
    assert_eq!(
        grants_in_agent("---\nname: planner\npermissionMode: acceptEdits\n---\nplan\n")?,
        BTreeSet::from([FrontmatterGrant::PermissionMode])
    );
    Ok(())
}

#[test]
fn frontmatter_grants_positive_control() -> TestResult {
    assert_eq!(
        grants_in_skill("---\nname: lint\ndescription: lint code\n---\nbody\n"),
        BTreeSet::new()
    );
    assert_eq!(
        grants_in_agent("---\nname: planner\ntools: Read\n---\nplan\n")?,
        BTreeSet::new()
    );
    assert_eq!(frontmatter_grants(&full_profile()?), BTreeSet::new());
    Ok(())
}
