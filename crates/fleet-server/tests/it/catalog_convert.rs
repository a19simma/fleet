//! The startup conversion of Catalog Selections into inline Profile versions (ADR-0078),
//! against a real Postgres in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_core::tools::ToolSpec;
use fleet_core::{ContextFile, Profile, PromptText, Selection, Skill, Subagent};
use fleet_server::catalog_convert::{LOCK_CONVERSION, Mode, Outcome, Report, SkipReason, convert};
use fleet_server::store::Store;
use sqlx::PgPool;

async fn apply(pool: &PgPool) -> Report {
    convert(pool, Mode::Apply).await.unwrap().unwrap()
}

async fn setup(pool: &PgPool) {
    Store::new(pool.clone()).migrate().await.unwrap();
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn grant_tools(pool: &PgPool, user: i64) {
    sqlx::query(
        "INSERT INTO user_capabilities (user_id, capability, granted_by) \
         VALUES ($1, 'profile:tools', $1)",
    )
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

async fn item(pool: &PgPool, id: &str, kind: &str, name: &str, body: &str, enabled: bool) {
    sqlx::query(
        "INSERT INTO catalog_items (id, kind, name, content, digest, admin_enabled) \
         VALUES ($1, $2, $3, $4, decode(repeat('00', 32), 'hex'), $5)",
    )
    .bind(id)
    .bind(kind)
    .bind(name)
    .bind(body)
    .bind(enabled)
    .execute(pool)
    .await
    .unwrap();
}

async fn store_raw(pool: &PgPool, owner: i64, name: &str, hash: &[u8], content: &[u8]) -> i64 {
    sqlx::query(
        "INSERT INTO profile_blob (hash, content, size) VALUES ($1, $2, $3) \
         ON CONFLICT (hash) DO NOTHING",
    )
    .bind(hash)
    .bind(content)
    .bind(i32::try_from(content.len()).unwrap())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO profile (owner_user_id, name, visibility) VALUES ($1, $2, 'private') \
         ON CONFLICT (owner_user_id, name) DO NOTHING",
    )
    .bind(owner)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    let id: i64 =
        sqlx::query_scalar("SELECT id FROM profile WHERE owner_user_id = $1 AND name = $2")
            .bind(owner)
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO profile_version (profile_id, version, hash) \
         SELECT $1, COALESCE(MAX(version), 0) + 1, $2 FROM profile_version WHERE profile_id = $1",
    )
    .bind(id)
    .bind(hash)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn stream(pool: &PgPool, owner: i64, name: &str, profile: &Profile) -> i64 {
    store_raw(
        pool,
        owner,
        name,
        profile.hash().as_bytes(),
        &profile.canonical_json(),
    )
    .await
}

async fn latest(pool: &PgPool, id: i64) -> (i32, Profile) {
    let (version, content): (i32, Vec<u8>) = sqlx::query_as(
        "SELECT v.version, b.content FROM profile p \
         JOIN profile_version v ON v.profile_id = p.id AND v.version = p.latest_version \
         JOIN profile_blob b ON b.hash = v.hash WHERE p.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    (version, Profile::from_stored_json(&content).unwrap())
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn marker(pool: &PgPool, id: i64) -> (String, Option<String>, i32, Option<i32>, i32) {
    sqlx::query_as(
        "SELECT outcome, reason, from_version, to_version, tools_dropped \
         FROM catalog_conversion WHERE profile_id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn outcome(report: &Report, id: i64) -> Outcome {
    report
        .profiles
        .iter()
        .find(|p| p.profile_id == id)
        .unwrap()
        .outcome
}

fn off(ids: &[&str]) -> Selection {
    let json: Vec<serde_json::Value> = ids
        .iter()
        .map(|id| serde_json::json!({ "item_id": id, "enabled": false }))
        .collect();
    Selection::from_json(serde_json::to_string(&json).unwrap().as_bytes()).unwrap()
}

fn skill(name: &str, text: &str) -> Skill {
    Skill {
        name: name.to_owned(),
        files: vec![ContextFile {
            path: "SKILL.md".to_owned(),
            text: text.to_owned(),
        }],
    }
}

fn names(profile: &Profile) -> Vec<String> {
    let mut out: Vec<String> = profile.skills.iter().map(|s| s.name.clone()).collect();
    out.extend(profile.context_files.iter().map(|c| c.path.clone()));
    out.extend(profile.subagents.iter().map(|s| s.name().to_owned()));
    out.extend(profile.tools.iter().map(|t| t.name().as_str().to_owned()));
    out
}

async fn seed_catalog(pool: &PgPool) {
    item(pool, "s-on", "skill", "review", "review body", true).await;
    item(pool, "c-on", "context", "rules", "rules body", true).await;
    item(pool, "a-on", "subagent", "helper", "helper body", true).await;
    item(pool, "t-on", "tool", "jq", "1.7.1", true).await;
    item(pool, "s-off", "skill", "optout", "optout body", true).await;
    item(pool, "s-dis", "skill", "disabled", "disabled body", false).await;
}

#[sqlx::test]
async fn v1_v2_and_v3_streams_get_one_inline_version(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    grant_tools(&pool, owner).await;
    let v1 = Profile {
        claude_md: Some("one".to_owned()),
        ..Profile::default()
    };
    let v2 = Profile {
        tools: vec![ToolSpec::new("node", "22.1.0").unwrap()],
        ..Profile::default()
    };
    let v3 = Profile {
        selection: off(&["s-off"]),
        authored_prompt: PromptText::new("hello").unwrap(),
        ..Profile::default()
    };
    let ids = [
        stream(&pool, owner, "one", &v1).await,
        stream(&pool, owner, "two", &v2).await,
        stream(&pool, owner, "three", &v3).await,
    ];
    let report = apply(&pool).await;
    assert_eq!(report.converted(), 3, "{report}");
    for id in ids {
        assert_eq!(outcome(&report, id), Outcome::Converted);
        let (version, profile) = latest(&pool, id).await;
        assert_eq!(version, 2);
        assert!(profile.selection.is_empty());
        assert!(profile.skills.contains(&skill("review", "review body")));
        assert_eq!(
            profile.context_files.last().unwrap(),
            &ContextFile {
                path: "rules.md".to_owned(),
                text: "rules body".to_owned()
            }
        );
        assert_eq!(
            profile.subagents,
            vec![Subagent::new("helper", "helper body").unwrap()]
        );
        assert!(
            profile
                .tools
                .contains(&ToolSpec::new("jq", "1.7.1").unwrap())
        );
        assert_eq!(
            marker(&pool, id).await,
            ("converted".to_owned(), None, 1, Some(2), 0)
        );
    }
    let (_, two) = latest(&pool, ids[1]).await;
    assert!(
        two.tools
            .contains(&ToolSpec::new("node", "22.1.0").unwrap())
    );
    let (_, three) = latest(&pool, ids[2]).await;
    assert_eq!(three.authored_prompt, PromptText::new("hello").unwrap());
}

#[sqlx::test]
async fn an_off_listed_item_is_not_copied(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(
        &pool,
        owner,
        "p",
        &Profile {
            selection: off(&["s-off"]),
            ..Profile::default()
        },
    )
    .await;
    apply(&pool).await;
    let (_, profile) = latest(&pool, id).await;
    assert!(names(&profile).contains(&"review".to_owned()));
    assert!(!names(&profile).contains(&"optout".to_owned()));
}

#[sqlx::test]
async fn an_admin_disabled_item_is_not_copied(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(&pool, owner, "p", &Profile::default()).await;
    apply(&pool).await;
    let (_, profile) = latest(&pool, id).await;
    assert!(names(&profile).contains(&"optout".to_owned()));
    assert!(!names(&profile).contains(&"disabled".to_owned()));
}

#[sqlx::test]
async fn a_tool_without_profile_tools_is_dropped_and_counted(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(&pool, owner, "p", &Profile::default()).await;
    let report = apply(&pool).await;
    assert_eq!(outcome(&report, id), Outcome::Converted);
    assert_eq!(report.tools_dropped(), 1);
    let (_, profile) = latest(&pool, id).await;
    assert_eq!(profile.tools, Vec::new());
    assert!(names(&profile).contains(&"review".to_owned()));
    assert_eq!(marker(&pool, id).await.4, 1);
    let run: (i32, i32, i32, i32) = sqlx::query_as(
        "SELECT converted, unchanged, skipped, tools_dropped FROM catalog_conversion_run",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(run, (1, 0, 0, 1));
}

#[sqlx::test]
async fn a_name_clash_with_an_inline_skill_is_skipped_and_reported(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(
        &pool,
        owner,
        "p",
        &Profile {
            skills: vec![skill("review", "my own")],
            ..Profile::default()
        },
    )
    .await;
    let report = apply(&pool).await;
    assert_eq!(
        outcome(&report, id),
        Outcome::Skipped(SkipReason::NameClash)
    );
    assert_eq!(report.skipped_for(SkipReason::NameClash), 1);
    assert!(
        report
            .to_string()
            .contains("profiles skipped for name_clash: 1")
    );
    assert!(!report.to_string().contains("review"));
    let (version, profile) = latest(&pool, id).await;
    assert_eq!(version, 1);
    assert_eq!(profile.skills, vec![skill("review", "my own")]);
    assert_eq!(
        marker(&pool, id).await,
        (
            "skipped".to_owned(),
            Some("name_clash".to_owned()),
            1,
            None,
            0
        )
    );
}

#[sqlx::test]
async fn a_result_the_path_guard_refuses_is_skipped(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(
        &pool,
        owner,
        "p",
        &Profile {
            context_files: vec![ContextFile {
                path: ".github/x.md".to_owned(),
                text: "x".to_owned(),
            }],
            ..Profile::default()
        },
    )
    .await;
    let report = apply(&pool).await;
    assert_eq!(
        outcome(&report, id),
        Outcome::Skipped(SkipReason::PathGuard)
    );
    assert_eq!(latest(&pool, id).await.0, 1);
}

#[sqlx::test]
async fn an_unreadable_latest_version_is_skipped_as_invalid(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = store_raw(&pool, owner, "p", &[7_u8; 32], b"not json").await;
    let report = apply(&pool).await;
    assert_eq!(outcome(&report, id), Outcome::Skipped(SkipReason::Invalid));
    assert_eq!(marker(&pool, id).await.1, Some("invalid".to_owned()));
}

#[sqlx::test]
async fn stored_tools_without_the_grant_are_dropped_and_the_rest_converted(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(
        &pool,
        owner,
        "p",
        &Profile {
            tools: vec![ToolSpec::new("node", "22.1.0").unwrap()],
            ..Profile::default()
        },
    )
    .await;
    let report = apply(&pool).await;
    assert_eq!(outcome(&report, id), Outcome::Converted);
    assert_eq!(report.tools_dropped(), 2);
    let (version, profile) = latest(&pool, id).await;
    assert_eq!(version, 2);
    assert_eq!(profile.tools, Vec::new());
    assert!(names(&profile).contains(&"review".to_owned()));
    assert_eq!(
        marker(&pool, id).await,
        ("converted".to_owned(), None, 1, Some(2), 2)
    );
}

#[sqlx::test]
async fn a_restart_after_the_run_leaves_a_new_selection_alone(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let first = apply(&pool).await;
    assert_eq!(first.profiles, Vec::new());
    let owner = user(&pool, "alice").await;
    let saved = Profile {
        selection: off(&["s-off"]),
        ..Profile::default()
    };
    let id = stream(&pool, owner, "late", &saved).await;
    assert_eq!(convert(&pool, Mode::Apply).await.unwrap(), None);
    assert_eq!(convert(&pool, Mode::DryRun).await.unwrap(), None);
    assert_eq!(latest(&pool, id).await, (1, saved));
    assert_eq!(
        count(&pool, "SELECT count(*) FROM catalog_conversion").await,
        0
    );
}

#[sqlx::test]
async fn a_corrupt_catalog_row_is_skipped_and_the_run_completes(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    item(&pool, "t-bad", "tool", "notatool", "1.0.0", true).await;
    let owner = user(&pool, "alice").await;
    let id = stream(&pool, owner, "p", &Profile::default()).await;
    let report = apply(&pool).await;
    assert_eq!(outcome(&report, id), Outcome::Converted);
    assert_eq!(report.catalog_rows_skipped, 1);
    assert!(report.to_string().contains("catalog rows skipped: 1\n"));
    let (_, profile) = latest(&pool, id).await;
    assert!(names(&profile).contains(&"review".to_owned()));
    assert!(names(&profile).contains(&"rules.md".to_owned()));
}

#[sqlx::test]
async fn a_profile_with_nothing_to_copy_keeps_its_version(pool: PgPool) {
    setup(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(&pool, owner, "p", &Profile::default()).await;
    let report = apply(&pool).await;
    assert_eq!(outcome(&report, id), Outcome::Unchanged);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM profile_version").await,
        1
    );
    assert_eq!(
        marker(&pool, id).await,
        ("unchanged".to_owned(), None, 1, None, 0)
    );
}

async fn totals(pool: &PgPool) -> [i64; 4] {
    [
        count(pool, "SELECT count(*) FROM profile_version").await,
        count(pool, "SELECT count(*) FROM profile_blob").await,
        count(pool, "SELECT count(*) FROM catalog_conversion").await,
        count(pool, "SELECT count(*) FROM catalog_conversion_run").await,
    ]
}

#[sqlx::test]
async fn a_second_run_writes_nothing(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(&pool, owner, "p", &Profile::default()).await;
    apply(&pool).await;
    let before = totals(&pool).await;
    assert_eq!(before, [2, 2, 1, 1]);
    assert_eq!(convert(&pool, Mode::Apply).await.unwrap(), None);
    assert_eq!(totals(&pool).await, before);
    assert_eq!(latest(&pool, id).await.0, 2);
}

#[sqlx::test]
async fn a_dry_run_reports_and_writes_nothing(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(&pool, owner, "p", &Profile::default()).await;
    let before = totals(&pool).await;
    let report = convert(&pool, Mode::DryRun).await.unwrap().unwrap();
    assert_eq!(outcome(&report, id), Outcome::Converted);
    assert_eq!(report.tools_dropped(), 1);
    assert_eq!(totals(&pool).await, before);
    assert_eq!(latest(&pool, id).await.0, 1);
}

#[sqlx::test]
async fn old_versions_and_job_pins_stay_unchanged(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let old = Profile {
        selection: off(&["s-off"]),
        ..Profile::default()
    };
    let id = stream(&pool, owner, "p", &old).await;
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, profile_id, \
         profile_name, profile_version, profile_hash) \
         VALUES ('pinned', 'p', 'r', 'main', 'b', false, $1, 'p', 1, $2)",
    )
    .bind(id)
    .bind(old.hash().as_bytes().as_slice())
    .execute(&pool)
    .await
    .unwrap();
    let pin = "SELECT concat_ws(':', profile_id, profile_version, encode(profile_hash, 'hex')) \
               FROM jobs WHERE job_id = 'pinned'";
    let pinned_before: String = sqlx::query_scalar(pin).fetch_one(&pool).await.unwrap();
    apply(&pool).await;
    let pinned_after: String = sqlx::query_scalar(pin).fetch_one(&pool).await.unwrap();
    assert_eq!(pinned_after, pinned_before);
    let v1: Vec<u8> = sqlx::query_scalar(
        "SELECT b.content FROM profile_version v JOIN profile_blob b ON b.hash = v.hash \
         WHERE v.profile_id = $1 AND v.version = 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(Profile::from_stored_json(&v1).unwrap(), old);
    assert_eq!(latest(&pool, id).await.0, 2);
}

#[sqlx::test]
async fn an_apply_run_waits_for_the_conversion_lock(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    let id = stream(&pool, owner, "p", &Profile::default()).await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(LOCK_CONVERSION)
        .execute(&mut *holder)
        .await
        .unwrap();
    let run = tokio::spawn({
        let pool = pool.clone();
        async move { convert(&pool, Mode::Apply).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!run.is_finished());
    holder.commit().await.unwrap();
    let report = tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome(&report, id), Outcome::Converted);
}

#[sqlx::test]
async fn two_concurrent_runs_convert_once(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    for name in ["a", "b", "c"] {
        stream(&pool, owner, name, &Profile::default()).await;
    }
    let (first, second) = tokio::join!(convert(&pool, Mode::Apply), convert(&pool, Mode::Apply));
    let runs: Vec<Report> = [first.unwrap(), second.unwrap()]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].converted(), 3);
    assert_eq!(totals(&pool).await, [6, 2, 3, 1]);
}

#[sqlx::test]
async fn an_inline_context_subagent_or_tool_of_the_same_name_is_a_clash(pool: PgPool) {
    setup(&pool).await;
    seed_catalog(&pool).await;
    let owner = user(&pool, "alice").await;
    grant_tools(&pool, owner).await;
    let context = Profile {
        context_files: vec![ContextFile {
            path: "Rules.md".to_owned(),
            text: "mine".to_owned(),
        }],
        ..Profile::default()
    };
    let subagent = Profile {
        subagents: vec![Subagent::new("helper", "mine").unwrap()],
        ..Profile::default()
    };
    let tool = Profile {
        tools: vec![ToolSpec::new("jq", "1.6.0").unwrap()],
        ..Profile::default()
    };
    let ids = [
        stream(&pool, owner, "ctx", &context).await,
        stream(&pool, owner, "agent", &subagent).await,
        stream(&pool, owner, "tool", &tool).await,
    ];
    let report = apply(&pool).await;
    for id in ids {
        assert_eq!(
            outcome(&report, id),
            Outcome::Skipped(SkipReason::NameClash)
        );
        assert_eq!(latest(&pool, id).await.0, 1);
    }
}
