//! `CreateProfile` refuses a selection and every path the local-write guard refuses, with a
//! fixed message and nothing written, while v4 fields save and stored v1 to v3 rows stay
//! readable. The tests need a Postgres superuser URL in `DATABASE_URL`. They live in their
//! own binary because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;

use fleet_core::profile::local_path::LocalPathRefusal;
use fleet_core::{PlatformLayer, Profile, Subagent};
use fleet_proto::v1::fleet_profiles_client::FleetProfilesClient;
use fleet_proto::v1::{CreateProfileRequest, GetProfileRequest};
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::Users;
use fleet_server::profiles::ERR_PROFILE_SELECTION;
use fleet_server::service::router;
use fleet_server::store::Store;
use serde_json::json;
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

const CLIENT: &str = "test-token-0123456789abcdef0123456789";
const BOX: &str = "box-token-0123456789abcdef0123456789";

type Interceptor = fn(Request<()>) -> Result<Request<()>, Status>;
type Profiles = FleetProfilesClient<InterceptedService<Channel, Interceptor>>;

fn as_client(mut request: Request<()>) -> Result<Request<()>, Status> {
    let value = MetadataValue::try_from(format!("Bearer {CLIENT}"))
        .map_err(|err| Status::internal(err.to_string()))?;
    request.metadata_mut().insert("authorization", value);
    Ok(request)
}

async fn spawn(pool: &PgPool) -> Profiles {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(Users::new(pool.clone()));
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr: SocketAddr = incoming.local_addr().unwrap();
    tokio::spawn(router(&store, &auth).serve_with_incoming(incoming));
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy();
    let interceptor: Interceptor = as_client;
    FleetProfilesClient::with_interceptor(channel, interceptor)
}

fn create(name: &str, content: &str, edit: bool) -> CreateProfileRequest {
    CreateProfileRequest {
        name: name.to_owned(),
        content_json: content.to_owned(),
        content_toml: String::new(),
        edit,
    }
}

async fn counts(pool: &PgPool) -> (i64, i64, i64) {
    let mut out = [0_i64; 3];
    for (slot, query) in out.iter_mut().zip([
        "SELECT count(*) FROM profile",
        "SELECT count(*) FROM profile_version",
        "SELECT count(*) FROM profile_blob",
    ]) {
        *slot = sqlx::query_scalar(query).fetch_one(pool).await.unwrap();
    }
    out.into()
}

fn context(paths: &[&str]) -> String {
    let files: Vec<_> = paths
        .iter()
        .map(|path| json!({ "path": path, "text": "x" }))
        .collect();
    json!({ "context_files": files }).to_string()
}

fn skills(names: &[&str]) -> String {
    let skills: Vec<_> = names
        .iter()
        .map(|name| json!({ "name": name, "files": [{ "path": "SKILL.md", "text": "x" }] }))
        .collect();
    json!({ "skills": skills }).to_string()
}

fn skill_files(paths: &[&str]) -> String {
    let files: Vec<_> = paths
        .iter()
        .map(|path| json!({ "path": path, "text": "x" }))
        .collect();
    json!({ "skills": [{ "name": "tidy", "files": files }] }).to_string()
}

async fn refused(profiles: &mut Profiles, content: &str, edit: bool) -> Status {
    profiles
        .create_profile(create("alpha", content, edit))
        .await
        .unwrap_err()
}

fn hostile_table() -> Vec<(&'static str, String, LocalPathRefusal)> {
    use LocalPathRefusal as R;
    let long = "a".repeat(257);
    let wide = "\u{e9}".repeat(129);
    let mut rows = vec![
        ("1 traversal", context(&["../x"]), R::Traversal),
        ("1 nested traversal", context(&["a/../../x"]), R::Traversal),
        ("2 absolute", context(&["/etc/passwd"]), R::Absolute),
        ("2 drive backslash", context(&["C:\\x"]), R::Absolute),
        ("2 drive relative", context(&["C:x"]), R::Absolute),
        ("2 unc", context(&["\\\\server\\share\\x"]), R::Absolute),
        ("2 double slash", context(&["//x"]), R::Absolute),
        ("3 backslash", context(&["a\\b"]), R::Backslash),
        ("4 empty component", context(&["a//b"]), R::EmptyComponent),
        ("4 trailing slash", context(&["a/"]), R::EmptyComponent),
        ("4 dot component", context(&["a/./b"]), R::DotComponent),
        ("5 git", context(&[".git/config"]), R::LeadingDot),
        ("5 claude", context(&[".claude/x"]), R::LeadingDot),
        (
            "5 credentials",
            context(&[".credentials.json"]),
            R::LeadingDot,
        ),
        ("7 long", context(&[long.as_str()]), R::TooLong),
        ("7 long in bytes", context(&[wide.as_str()]), R::TooLong),
        (
            "8 case",
            context(&["Skill/A.md", "skill/a.md"]),
            R::CaseCollision,
        ),
        (
            "9 nfc",
            context(&["\u{e9}.md", "e\u{301}.md"]),
            R::NormalizationCollision,
        ),
        ("10 con", context(&["CON"]), R::WindowsReserved),
        ("10 nul.txt", context(&["nul.txt"]), R::WindowsReserved),
        ("10 aux", context(&["aux"]), R::WindowsReserved),
        ("10 com1", context(&["COM1"]), R::WindowsReserved),
        ("10 trailing dot", context(&["a."]), R::TrailingDotOrSpace),
        ("10 trailing space", context(&["a "]), R::TrailingDotOrSpace),
        ("10 stream", context(&["notes/a:b"]), R::StreamSeparator),
        (
            "10 skill file con",
            skill_files(&["CON"]),
            R::WindowsReserved,
        ),
        ("11 skill traversal", skills(&["../x"]), R::SkillName),
        ("11 skill slash", skills(&["a/b"]), R::SkillName),
        ("11 skill dot", skills(&[".x"]), R::SkillName),
        ("11 skill empty", skills(&[""]), R::SkillName),
        (
            "11 skill long",
            skills(&["a".repeat(65).as_str()]),
            R::SkillName,
        ),
        ("11 skill reserved", skills(&["CON"]), R::WindowsReserved),
        ("11 skill case", skills(&["Tidy", "tidy"]), R::CaseCollision),
        (
            "12 credential path",
            context(&["oauth/x.md"]),
            R::Credential,
        ),
        ("12 credential skill", skills(&["oauth"]), R::Credential),
        ("12 ssh", context(&[".ssh/id"]), R::LeadingDot),
        (
            "12 skill file case",
            skill_files(&["A.md", "a.md"]),
            R::CaseCollision,
        ),
    ];
    for hostile in [
        "\u{0}",
        "\r",
        "\n",
        "\r\n",
        "\u{85}",
        "\u{2028}",
        "\u{2029}",
        "\u{202e}",
        "\u{e0041}",
    ] {
        rows.push((
            "6 hostile",
            context(&[format!("a{hostile}b").as_str()]),
            R::Hostile,
        ));
    }
    rows
}

#[sqlx::test]
async fn every_hostile_path_row_is_refused_with_its_fixed_message(pool: PgPool) {
    let mut profiles = spawn(&pool).await;
    let before = counts(&pool).await;
    for (row, content, refusal) in hostile_table() {
        let status = refused(&mut profiles, &content, false).await;
        assert_eq!(status.code(), Code::InvalidArgument, "{row}");
        assert_eq!(status.message(), refusal.message(), "{row}");
        assert!(!status.message().contains("alpha"), "{row}");
        assert_eq!(counts(&pool).await, before, "{row}");
    }
}

#[sqlx::test]
async fn a_case_only_skill_name_collision_is_refused(pool: PgPool) {
    let mut profiles = spawn(&pool).await;
    let before = counts(&pool).await;
    let status = refused(&mut profiles, &skills(&["Review", "review"]), false).await;
    assert_eq!(status.code(), Code::InvalidArgument);
    assert_eq!(status.message(), LocalPathRefusal::CaseCollision.message());
    assert!(!status.message().contains("eview"));
    assert_eq!(counts(&pool).await, before);
}

#[sqlx::test]
async fn a_selection_is_refused_on_create_and_edit(pool: PgPool) {
    let mut profiles = spawn(&pool).await;
    sqlx::query(
        "INSERT INTO catalog_items (id, kind, name, content, digest, admin_enabled) \
         VALUES ('s2', 'skill', 's2', 'x', decode(repeat('00', 32), 'hex'), true)",
    )
    .execute(&pool)
    .await
    .unwrap();
    profiles
        .create_profile(create("alpha", r#"{"claude_md":"x"}"#, false))
        .await
        .unwrap();
    let before = counts(&pool).await;
    let selection = r#"{"claude_md":"y","selection":[{"item_id":"s2","enabled":false}]}"#;
    for edit in [false, true] {
        let status = refused(&mut profiles, selection, edit).await;
        assert_eq!(status.code(), Code::InvalidArgument, "edit {edit}");
        assert_eq!(status.message(), ERR_PROFILE_SELECTION, "edit {edit}");
        assert!(!status.message().contains("s2"), "edit {edit}");
        assert_eq!(counts(&pool).await, before, "edit {edit}");
    }
}

#[sqlx::test]
async fn v4_fields_and_safe_paths_are_accepted(pool: PgPool) {
    let mut profiles = spawn(&pool).await;
    let profile = Profile {
        subagents: vec![Subagent::new("reviewer", "check the diff").unwrap()],
        platform_layer: PlatformLayer::Off,
        ..Profile::from_json(context(&["docs/a.md", "docs/b.md", "caf\u{e9}.md"]).as_bytes())
            .unwrap()
    };
    let mut value: serde_json::Value = serde_json::from_slice(&profile.canonical_json()).unwrap();
    value["skills"] = json!([
        { "name": "Tidy", "files": [{ "path": "SKILL.md", "text": "x" }] },
        { "name": "lint", "files": [{ "path": "SKILL.md", "text": "x" }] }
    ]);
    let content = value.to_string();
    let created = profiles
        .create_profile(create("alpha", &content, false))
        .await
        .unwrap()
        .into_inner();
    assert!(created.created);
    let expected = Profile::from_json(content.as_bytes()).unwrap();
    assert_eq!(created.hash, expected.hash().to_string());
    assert_eq!(counts(&pool).await, (1, 1, 1));
}

async fn insert_legacy(pool: &PgPool, owner: i64, name: &str, profile: &Profile) -> Vec<u8> {
    let canonical = profile.canonical_json();
    let hash = profile.hash();
    sqlx::query("INSERT INTO profile_blob (hash, content, size) VALUES ($1, $2, $3)")
        .bind(hash.as_bytes().as_slice())
        .bind(canonical.as_slice())
        .bind(i32::try_from(canonical.len()).unwrap())
        .execute(pool)
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO profile (owner_user_id, name, visibility) VALUES ($1, $2, 'private') \
         RETURNING id",
    )
    .bind(owner)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO profile_version (profile_id, version, hash) VALUES ($1, 1, $2)")
        .bind(id)
        .bind(hash.as_bytes().as_slice())
        .execute(pool)
        .await
        .unwrap();
    canonical
}

#[sqlx::test]
async fn stored_v1_to_v3_rows_read_back_byte_equal(pool: PgPool) {
    let mut profiles = spawn(&pool).await;
    let owner = Users::new(pool.clone()).bootstrap_user().await.unwrap();
    let v1 = Profile::from_json(context(&["CON", "Docs/a.md", "docs/A.md"]).as_bytes()).unwrap();
    let v2 = Profile::from_toml("[[tools]]\nname = \"node\"\nversion = \"20.11.1\"\n").unwrap();
    let v3 = Profile::from_json(
        br#"{"authored_prompt":"be brief","selection":[{"item_id":"s2","enabled":false}]}"#,
    )
    .unwrap();
    for (name, profile) in [("v1", &v1), ("v2", &v2), ("v3", &v3)] {
        let stored = insert_legacy(&pool, owner, name, profile).await;
        let fetched = profiles
            .get_profile(GetProfileRequest {
                name: name.to_owned(),
                version: None,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(fetched.content_json.as_bytes(), stored.as_slice(), "{name}");
        assert_eq!(fetched.hash, profile.hash().to_string(), "{name}");
    }
}
