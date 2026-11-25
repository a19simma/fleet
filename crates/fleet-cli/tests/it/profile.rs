//! `fleet profile` against a real in-process server on Postgres. The tests need a Postgres
//! superuser URL in `DATABASE_URL`. They live in their own binary because each one binds a
//! socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::time::Duration;

use clap::Parser;
use fleet_cli::{Cli, CliError, run};
use fleet_core::Profile;
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::Users;
use fleet_server::cred::admin::{AdminCommand, run as admin_run};
use fleet_server::profiles::ERR_PROFILE_SELECTION;
use fleet_server::service::router;
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::transport::server::TcpIncoming;

const CLIENT: &str = "test-token-0123456789abcdef0123456789";
const BOX: &str = "box-token-0123456789abcdef0123456789";
const WAIT: Duration = Duration::from_secs(60);
const ONE: &str = r#"{"claude_md":"one","max_turns":5}"#;
const ONE_CANONICAL: &str = r#"{"claude_md":"one","max_turns":5}"#;
const ONE_REORDERED: &str = r#"{ "max_turns": 5, "claude_md": "one" }"#;
const TWO: &str = r#"{"claude_md":"two"}"#;
const LEGACY: &str = r#"{"claude_md":"one","max_turns":5,"selection":[{"item_id":"style","enabled":false},{"item_id":"tdd","enabled":false}]}"#;

async fn serve(pool: PgPool) -> SocketAddr {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(Users::new(pool));
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(router(&store, &auth).serve_with_incoming(incoming));
    addr
}

async fn cli_as(addr: SocketAddr, token: &str, args: &[&str]) -> (Result<(), CliError>, String) {
    let url = format!("http://{addr}");
    let mut full = vec!["fleet", "--server", url.as_str()];
    full.extend_from_slice(args);
    let parsed = Cli::try_parse_from(full).unwrap();
    let token = token.to_owned();
    let mut out = Vec::new();
    let result = tokio::time::timeout(
        WAIT,
        run(
            parsed,
            move |name| (name == "FLEET_CLIENT_TOKEN").then(|| token.clone()),
            &mut &b""[..],
            &mut out,
        ),
    )
    .await
    .unwrap();
    (result, String::from_utf8_lossy(&out).into_owned())
}

async fn cli(addr: SocketAddr, args: &[&str]) -> (Result<(), CliError>, String) {
    cli_as(addr, CLIENT, args).await
}

fn file(dir: &tempfile::TempDir, content: &str) -> String {
    let path = dir.path().join("profile.json");
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_owned()
}

fn field<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{key}: ")))
        .unwrap()
}

async fn create(addr: SocketAddr, name: &str, content: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, content);
    let (result, out) = cli(addr, &["profile", "create", name, "--file", &path]).await;
    result.unwrap();
    out
}

#[sqlx::test]
async fn create_prints_version_one_and_created(pool: PgPool) {
    let addr = serve(pool).await;
    let out = create(addr, "alpha", ONE).await;
    assert_eq!(field(&out, "name"), "alpha");
    assert_eq!(field(&out, "version"), "1");
    assert_eq!(field(&out, "hash").len(), 64);
    assert_eq!(field(&out, "created"), "yes");
}

#[sqlx::test]
async fn toml_input_stores_the_same_hash_as_the_equal_json(pool: PgPool) {
    let addr = serve(pool).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile.toml");
    std::fs::write(&path, "claude_md = \"one\"\nmax_turns = 5\n").unwrap();
    let path = path.to_str().unwrap();
    let (result, toml_out) = cli(
        addr,
        &["profile", "create", "alpha", "--file", path, "--toml"],
    )
    .await;
    result.unwrap();
    let json_out = create(addr, "beta", ONE).await;
    assert_eq!(field(&toml_out, "hash"), field(&json_out, "hash"));
    assert_eq!(field(&toml_out, "created"), "yes");
}

#[sqlx::test]
async fn the_same_file_again_is_version_one_and_not_created(pool: PgPool) {
    let addr = serve(pool).await;
    let first = create(addr, "alpha", ONE).await;
    let again = create(addr, "alpha", ONE_REORDERED).await;
    assert_eq!(field(&again, "version"), "1");
    assert_eq!(field(&again, "created"), "no");
    assert_eq!(field(&again, "hash"), field(&first, "hash"));
}

#[sqlx::test]
async fn changed_content_is_version_two(pool: PgPool) {
    let addr = serve(pool).await;
    let first = create(addr, "alpha", ONE).await;
    let second = create(addr, "alpha", TWO).await;
    assert_eq!(field(&second, "version"), "2");
    assert_eq!(field(&second, "created"), "yes");
    assert_ne!(field(&second, "hash"), field(&first, "hash"));
}

#[sqlx::test]
async fn list_shows_latest_version_and_hash(pool: PgPool) {
    let addr = serve(pool).await;
    create(addr, "beta", ONE).await;
    create(addr, "alpha", ONE).await;
    let alpha2 = create(addr, "alpha", TWO).await;
    let (result, out) = cli(addr, &["profile", "list"]).await;
    result.unwrap();
    let rows: Vec<Vec<&str>> = out.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(rows.len(), 2, "{out}");
    assert_eq!(rows[0][..2], ["alpha", "2"]);
    assert_eq!(rows[0][2], field(&alpha2, "hash"));
    assert_eq!(rows[1][..2], ["beta", "1"]);
}

#[sqlx::test]
async fn list_follows_pagination_to_the_end(pool: PgPool) {
    let addr = serve(pool).await;
    for n in 0..205 {
        create(addr, &format!("p{n:03}"), ONE).await;
    }
    let (result, out) = cli(addr, &["profile", "list"]).await;
    result.unwrap();
    let names: Vec<&str> = out.lines().map(|l| l.split('\t').next().unwrap()).collect();
    assert_eq!(names.len(), 205);
    assert_eq!(names[0], "p000");
    assert_eq!(names[204], "p204");
}

#[sqlx::test]
async fn show_prints_content_and_hash_for_latest_and_pinned(pool: PgPool) {
    let addr = serve(pool).await;
    let one = create(addr, "alpha", ONE).await;
    let two = create(addr, "alpha", TWO).await;

    let (result, latest) = cli(addr, &["profile", "show", "alpha"]).await;
    result.unwrap();
    assert_eq!(field(&latest, "version"), "2");
    assert_eq!(field(&latest, "hash"), field(&two, "hash"));
    assert_eq!(field(&latest, "content"), TWO);
    assert_eq!(field(&latest, "used-by"), "-");

    let (result, pinned) = cli(addr, &["profile", "show", "alpha@1"]).await;
    result.unwrap();
    assert_eq!(field(&pinned, "name"), "alpha");
    assert_eq!(field(&pinned, "version"), "1");
    assert_eq!(field(&pinned, "hash"), field(&one, "hash"));
    assert_eq!(field(&pinned, "content"), ONE_CANONICAL);
}

#[sqlx::test]
async fn show_of_an_unknown_name_or_version_fails(pool: PgPool) {
    let addr = serve(pool).await;
    create(addr, "alpha", ONE).await;
    for target in ["missing", "alpha@9"] {
        let (result, out) = cli(addr, &["profile", "show", target]).await;
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 1);
        let text = err.to_string();
        assert!(text.contains("NotFound"), "{text}");
        assert!(text.contains("profile not found"), "{text}");
        assert_eq!(out, "");
    }
}

#[sqlx::test]
async fn an_invalid_profile_prints_the_fixed_message_and_never_echoes_the_file(pool: PgPool) {
    let addr = serve(pool).await;
    let secret = "zzz-private-input";
    let dir = tempfile::tempdir().unwrap();
    for content in [format!("{{\"{secret}\":1}}"), format!("not json {secret}")] {
        let path = file(&dir, &content);
        let (result, out) = cli(addr, &["profile", "create", "alpha", "--file", &path]).await;
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 1);
        let text = err.to_string();
        assert!(text.contains("InvalidArgument"), "{text}");
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains('{'), "{text}");
        assert_eq!(out, "");
    }
}

#[sqlx::test]
async fn the_box_token_is_denied(pool: PgPool) {
    let addr = serve(pool).await;
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, ONE);
    let (result, _) = cli_as(addr, BOX, &["profile", "create", "alpha", "--file", &path]).await;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("PermissionDenied"), "{text}");
}

#[sqlx::test]
async fn a_missing_file_is_an_error_without_a_server_call(pool: PgPool) {
    let addr = serve(pool).await;
    let (result, out) = cli(
        addr,
        &[
            "profile",
            "create",
            "alpha",
            "--file",
            "/nonexistent/p.json",
        ],
    )
    .await;
    assert!(result.is_err());
    assert_eq!(out, "");
}

#[sqlx::test]
async fn an_over_cap_file_is_a_usage_error_without_a_connection(pool: PgPool) {
    drop(pool);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.json");
    std::fs::write(&path, vec![b'a'; fleet_proto::MAX_PROFILE_JSON_BYTES + 1]).unwrap();
    let dead: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let (result, out) = cli(
        dead,
        &[
            "profile",
            "create",
            "alpha",
            "--file",
            path.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert_eq!(out, "");
}

#[sqlx::test]
async fn a_bad_version_suffix_is_a_usage_error(pool: PgPool) {
    let addr = serve(pool).await;
    for target in ["a@", "a@x", "a@0", "@1", "a@1@2"] {
        let (result, _) = cli(addr, &["profile", "show", target]).await;
        assert_eq!(result.unwrap_err().exit_code(), 2, "{target}");
    }
}

#[sqlx::test]
async fn list_shows_owner_and_visibility_and_share_flips_it(pool: PgPool) {
    let addr = serve(pool).await;
    create(addr, "alpha", ONE).await;
    let (result, out) = cli(addr, &["profile", "list"]).await;
    result.unwrap();
    let row: Vec<&str> = out.trim_end().split('\t').collect();
    assert_eq!(row.len(), 5, "{out}");
    assert!(!row[3].is_empty() && row[3] != "-", "{out}");
    assert_eq!(row[4], "private");
    let owner = row[3].to_owned();

    let (result, shared) = cli(addr, &["profile", "share", "alpha"]).await;
    result.unwrap();
    assert_eq!(field(&shared, "name"), "alpha");
    assert_eq!(field(&shared, "visibility"), "shared");
    let (result, out) = cli(addr, &["profile", "list"]).await;
    result.unwrap();
    let row: Vec<&str> = out.trim_end().split('\t').collect();
    assert_eq!((row[3], row[4]), (owner.as_str(), "shared"));

    let (result, unshared) = cli(addr, &["profile", "unshare", "alpha"]).await;
    result.unwrap();
    assert_eq!(field(&unshared, "name"), "alpha");
    assert_eq!(field(&unshared, "visibility"), "private");
    let (result, out) = cli(addr, &["profile", "list"]).await;
    result.unwrap();
    assert_eq!(out.trim_end().split('\t').nth(4), Some("private"));
}

#[sqlx::test]
async fn show_prints_owner_visibility_and_prompt(pool: PgPool) {
    let addr = serve(pool).await;
    create(addr, "alpha", ONE).await;
    let (result, out) = cli(addr, &["profile", "show", "alpha"]).await;
    result.unwrap();
    assert_eq!(field(&out, "visibility"), "private");
    assert_ne!(field(&out, "owner"), "");
    assert_eq!(field(&out, "prompt"), "-");
    cli(addr, &["profile", "share", "alpha"]).await.0.unwrap();
    let (result, out) = cli(addr, &["profile", "show", "alpha@1"]).await;
    result.unwrap();
    assert_eq!(field(&out, "visibility"), "shared");
}

#[test]
fn profile_help_lists_no_selection_or_item_subcommand() {
    let err = Cli::try_parse_from(["fleet", "profile", "--help"]).unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    let help = err.render().to_string().to_lowercase();
    assert!(help.contains("capture"), "{help}");
    assert!(!help.contains("selection"), "{help}");
    assert!(!help.contains("catalog"), "{help}");
    assert!(
        !help
            .lines()
            .any(|line| line.trim_start().starts_with("item ")),
        "{help}"
    );
}

#[test]
fn profile_item_is_an_unknown_subcommand_with_exit_2() {
    let err = Cli::try_parse_from(["fleet", "profile", "item", "alpha", "skill", "tdd", "off"])
        .unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
    assert_eq!(err.exit_code(), 2);
}

#[sqlx::test]
async fn share_of_an_unknown_name_fails_and_prints_nothing(pool: PgPool) {
    let addr = serve(pool).await;
    for verb in ["share", "unshare"] {
        let (result, out) = cli(addr, &["profile", verb, "missing"]).await;
        let text = result.unwrap_err().to_string();
        assert!(text.contains("NotFound"), "{text}");
        assert_eq!(out, "");
    }
}

struct Admin {
    addr: SocketAddr,
    token: String,
}

async fn serve_admin(pool: PgPool) -> Admin {
    let users = Users::new(pool.clone());
    let addr = serve(pool.clone()).await;
    let id = admin_run(&pool, &AdminCommand::CreateUser("root".into()), "op")
        .await
        .unwrap()
        .user_id;
    users.set_admin(id, true).await.unwrap();
    let token = users.create_api_token(id, "t").await.unwrap();
    Admin {
        addr,
        token: String::from_utf8(token.token.expose().to_vec()).unwrap(),
    }
}

async fn run_as(admin: &Admin, args: &[&str], stdin: &[u8]) -> (Result<(), CliError>, String) {
    let url = format!("http://{}", admin.addr);
    let mut full = vec!["fleet", "--server", url.as_str()];
    full.extend_from_slice(args);
    let parsed = Cli::try_parse_from(full).unwrap();
    let token = admin.token.clone();
    let mut out = Vec::new();
    let mut stdin = stdin;
    let result = tokio::time::timeout(
        WAIT,
        run(
            parsed,
            move |name| (name == "FLEET_CLIENT_TOKEN").then(|| token.clone()),
            &mut stdin,
            &mut out,
        ),
    )
    .await
    .unwrap();
    (result, String::from_utf8_lossy(&out).into_owned())
}

async fn show_as(admin: &Admin, target: &str) -> String {
    let (result, out) = run_as(admin, &["profile", "show", target], b"").await;
    result.unwrap();
    out
}

async fn assert_selection_refused(admin: &Admin, args: &[&str], stdin: &[u8]) {
    let (result, out) = run_as(admin, args, stdin).await;
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 1);
    let text = err.to_string();
    assert!(text.contains("InvalidArgument"), "{text}");
    assert!(text.contains(ERR_PROFILE_SELECTION), "{text}");
    assert_eq!(out, "");
}

async fn pin_legacy_selection(pool: &PgPool, name: &str, json: &str) {
    let profile = Profile::from_json(json.as_bytes()).unwrap();
    let canonical = profile.canonical_json();
    let hash = profile.hash();
    sqlx::query("INSERT INTO profile_blob (hash, content, size) VALUES ($1, $2, $3)")
        .bind(hash.as_bytes().as_slice())
        .bind(canonical.as_slice())
        .bind(i32::try_from(canonical.len()).unwrap())
        .execute(pool)
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar("SELECT id FROM profile WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profile_version (profile_id, version, hash) VALUES ($1, 2, $2)")
        .bind(id)
        .bind(hash.as_bytes().as_slice())
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test]
async fn prompt_on_a_legacy_selection_profile_is_refused(pool: PgPool) {
    let admin = serve_admin(pool.clone()).await;
    run_as(
        &admin,
        &["profile", "create", "alpha", "--file", "-"],
        ONE.as_bytes(),
    )
    .await
    .0
    .unwrap();
    pin_legacy_selection(&pool, "alpha", LEGACY).await;
    assert_selection_refused(
        &admin,
        &["profile", "prompt", "alpha", "--file", "-"],
        b"be brief",
    )
    .await;
    assert_eq!(field(&show_as(&admin, "alpha").await, "version"), "2");
}

#[test]
fn prompt_without_a_file_is_refused_by_the_parser() {
    assert!(Cli::try_parse_from(["fleet", "profile", "prompt", "alpha"]).is_err());
}

#[sqlx::test]
async fn prompt_sets_replaces_and_keeps_other_fields(pool: PgPool) {
    let admin = serve_admin(pool).await;
    run_as(
        &admin,
        &["profile", "create", "alpha", "--file", "-"],
        ONE.as_bytes(),
    )
    .await
    .0
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "be brief\nand kind\t\u{e9}");
    let (result, out) = run_as(
        &admin,
        &["profile", "prompt", "alpha", "--file", &path],
        b"",
    )
    .await;
    result.unwrap();
    assert_eq!(field(&out, "version"), "2");
    let shown = show_as(&admin, "alpha").await;
    assert!(
        field(&shown, "content").contains(r#""authored_prompt":"be brief\nand kind\té""#),
        "{shown}"
    );
    assert!(
        field(&shown, "content").contains("\"claude_md\":\"one\""),
        "{shown}"
    );

    let (result, out) = run_as(
        &admin,
        &["profile", "prompt", "alpha", "--file", "-"],
        b"second",
    )
    .await;
    result.unwrap();
    assert_eq!(field(&out, "version"), "3");
    assert_eq!(field(&show_as(&admin, "alpha").await, "prompt"), "second");
}

#[sqlx::test]
async fn an_edit_equal_to_an_older_version_makes_it_the_latest_again(pool: PgPool) {
    let admin = serve_admin(pool).await;
    run_as(
        &admin,
        &["profile", "create", "alpha", "--file", "-"],
        ONE.as_bytes(),
    )
    .await
    .0
    .unwrap();
    run_as(
        &admin,
        &["profile", "prompt", "alpha", "--file", "-"],
        b"hi",
    )
    .await
    .0
    .unwrap();
    let (result, out) = run_as(&admin, &["profile", "prompt", "alpha", "--file", "-"], b"").await;
    result.unwrap();
    assert_eq!(field(&out, "version"), "1");
    assert_eq!(field(&out, "created"), "no");
    let shown = show_as(&admin, "alpha").await;
    assert_eq!(field(&shown, "version"), "1");
    assert_eq!(field(&shown, "prompt"), "-");
}

#[sqlx::test]
async fn hostile_prompt_files_are_usage_errors_without_a_connection(pool: PgPool) {
    drop(pool);
    let dead: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let over = "a".repeat(fleet_core::MAX_PROMPT_TEXT_BYTES + 1);
    let bad = [
        "a\rb".to_owned(),
        "a\r\nb".to_owned(),
        "a\0b".to_owned(),
        "a\u{85}b".to_owned(),
        "a\u{2028}b".to_owned(),
        "a\u{2029}b".to_owned(),
        "a\u{202e}b".to_owned(),
        "a\u{1b}[0m".to_owned(),
        over,
    ];
    for text in &bad {
        let path = file(&dir, text);
        let (result, out) = cli(dead, &["profile", "prompt", "alpha", "--file", &path]).await;
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{text:?}");
        assert!(matches!(err, CliError::Usage(_)), "{text:?}");
        assert!(!err.to_string().contains(text.as_str()), "{text:?}");
        assert_eq!(out, "");
    }
}

#[sqlx::test]
async fn a_prompt_at_the_cap_is_accepted_and_a_missing_file_or_directory_fails(pool: PgPool) {
    let admin = serve_admin(pool).await;
    run_as(
        &admin,
        &["profile", "create", "alpha", "--file", "-"],
        ONE.as_bytes(),
    )
    .await
    .0
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let at = file(&dir, &"a".repeat(fleet_core::MAX_PROMPT_TEXT_BYTES));
    run_as(&admin, &["profile", "prompt", "alpha", "--file", &at], b"")
        .await
        .0
        .unwrap();
    let dir_path = dir.path().to_str().unwrap();
    for path in ["/nonexistent/p.txt", dir_path] {
        let (result, out) =
            run_as(&admin, &["profile", "prompt", "alpha", "--file", path], b"").await;
        assert!(result.is_err(), "{path}");
        assert_eq!(out, "");
    }
}

#[sqlx::test]
async fn prompt_of_an_unknown_profile_is_not_found(pool: PgPool) {
    let admin = serve_admin(pool).await;
    let (result, out) = run_as(
        &admin,
        &["profile", "prompt", "missing", "--file", "-"],
        b"x",
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("NotFound"));
    assert_eq!(out, "");
}

mod local_verbs {
    use std::path::{Path, PathBuf};

    use clap::Parser;
    use fleet_cli::profile::local::{
        ACTIVE_REF, ALLOW_NEEDS_TRUST, ALLOWED_TOOLS_NEEDS_TRUST, BASELINE_REF, CAP, FOREIGN,
        FRONTMATTER_NEEDS_TRUST, HOOKS_NEEDS_TRUST, HOSTILE_PATH, INVALID, LOCK_HELD,
        MANAGED_BLOCK, NAME_TAKEN, NO_ACTIVE, NO_BASELINE, NOT_DIR, PERMISSION_MODE_NEEDS_TRUST,
        RESERVED, SECRET, SETTINGS, SYMLINK, TAMPERED, UNKNOWN_REF, active_path,
    };
    use fleet_cli::profile_apply::{DRIFT, Entry, Fs, RealFs, switch};
    use fleet_cli::profile_store::{RefEntry, RefName, Store, StoreRoot, resolve_store_root};
    use fleet_cli::{Cli, CliError, run};
    use fleet_core::Profile;
    use fleet_core::profile::projection::Trust;

    async fn fleet_with(
        home: &Path,
        store_var: Option<&Path>,
        args: &[&str],
    ) -> (Result<(), CliError>, String) {
        let mut full = vec!["fleet"];
        full.extend_from_slice(args);
        let parsed = Cli::try_parse_from(full).unwrap();
        let home = home.to_str().unwrap().to_owned();
        let store_var = store_var.map(|p| p.to_str().unwrap().to_owned());
        let mut out = Vec::new();
        let result = run(
            parsed,
            move |name| match name {
                "HOME" => Some(home.clone()),
                "FLEET_PROFILE_STORE" => store_var.clone(),
                _ => None,
            },
            &mut &b""[..],
            &mut out,
        )
        .await;
        (result, String::from_utf8_lossy(&out).into_owned())
    }

    async fn fleet(home: &Path, args: &[&str]) -> (Result<(), CliError>, String) {
        fleet_with(home, None, args).await
    }

    fn put(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn arg(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    fn root(home: &Path) -> StoreRoot {
        resolve_store_root(None, None, None, home, home).unwrap()
    }

    fn store(home: &Path) -> Store {
        Store::open(&root(home)).unwrap()
    }

    fn names(home: &Path) -> Vec<String> {
        store(home)
            .read_refs()
            .unwrap()
            .iter()
            .map(|(name, _)| name.as_str().to_owned())
            .collect()
    }

    fn stored(home: &Path, name: &str) -> Profile {
        let store = store(home);
        let refs = store.read_refs().unwrap();
        let entry = refs.get(&RefName::new(name).unwrap()).unwrap();
        store.get(&entry.hash).unwrap()
    }

    fn target(home: &Path, claude_md: &str) -> PathBuf {
        let dir = home.join("t");
        put(&dir, "CLAUDE.md", claude_md.as_bytes());
        dir
    }

    async fn capture(home: &Path, name: &str, dir: &Path) {
        let (result, _) = fleet(home, &["profile", "capture", name, "--target", arg(dir)]).await;
        result.unwrap();
    }

    fn activate(home: &Path, dir: &Path, name: &str) {
        let hash = stored_hash(home, name);
        point(home, dir, name, &hash);
    }

    fn stored_hash(home: &Path, name: &str) -> String {
        let refs = store(home).read_refs().unwrap();
        refs.get(&RefName::new(name).unwrap())
            .unwrap()
            .hash
            .to_string()
    }

    fn point(home: &Path, dir: &Path, name: &str, hash: &str) {
        let path = active_path(root(home).path(), &std::fs::canonicalize(dir).unwrap());
        put(
            path.parent().unwrap(),
            "active",
            format!(r#"{{"name":"{name}","hash":"{hash}"}}"#).as_bytes(),
        );
    }

    fn add_ref(home: &Path, name: &str, origin: &str) {
        let store = store(home);
        let lock = store.lock().unwrap();
        let hash = store
            .put(&lock, &Profile::from_json(br#"{"claude_md":"b"}"#).unwrap())
            .unwrap();
        let mut refs = store.read_refs().unwrap();
        refs.insert(
            RefName::new(name).unwrap(),
            RefEntry {
                hash,
                origin: origin.to_owned(),
                provenance: String::new(),
            },
        );
        store.write_refs(&lock, &refs).unwrap();
    }

    fn assert_refused(result: Result<(), CliError>, code: u8, message: &str) {
        let err = result.unwrap_err();
        assert_eq!(
            (err.exit_code(), err.to_string()),
            (code, message.to_owned())
        );
    }

    async fn assert_capture_refused(home: &Path, dir: &Path, code: u8, message: &str) {
        let (result, out) = fleet(home, &["profile", "capture", "x", "--target", arg(dir)]).await;
        assert_refused(result, code, message);
        assert_eq!(out, "");
        assert_eq!(names(home), Vec::<String>::new());
    }

    fn relative_to_cwd(path: &Path) -> PathBuf {
        let cwd = std::env::current_dir().unwrap();
        let mut rel = PathBuf::new();
        for _ in cwd.components().skip(1) {
            rel.push("..");
        }
        rel.push(path.strip_prefix("/").unwrap());
        rel
    }

    #[tokio::test]
    async fn capture_stores_a_ref_and_prints_dropped_items() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "hello\n");
        put(&dir, "settings.json", br#"{"model":"m","hooks":{}}"#);
        put(&dir, "agents/Review.md", b"review things");
        let (result, out) = fleet(
            home.path(),
            &["profile", "capture", "mine", "--target", arg(&dir)],
        )
        .await;
        result.unwrap();
        let profile = stored(home.path(), "mine");
        assert_eq!(profile.claude_md.as_deref(), Some("hello\n"));
        assert!(out.contains("dropped agents/Review.md: the subagent name is not allowed\n"));
        assert!(out.contains("dropped hooks: hooks are never captured\n"));
        assert!(out.ends_with(&format!("captured mine {}\n", profile.hash())));
    }

    #[tokio::test]
    async fn capture_dry_run_stores_nothing() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "hello\n");
        let (result, out) = fleet(
            home.path(),
            &[
                "profile",
                "capture",
                "mine",
                "--target",
                arg(&dir),
                "--dry-run",
            ],
        )
        .await;
        result.unwrap();
        assert!(out.starts_with("would capture mine "));
        assert!(!root(home.path()).path().exists());
    }

    #[tokio::test]
    async fn capture_honours_the_store_flag_and_the_store_variable() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "hello\n");
        let flagged = home.path().join("flagged");
        let varied = home.path().join("varied");
        let args = [
            "profile",
            "capture",
            "f",
            "--target",
            arg(&dir),
            "--store",
            arg(&flagged),
        ];
        let (result, _) = fleet_with(home.path(), Some(&varied), &args).await;
        result.unwrap();
        let args = ["profile", "capture", "v", "--target", arg(&dir)];
        let (result, _) = fleet_with(home.path(), Some(&varied), &args).await;
        result.unwrap();
        assert!(flagged.join("refs.json").exists());
        assert!(varied.join("refs.json").exists());
        assert!(!root(home.path()).path().exists());
    }

    #[tokio::test]
    async fn a_relative_target_is_resolved_to_absolute() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "relative\n");
        let rel = relative_to_cwd(&dir);
        assert!(rel.is_relative());
        let (result, _) = fleet(
            home.path(),
            &["profile", "capture", "r", "--target", arg(&rel)],
        )
        .await;
        result.unwrap();
        assert_eq!(
            stored(home.path(), "r").claude_md.as_deref(),
            Some("relative\n")
        );
        activate(home.path(), &dir, "r");
        let (result, out) = fleet(home.path(), &["profile", "local", "--target", arg(&rel)]).await;
        result.unwrap();
        assert!(out.starts_with("* r "), "{out}");
    }

    #[tokio::test]
    async fn local_lists_refs_with_a_star_on_the_active_one() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        capture(home.path(), "b", &dir).await;
        activate(home.path(), &dir, "b");
        let (result, out) = fleet(home.path(), &["profile", "local", "--target", arg(&dir)]).await;
        result.unwrap();
        let hash = stored(home.path(), "a").hash().to_string();
        let short = hash.get(..12).unwrap();
        assert_eq!(
            out,
            format!("  a {short} local capture\n* b {short} local capture\n")
        );
    }

    #[tokio::test]
    async fn local_marks_no_ref_when_the_pointer_hash_is_stale() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        put(&dir, "CLAUDE.md", b"two\n");
        capture(home.path(), "b", &dir).await;
        point(home.path(), &dir, "a", &stored_hash(home.path(), "b"));
        let (result, out) = fleet(home.path(), &["profile", "local", "--target", arg(&dir)]).await;
        result.unwrap();
        assert!(out.lines().all(|l| l.starts_with("  ")));
        assert_eq!(out.lines().count(), 2);
    }

    #[tokio::test]
    async fn rm_ignores_a_pointer_to_another_name_or_hash() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        put(&dir, "CLAUDE.md", b"two\n");
        capture(home.path(), "b", &dir).await;
        capture(home.path(), "c", &dir).await;
        let old = stored_hash(home.path(), "a");
        point(home.path(), &dir, "c", &old);
        let (result, _) = fleet(home.path(), &["profile", "rm", "a"]).await;
        result.unwrap();
        point(home.path(), &dir, "b", &old);
        let (result, _) = fleet(home.path(), &["profile", "rm", "b"]).await;
        result.unwrap();
        assert_eq!(names(home.path()), ["c"]);
    }

    #[tokio::test]
    async fn local_json_marks_the_active_ref() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        activate(home.path(), &dir, "a");
        let (result, out) = fleet(
            home.path(),
            &["profile", "local", "--target", arg(&dir), "--json"],
        )
        .await;
        result.unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value.pointer("/0/name"), Some(&serde_json::json!("a")));
        assert_eq!(value.pointer("/0/active"), Some(&serde_json::json!(true)));
    }

    #[tokio::test]
    async fn diff_compares_two_stored_refs() {
        let home = tempfile::tempdir().unwrap();
        capture(home.path(), "a", &target(home.path(), "one\n")).await;
        capture(home.path(), "b", &target(home.path(), "two\n")).await;
        let (result, out) = fleet(home.path(), &["profile", "diff", "a", "b"]).await;
        result.unwrap();
        assert_eq!(out, "--- a/CLAUDE.md\n+++ b/CLAUDE.md\n-one\n+two\n");
    }

    #[tokio::test]
    async fn diff_compares_a_stored_ref_with_the_live_target() {
        let home = tempfile::tempdir().unwrap();
        capture(home.path(), "a", &target(home.path(), "one\n")).await;
        let dir = target(home.path(), "two\n");
        put(&dir, "fleet-ctx/n.md", b"note\n");
        let (result, out) = fleet(
            home.path(),
            &["profile", "diff", "a", "--target", arg(&dir)],
        )
        .await;
        result.unwrap();
        assert_eq!(
            out,
            "--- a/CLAUDE.md\n+++ live/CLAUDE.md\n-one\n+two\n\
             --- /dev/null\n+++ live/fleet-ctx/n.md\n+note\n"
        );
    }

    #[tokio::test]
    async fn diff_without_names_compares_the_active_ref_with_the_live_target() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        activate(home.path(), &dir, "a");
        put(&dir, "CLAUDE.md", b"two\n");
        let (result, out) = fleet(home.path(), &["profile", "diff", "--target", arg(&dir)]).await;
        result.unwrap();
        assert_eq!(out, "--- a/CLAUDE.md\n+++ live/CLAUDE.md\n-one\n+two\n");
    }

    #[tokio::test]
    async fn rm_removes_a_ref() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        capture(home.path(), "b", &dir).await;
        let (result, out) = fleet(home.path(), &["profile", "rm", "a"]).await;
        result.unwrap();
        assert_eq!(out, "removed a\n");
        assert_eq!(names(home.path()), ["b"]);
    }

    #[tokio::test]
    async fn rm_proceeds_past_a_missing_object() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        put(&dir, "CLAUDE.md", b"two\n");
        capture(home.path(), "b", &dir).await;
        let missing = stored_hash(home.path(), "b");
        std::fs::remove_file(
            root(home.path())
                .path()
                .join("objects")
                .join(format!("{missing}.json")),
        )
        .unwrap();
        let (result, out) = fleet(home.path(), &["profile", "rm", "a"]).await;
        result.unwrap();
        assert_eq!(out, "removed a\n");
        let left: Vec<String> = store(home.path())
            .read_refs_for_repair()
            .unwrap()
            .iter()
            .map(|(name, _)| name.as_str().to_owned())
            .collect();
        assert_eq!(left, ["b"]);
        let (result, out) = fleet(home.path(), &["profile", "rm", "b"]).await;
        result.unwrap();
        assert_eq!(out, "removed b\n");
        assert_eq!(names(home.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn rm_refuses_the_active_ref_without_force() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        activate(home.path(), &dir, "a");
        let (result, _) = fleet(home.path(), &["profile", "rm", "a"]).await;
        assert_refused(result, 4, ACTIVE_REF);
        assert_eq!(names(home.path()), ["a"]);
        let (result, _) = fleet(home.path(), &["profile", "rm", "a", "--force"]).await;
        result.unwrap();
        assert_eq!(names(home.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn rm_refuses_the_baseline_name_without_force() {
        let home = tempfile::tempdir().unwrap();
        add_ref(home.path(), "baseline", "local");
        let (result, _) = fleet(home.path(), &["profile", "rm", "baseline"]).await;
        assert_refused(result, 4, BASELINE_REF);
        assert_eq!(names(home.path()), ["baseline"]);
        let (result, _) = fleet(home.path(), &["profile", "rm", "baseline", "--force"]).await;
        result.unwrap();
        assert_eq!(names(home.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn rm_refuses_a_ref_of_baseline_origin_without_force() {
        let home = tempfile::tempdir().unwrap();
        add_ref(home.path(), "before", "baseline");
        let (result, _) = fleet(home.path(), &["profile", "rm", "before"]).await;
        assert_refused(result, 4, BASELINE_REF);
        assert_eq!(names(home.path()), ["before"]);
    }

    fn orphan(home: &Path, text: &str) -> String {
        let store = store(home);
        let lock = store.lock().unwrap();
        let body = format!(r#"{{"claude_md":"{text}"}}"#);
        store
            .put(&lock, &Profile::from_json(body.as_bytes()).unwrap())
            .unwrap()
            .to_string()
    }

    fn object_exists(home: &Path, hash: &str) -> bool {
        root(home)
            .path()
            .join("objects")
            .join(format!("{hash}.json"))
            .exists()
    }

    #[tokio::test]
    async fn gc_removes_an_orphan_and_keeps_a_referenced_object() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        let kept = stored_hash(home.path(), "a");
        let gone = orphan(home.path(), "o");
        let (result, out) = fleet(home.path(), &["profile", "gc"]).await;
        result.unwrap();
        assert_eq!(out, format!("removed {gone}\n"));
        assert!(!object_exists(home.path(), &gone));
        assert!(object_exists(home.path(), &kept));
        assert_eq!(names(home.path()), ["a"]);
    }

    #[tokio::test]
    async fn gc_keeps_the_baseline() {
        let home = tempfile::tempdir().unwrap();
        add_ref(home.path(), "before", "baseline");
        let kept = stored_hash(home.path(), "before");
        let (result, out) = fleet(home.path(), &["profile", "gc"]).await;
        result.unwrap();
        assert_eq!(out, "");
        assert!(object_exists(home.path(), &kept));
    }

    #[tokio::test]
    async fn gc_keeps_objects_named_by_target_state() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        let active = orphan(home.path(), "p");
        let journal = orphan(home.path(), "j");
        let aside = orphan(home.path(), "s");
        let gone = orphan(home.path(), "o");
        point(home.path(), &dir, "a", &active);
        let state = active_path(
            root(home.path()).path(),
            &std::fs::canonicalize(&dir).unwrap(),
        );
        let state = state.parent().unwrap();
        put(
            state,
            "journal.json",
            format!(
                r#"{{"txn":"0a","name":"a","from":null,"to":"{journal}","phase":"staged","units":[],"settings_old":null,"manifest_old":false,"active_old":false}}"#
            )
            .as_bytes(),
        );
        put(
            state,
            "aside/0a/manifest.json",
            format!(r#"{{"hash":"{aside}"}}"#).as_bytes(),
        );
        let (result, out) = fleet(home.path(), &["profile", "gc"]).await;
        result.unwrap();
        assert_eq!(out, format!("removed {gone}\n"));
        for hash in [&active, &journal, &aside] {
            assert!(object_exists(home.path(), hash));
        }
        assert!(!object_exists(home.path(), &gone));
    }

    #[tokio::test]
    async fn gc_dry_run_lists_and_removes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let gone = orphan(home.path(), "o");
        let (result, out) = fleet(home.path(), &["profile", "gc", "--dry-run"]).await;
        result.unwrap();
        assert_eq!(out, format!("would remove {gone}\n"));
        assert!(object_exists(home.path(), &gone));
    }

    #[tokio::test]
    async fn gc_refuses_while_the_lock_is_held() {
        let home = tempfile::tempdir().unwrap();
        let gone = orphan(home.path(), "o");
        let held = store(home.path());
        let _lock = held.lock().unwrap();
        let (result, out) = fleet(home.path(), &["profile", "gc"]).await;
        assert_refused(result, 4, LOCK_HELD);
        assert_eq!(out, "");
        assert!(object_exists(home.path(), &gone));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gc_refuses_a_symlink_in_target_state() {
        let home = tempfile::tempdir().unwrap();
        let gone = orphan(home.path(), "o");
        let state = root(home.path()).path().join("targets").join("x");
        std::fs::create_dir_all(&state).unwrap();
        std::os::unix::fs::symlink(home.path(), state.join("active")).unwrap();
        let (result, out) = fleet(home.path(), &["profile", "gc"]).await;
        assert_refused(result, 5, TAMPERED);
        assert_eq!(out, "");
        assert!(object_exists(home.path(), &gone));
    }

    #[tokio::test]
    async fn rm_of_an_unknown_name_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let (result, _) = fleet(home.path(), &["profile", "rm", "nope"]).await;
        assert_refused(result, 1, UNKNOWN_REF);
    }

    #[tokio::test]
    async fn capture_of_an_existing_name_is_a_local_conflict() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        let before = stored(home.path(), "a").hash();
        put(&dir, "CLAUDE.md", b"two\n");
        let (result, _) = fleet(
            home.path(),
            &["profile", "capture", "a", "--target", arg(&dir)],
        )
        .await;
        assert_refused(result, 4, NAME_TAKEN);
        assert_eq!(stored(home.path(), "a").hash(), before);
    }

    #[tokio::test]
    async fn capture_of_unchanged_content_onto_its_own_name_is_a_local_conflict() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        let before = stored(home.path(), "a").hash();
        let (result, _) = fleet(
            home.path(),
            &["profile", "capture", "a", "--target", arg(&dir)],
        )
        .await;
        assert_refused(result, 4, NAME_TAKEN);
        assert_eq!(stored(home.path(), "a").hash(), before);
    }

    #[tokio::test]
    async fn capture_with_the_store_lock_held_is_a_local_conflict() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        let store = store(home.path());
        let lock = store.lock().unwrap();
        let (result, _) = fleet(
            home.path(),
            &["profile", "capture", "a", "--target", arg(&dir)],
        )
        .await;
        assert_refused(result, 4, LOCK_HELD);
        drop(lock);
        assert_eq!(names(home.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn capture_of_the_reserved_baseline_name_is_a_usage_error() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        for name in ["baseline", "Baseline", "BASELINE"] {
            let (result, _) = fleet(
                home.path(),
                &["profile", "capture", name, "--target", arg(&dir)],
            )
            .await;
            assert_refused(result, 2, RESERVED);
        }
        assert!(!root(home.path()).path().exists());
    }

    #[tokio::test]
    async fn hostile_ref_names_are_refused_before_any_read() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        let long = "a".repeat(65);
        for name in [
            "",
            "../x",
            "a/b",
            "a\\b",
            ".x",
            "-x",
            "a b",
            "a\nb",
            "a\r\nb",
            "a\u{85}b",
            "a\u{2028}b",
            "caf\u{e9}",
            "a:b",
            "a\0b",
            long.as_str(),
        ] {
            let args = ["profile", "capture", "--target", arg(&dir), "--", name];
            let (result, out) = fleet(home.path(), &args).await;
            assert_refused(result, 2, "profile store: invalid profile name");
            assert_eq!(out, "");
        }
        assert!(!root(home.path()).path().exists());
    }

    #[tokio::test]
    async fn a_target_that_is_missing_or_not_a_directory_is_refused() {
        let home = tempfile::tempdir().unwrap();
        put(home.path(), "file", b"x");
        for dir in ["missing", "file"] {
            let path = home.path().join(dir);
            let (result, _) = fleet(
                home.path(),
                &["profile", "capture", "a", "--target", arg(&path)],
            )
            .await;
            assert_refused(result, 1, NOT_DIR);
        }
        let empty = Cli::try_parse_from(["fleet", "profile", "capture", "a", "--target", ""]);
        assert!(empty.is_err());
    }

    #[tokio::test]
    async fn a_target_name_with_a_line_break_is_captured_and_never_printed() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("odd\nname");
        put(&dir, "CLAUDE.md", b"one\n");
        let (result, out) = fleet(
            home.path(),
            &["profile", "capture", "a", "--target", arg(&dir)],
        )
        .await;
        result.unwrap();
        assert!(!out.contains("odd"));
        assert_eq!(stored(home.path(), "a").claude_md.as_deref(), Some("one\n"));
    }

    #[tokio::test]
    async fn a_secret_caught_by_the_validator_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(
            home.path(),
            "token ghp_abcdefghijklmnopqrstuvwxyz0123456789\n",
        );
        assert_capture_refused(home.path(), &dir, 5, SECRET).await;
    }

    #[tokio::test]
    async fn a_secret_caught_only_by_the_redact_scan_is_refused_content() {
        let token = format!("fbx_{}", "0".repeat(64));
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), &format!("token {token}\n"));
        assert_capture_refused(home.path(), &dir, 5, SECRET).await;
    }

    #[tokio::test]
    async fn a_file_over_the_file_cap_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), &"a".repeat(fleet_core::MAX_FILE_BYTES + 1));
        assert_capture_refused(home.path(), &dir, 5, CAP).await;
    }

    #[tokio::test]
    async fn too_many_profile_files_are_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        for i in 0..=fleet_core::MAX_ENTRIES {
            put(&dir, &format!("fleet-ctx/f{i}.md"), b"x");
        }
        assert_capture_refused(home.path(), &dir, 5, CAP).await;
    }

    #[tokio::test]
    async fn too_many_target_entries_are_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        for i in 0..1100 {
            put(&dir, &format!("fleet-ctx/b{i}.bin"), &[0xff]);
        }
        assert_capture_refused(home.path(), &dir, 5, CAP).await;
    }

    #[tokio::test]
    async fn a_binary_file_over_the_file_cap_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        put(
            &dir,
            "fleet-ctx/big.bin",
            &vec![0xff; fleet_core::MAX_FILE_BYTES + 1],
        );
        assert_capture_refused(home.path(), &dir, 5, CAP).await;
    }

    #[tokio::test]
    async fn target_bytes_over_the_total_cap_are_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        let chunk = vec![0xff; fleet_core::MAX_FILE_BYTES];
        for i in 0..=(fleet_core::MAX_TOTAL_BYTES / fleet_core::MAX_FILE_BYTES) {
            put(&dir, &format!("fleet-ctx/b{i}.bin"), &chunk);
        }
        assert_capture_refused(home.path(), &dir, 5, CAP).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_inside_the_target_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        let elsewhere = home.path().join("elsewhere");
        put(&elsewhere, "s/SKILL.md", b"skill");
        std::os::unix::fs::symlink(&elsewhere, dir.join("skills")).unwrap();
        assert_capture_refused(home.path(), &dir, 5, SYMLINK).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_inside_the_target_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        std::fs::create_dir(dir.join("fleet-ctx")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(dir.join("fleet-ctx/pipe.md"))
            .status()
            .unwrap();
        assert!(made.success());
        assert_capture_refused(home.path(), &dir, 5, SYMLINK).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_settings_file_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        put(home.path(), "real.json", b"{}");
        std::os::unix::fs::symlink(home.path().join("real.json"), dir.join("settings.json"))
            .unwrap();
        assert_capture_refused(home.path(), &dir, 5, SYMLINK).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_target_root_that_is_a_symlink_is_a_local_conflict() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        let link = home.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert_capture_refused(home.path(), &link, 4, SYMLINK).await;
    }

    #[tokio::test]
    async fn settings_with_a_repeated_top_level_key_are_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        put(&dir, "settings.json", br#"{"model":"a","model":"b"}"#);
        assert_capture_refused(home.path(), &dir, 5, SETTINGS).await;
    }

    #[tokio::test]
    async fn settings_with_a_repeated_nested_key_are_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        put(
            &dir,
            "settings.json",
            br#"{"permissions":{"allow":[],"allow":["Read"]}}"#,
        );
        assert_capture_refused(home.path(), &dir, 5, SETTINGS).await;
    }

    #[tokio::test]
    async fn settings_that_are_not_an_object_are_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        put(&dir, "settings.json", b"[]");
        assert_capture_refused(home.path(), &dir, 5, SETTINGS).await;
    }

    #[tokio::test]
    async fn a_malformed_managed_block_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "x\n<!-- fleet-profile:begin -->\n");
        assert_capture_refused(home.path(), &dir, 5, MANAGED_BLOCK).await;
    }

    #[tokio::test]
    async fn a_profile_failing_validation_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        put(
            &dir,
            "settings.json",
            br#"{"permissions":{"allow":["mcp__x"]}}"#,
        );
        assert_capture_refused(home.path(), &dir, 5, INVALID).await;
    }

    #[tokio::test]
    async fn a_context_path_over_the_cap_once_placed_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        let max = fleet_core::MAX_COMPONENT_BYTES;
        let rest = format!(
            "{}/{}/{}/{}",
            "a".repeat(max),
            "b".repeat(max),
            "c".repeat(max),
            "d".repeat(fleet_core::MAX_PATH_BYTES - 3 * max - 3),
        );
        assert_eq!(rest.len(), fleet_core::MAX_PATH_BYTES);
        put(&dir, &format!("fleet-ctx/{rest}"), b"deep\n");
        assert_capture_refused(home.path(), &dir, 5, HOSTILE_PATH).await;
    }

    #[tokio::test]
    async fn a_tampered_active_pointer_is_refused_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        point(home.path(), &dir, "a", "not-a-hash");
        let (result, out) = fleet(home.path(), &["profile", "local", "--target", arg(&dir)]).await;
        assert_refused(result, 5, TAMPERED);
        assert_eq!(out, "");
    }

    #[tokio::test]
    async fn diff_without_names_and_no_active_ref_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        capture(home.path(), "a", &dir).await;
        let (result, out) = fleet(home.path(), &["profile", "diff", "--target", arg(&dir)]).await;
        assert_refused(result, 1, NO_ACTIVE);
        assert_eq!(out, "");
    }

    #[tokio::test]
    async fn every_spelling_of_a_target_resolves_to_one_target_id() {
        let home = tempfile::tempdir().unwrap();
        let dir = target(home.path(), "one\n");
        std::fs::create_dir(home.path().join("x")).unwrap();
        capture(home.path(), "a", &dir).await;
        activate(home.path(), &dir, "a");
        let rel = relative_to_cwd(&dir);
        let spellings = [
            format!("{}/", arg(&dir)),
            format!("{}/./t", arg(home.path())),
            format!("{}/x/../t", arg(home.path())),
            format!("{}//t", arg(home.path())),
            arg(&rel).to_owned(),
            format!("{}/", arg(&rel)),
        ];
        for spelling in &spellings {
            let (result, out) =
                fleet(home.path(), &["profile", "local", "--target", spelling]).await;
            result.unwrap();
            assert!(out.starts_with("* a "), "{spelling}: {out}");
        }
    }

    #[tokio::test]
    async fn a_non_ascii_target_name_is_captured_and_never_printed() {
        let home = tempfile::tempdir().unwrap();
        for (i, name) in ["caf\u{e9}", "a\u{2028}b", "a\u{85}b", "a\\b", " lead"]
            .iter()
            .enumerate()
        {
            let dir = home.path().join(name);
            put(&dir, "CLAUDE.md", b"one\n");
            let ref_name = format!("r{i}");
            let (result, out) = fleet(
                home.path(),
                &["profile", "capture", &ref_name, "--target", arg(&dir)],
            )
            .await;
            result.unwrap();
            assert_eq!(out.lines().count(), 1, "{out}");
            assert!(out.starts_with(&format!("captured {ref_name} ")), "{out}");
        }
    }

    fn snap(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    out.insert(path.clone(), Vec::new());
                    stack.push(path);
                } else {
                    out.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        out
    }

    async fn source(home: &Path, name: &str, text: &str) {
        let dir = home.join(format!("src-{name}"));
        put(&dir, "CLAUDE.md", text.as_bytes());
        put(&dir, "skills/alpha/SKILL.md", b"alpha skill\n");
        capture(home, name, &dir).await;
    }

    fn live(home: &Path) -> PathBuf {
        let dir = home.join("live");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn use_ok(home: &Path, dir: &Path, extra: &[&str]) -> String {
        let mut args = vec!["profile", "use"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--target", arg(dir)]);
        let (result, out) = fleet(home, &args).await;
        result.unwrap();
        out
    }

    async fn applied_one(home: &Path) -> PathBuf {
        source(home, "one", "one\n").await;
        source(home, "two", "two\n").await;
        let dir = live(home);
        use_ok(home, &dir, &["one"]).await;
        dir
    }

    fn read(dir: &Path, rel: &str) -> String {
        std::fs::read_to_string(dir.join(rel)).unwrap()
    }

    #[tokio::test]
    async fn use_applies_a_clean_switch_and_current_reports_it() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        let out = use_ok(home.path(), &dir, &["two"]).await;
        let hash = stored_hash(home.path(), "two");
        assert_eq!(out, format!("using two {hash}\n"));
        assert_eq!(read(&dir, "CLAUDE.md"), "two\n");
        let (result, out) =
            fleet(home.path(), &["profile", "current", "--target", arg(&dir)]).await;
        result.unwrap();
        assert_eq!(
            out,
            format!("ref: two\nhash: {hash}\norigin: local\nprovenance: capture\ndrift: none\n")
        );
    }

    #[tokio::test]
    async fn current_lists_drifted_paths_and_never_their_content() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        put(&dir, "CLAUDE.md", b"edited-secret-words\n");
        put(&dir, "skills/alpha/a\u{2028}b.md", b"x\n");
        let (result, out) =
            fleet(home.path(), &["profile", "current", "--target", arg(&dir)]).await;
        result.unwrap();
        assert!(out.contains("drift: CLAUDE.md\n"), "{out}");
        assert_eq!(
            out.lines().filter(|l| l.starts_with("drift: ")).count(),
            2,
            "{out}"
        );
        assert!(!out.contains("edited-secret-words"), "{out}");
        assert!(!out.contains('\u{2028}'), "{out}");
    }

    #[tokio::test]
    async fn current_without_an_active_ref_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let dir = live(home.path());
        let (result, out) =
            fleet(home.path(), &["profile", "current", "--target", arg(&dir)]).await;
        assert_refused(result, 1, NO_ACTIVE);
        assert_eq!(out, "");
    }

    #[tokio::test]
    async fn use_on_drift_exits_4_names_the_paths_and_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        put(&dir, "CLAUDE.md", b"edited\n");
        let before = snap(home.path());
        let (result, out) = fleet(
            home.path(),
            &["profile", "use", "two", "--target", arg(&dir)],
        )
        .await;
        assert_refused(result, 4, DRIFT);
        assert_eq!(out, "drift: CLAUDE.md\n");
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn capture_drift_stores_the_live_state_then_switches() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        put(&dir, "CLAUDE.md", b"edited\n");
        let out = use_ok(home.path(), &dir, &["two", "--capture-drift", "kept"]).await;
        let kept = stored(home.path(), "kept");
        assert_eq!(kept.claude_md.as_deref(), Some("edited\n"));
        assert_eq!(kept.skills.len(), 1);
        assert_eq!(
            out,
            format!(
                "captured kept {}\nusing two {}\n",
                stored_hash(home.path(), "kept"),
                stored_hash(home.path(), "two")
            )
        );
        assert_eq!(read(&dir, "CLAUDE.md"), "two\n");
    }

    #[tokio::test]
    async fn capture_drift_under_the_reserved_name_is_a_usage_error() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        put(&dir, "CLAUDE.md", b"edited\n");
        let before = snap(home.path());
        let (result, _) = fleet(
            home.path(),
            &[
                "profile",
                "use",
                "two",
                "--capture-drift",
                "Baseline",
                "--target",
                arg(&dir),
            ],
        )
        .await;
        assert_refused(result, 2, RESERVED);
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn discard_drift_restores_the_target() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        put(&dir, "CLAUDE.md", b"edited\n");
        put(&dir, "skills/alpha/extra.md", b"x\n");
        use_ok(home.path(), &dir, &["one", "--discard-drift"]).await;
        assert_eq!(read(&dir, "CLAUDE.md"), "one\n");
        assert!(!dir.join("skills/alpha/extra.md").exists());
        let (result, out) =
            fleet(home.path(), &["profile", "current", "--target", arg(&dir)]).await;
        result.unwrap();
        assert!(out.ends_with("drift: none\n"), "{out}");
    }

    #[tokio::test]
    async fn capture_drift_refuses_a_secret_in_the_live_state_and_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        put(
            &dir,
            "CLAUDE.md",
            format!("token fbx_{}\n", "0".repeat(64)).as_bytes(),
        );
        let before = snap(home.path());
        let (result, out) = fleet(
            home.path(),
            &[
                "profile",
                "use",
                "two",
                "--capture-drift",
                "kept",
                "--target",
                arg(&dir),
            ],
        )
        .await;
        assert_refused(result, 5, SECRET);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn an_identical_earlier_baseline_lets_the_first_switch_proceed_without_a_new_ref() {
        let home = tempfile::tempdir().unwrap();
        source(home.path(), "one", "one\n").await;
        let dir = live(home.path());
        put(&dir, "skills/alpha/SKILL.md", b"mine\n");
        use_ok(home.path(), &dir, &["one"]).await;
        let refs = store(home.path()).read_refs().unwrap();
        std::fs::remove_dir_all(store(home.path()).root().join("targets")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        put(&dir, "skills/alpha/SKILL.md", b"mine\n");
        let out = use_ok(home.path(), &dir, &["one"]).await;
        assert!(out.starts_with("using one "), "{out}");
        assert_eq!(store(home.path()).read_refs().unwrap(), refs);
        assert_eq!(read(&dir, "skills/alpha/SKILL.md"), "alpha skill\n");
    }

    #[test]
    fn both_drift_flags_are_refused_by_the_parser() {
        let err = Cli::try_parse_from([
            "fleet",
            "profile",
            "use",
            "two",
            "--capture-drift",
            "kept",
            "--discard-drift",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[tokio::test]
    async fn a_foreign_ref_needs_trust_and_without_it_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let dir = live(home.path());
        add_ref(home.path(), "theirs", "server=x owner=y name=z version=1");
        let before = snap(home.path());
        let (result, out) = fleet(
            home.path(),
            &["profile", "use", "theirs", "--target", arg(&dir)],
        )
        .await;
        assert_refused(result, 5, FOREIGN);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn a_foreign_ref_with_trust_is_shown_then_applied() {
        let home = tempfile::tempdir().unwrap();
        let dir = live(home.path());
        add_ref(home.path(), "theirs", "server=x owner=y name=z version=1");
        let out = use_ok(home.path(), &dir, &["theirs", "--trust"]).await;
        assert!(out.contains("+++ theirs"), "{out}");
        assert!(
            out.ends_with(&format!(
                "using theirs {}\n",
                stored_hash(home.path(), "theirs")
            )),
            "{out}"
        );
        assert_eq!(read(&dir, "CLAUDE.md"), "b");
    }

    async fn frontmatter_needs_trust(path: &str, text: &str, message: &str) {
        let home = tempfile::tempdir().unwrap();
        let src = home.path().join("src-grant");
        put(&src, "CLAUDE.md", b"one\n");
        put(&src, path, text.as_bytes());
        capture(home.path(), "granting", &src).await;
        let dir = live(home.path());
        let before = snap(home.path());
        let (result, out) = fleet(
            home.path(),
            &["profile", "use", "granting", "--target", arg(&dir)],
        )
        .await;
        assert_refused(result, 5, message);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
        use_ok(home.path(), &dir, &["granting", "--trust"]).await;
        assert_eq!(read(&dir, path), text);
    }

    #[tokio::test]
    async fn skill_allowed_tools_frontmatter_needs_trust() {
        frontmatter_needs_trust(
            "skills/alpha/SKILL.md",
            "---\nname: alpha\nallowed-tools: Bash\n---\nbody\n",
            ALLOWED_TOOLS_NEEDS_TRUST,
        )
        .await;
    }

    #[tokio::test]
    async fn agent_permission_mode_frontmatter_needs_trust() {
        frontmatter_needs_trust(
            "agents/planner.md",
            "---\nname: planner\nPermission_Mode: bypassPermissions\n---\nplan\n",
            PERMISSION_MODE_NEEDS_TRUST,
        )
        .await;
    }

    #[tokio::test]
    async fn skill_hooks_frontmatter_needs_trust() {
        frontmatter_needs_trust(
            "skills/alpha/SKILL.md",
            "---\nname: alpha\n\"hooks\":\n  Stop: []\n---\nbody\n",
            HOOKS_NEEDS_TRUST,
        )
        .await;
    }

    #[tokio::test]
    async fn agent_hooks_frontmatter_needs_trust() {
        frontmatter_needs_trust(
            "agents/planner.md",
            "---\r\nname: planner\r\nmeta:\r\n  hooks: {}\r\n---\r\nplan\r\n",
            HOOKS_NEEDS_TRUST,
        )
        .await;
    }

    #[tokio::test]
    async fn unreadable_frontmatter_key_needs_trust() {
        frontmatter_needs_trust(
            "skills/alpha/SKILL.md",
            "---\n\"a\\x2db\": [\n---\nbody\n",
            FRONTMATTER_NEEDS_TRUST,
        )
        .await;
    }

    #[tokio::test]
    async fn frontmatter_without_grants_applies_without_trust() {
        let home = tempfile::tempdir().unwrap();
        let src = home.path().join("src-plain");
        let skill = "---\nname: alpha\ndescription: runs hooks\n---\nhooks: x\n";
        let agent = "---\nname: planner\ntools: Read\n---\nplan\n";
        put(&src, "CLAUDE.md", b"one\n");
        put(&src, "skills/alpha/SKILL.md", skill.as_bytes());
        put(&src, "agents/planner.md", agent.as_bytes());
        capture(home.path(), "plain", &src).await;
        let dir = live(home.path());
        use_ok(home.path(), &dir, &["plain"]).await;
        assert_eq!(read(&dir, "skills/alpha/SKILL.md"), skill);
        assert_eq!(read(&dir, "agents/planner.md"), agent);
    }

    #[tokio::test]
    async fn allow_rules_need_trust_even_on_a_local_ref() {
        let home = tempfile::tempdir().unwrap();
        let src = home.path().join("src-allow");
        put(&src, "CLAUDE.md", b"one\n");
        put(
            &src,
            "settings.json",
            br#"{"permissions":{"allow":["Bash(ls)"]}}"#,
        );
        capture(home.path(), "allowing", &src).await;
        let dir = live(home.path());
        let before = snap(home.path());
        let (result, out) = fleet(
            home.path(),
            &["profile", "use", "allowing", "--target", arg(&dir)],
        )
        .await;
        assert_refused(result, 5, ALLOW_NEEDS_TRUST);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
        use_ok(home.path(), &dir, &["allowing", "--trust"]).await;
        assert!(read(&dir, "settings.json").contains("Bash(ls)"));
    }

    #[tokio::test]
    async fn dry_run_writes_nothing_and_prints_the_plan() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        put(&dir, "CLAUDE.md", b"edited\n");
        let before = snap(home.path());
        let out = use_ok(
            home.path(),
            &dir,
            &["two", "--dry-run", "--capture-drift", "kept"],
        )
        .await;
        assert_eq!(
            out,
            format!(
                "drift: CLAUDE.md\nwould capture kept\nwould use two {}\n",
                stored_hash(home.path(), "two")
            )
        );
        assert_eq!(snap(home.path()), before);
        let fresh = home.path().join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let before = snap(home.path());
        let out = use_ok(home.path(), &fresh, &["one", "--dry-run"]).await;
        assert!(out.starts_with("would capture a baseline\n"), "{out}");
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn use_with_the_store_lock_held_exits_4_and_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        source(home.path(), "one", "one\n").await;
        let dir = live(home.path());
        let held = store(home.path());
        let lock = held.lock().unwrap();
        let before = snap(home.path());
        let (result, out) = fleet(
            home.path(),
            &["profile", "use", "one", "--target", arg(&dir)],
        )
        .await;
        assert_refused(result, 4, LOCK_HELD);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
        drop(lock);
        use_ok(home.path(), &dir, &["one"]).await;
    }

    #[tokio::test]
    async fn restore_applies_the_baseline() {
        let home = tempfile::tempdir().unwrap();
        source(home.path(), "one", "one\n").await;
        let dir = live(home.path());
        put(&dir, "CLAUDE.md", b"one\n");
        put(&dir, "skills/alpha/SKILL.md", b"mine\n");
        use_ok(home.path(), &dir, &["one"]).await;
        assert_eq!(read(&dir, "skills/alpha/SKILL.md"), "alpha skill\n");
        let (result, out) =
            fleet(home.path(), &["profile", "restore", "--target", arg(&dir)]).await;
        result.unwrap();
        assert!(out.starts_with("using baseline "), "{out}");
        assert_eq!(read(&dir, "skills/alpha/SKILL.md"), "mine\n");
        assert_eq!(read(&dir, "CLAUDE.md"), "one\n");
    }

    #[tokio::test]
    async fn restore_without_a_baseline_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let dir = live(home.path());
        let (result, out) =
            fleet(home.path(), &["profile", "restore", "--target", arg(&dir)]).await;
        assert_refused(result, 1, NO_BASELINE);
        assert_eq!(out, "");
    }

    struct CrashFs {
        real: RealFs,
        calls: std::cell::Cell<usize>,
        crash_at: usize,
    }

    impl CrashFs {
        fn step(&self) -> std::io::Result<()> {
            let n = self.calls.get();
            self.calls.set(n + 1);
            if n >= self.crash_at {
                return Err(std::io::Error::other("injected crash"));
            }
            Ok(())
        }
    }

    impl Fs for CrashFs {
        fn entry(&self, path: &Path) -> std::io::Result<Entry> {
            self.real.entry(path)
        }
        fn list(&self, path: &Path, cap: usize) -> std::io::Result<Vec<String>> {
            self.real.list(path, cap)
        }
        fn read(&self, path: &Path, cap: usize) -> std::io::Result<Vec<u8>> {
            self.real.read(path, cap)
        }
        fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
            self.real.canonicalize(path)
        }
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.create_dir_all(path)
        }
        fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
            self.step()?;
            self.real.write(path, bytes)
        }
        fn copy_mode(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.copy_mode(from, to)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.rename(from, to)
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.remove_dir_all(path)
        }
        fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.sync_dir(path)
        }
    }

    const MAX_CRASH_STEPS: usize = 200;

    async fn interrupted(committed: bool) -> Option<(tempfile::TempDir, PathBuf)> {
        for crash_at in 0..MAX_CRASH_STEPS {
            let home = tempfile::tempdir().unwrap();
            let dir = applied_one(home.path()).await;
            let target = std::fs::canonicalize(&dir).unwrap();
            let opened = store(home.path());
            let lock = opened.lock().unwrap();
            let fs = CrashFs {
                real: RealFs,
                calls: std::cell::Cell::new(0),
                crash_at,
            };
            let two = RefName::new("two").unwrap();
            let result = switch(&fs, &opened, &lock, &target, &two, Trust::Untrusted);
            let journal =
                active_path(root(home.path()).path(), &target).with_file_name("journal.json");
            let text = std::fs::read_to_string(&journal).unwrap_or_default();
            let found = if committed {
                result.is_ok() && text.contains("committed")
            } else {
                result.is_err() && text.contains("staged")
            };
            if found {
                drop(lock);
                return Some((home, dir));
            }
        }
        None
    }

    async fn half_switched() -> Option<(tempfile::TempDir, PathBuf)> {
        for crash_at in 0..MAX_CRASH_STEPS {
            let home = tempfile::tempdir().unwrap();
            let dir = applied_one(home.path()).await;
            let target = std::fs::canonicalize(&dir).unwrap();
            let opened = store(home.path());
            let lock = opened.lock().unwrap();
            let fs = CrashFs {
                real: RealFs,
                calls: std::cell::Cell::new(0),
                crash_at,
            };
            let two = RefName::new("two").unwrap();
            let result = switch(&fs, &opened, &lock, &target, &two, Trust::Untrusted);
            let staged = std::fs::read_to_string(journal_of(home.path(), &dir))
                .is_ok_and(|text| text.contains("staged"));
            let moved = std::fs::read_to_string(dir.join("CLAUDE.md")).ok() != Some("one\n".into());
            if result.is_err() && staged && moved {
                drop(lock);
                return Some((home, dir));
            }
        }
        None
    }

    fn journal_of(home: &Path, dir: &Path) -> PathBuf {
        let target = std::fs::canonicalize(dir).unwrap();
        active_path(root(home).path(), &target).with_file_name("journal.json")
    }

    fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    out.push((path.clone(), Vec::new()));
                    stack.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    out.push((path, bytes));
                }
            }
        }
        out.sort();
        out
    }

    #[tokio::test]
    async fn capture_recovers_a_half_switched_target_first() {
        let (home, dir) = half_switched().await.unwrap();
        let (result, _) = fleet(
            home.path(),
            &["profile", "capture", "kept", "--target", arg(&dir)],
        )
        .await;
        result.unwrap();
        assert!(!journal_of(home.path(), &dir).exists());
        assert_eq!(read(&dir, "CLAUDE.md"), "one\n");
        assert_eq!(
            stored(home.path(), "kept").claude_md.as_deref(),
            Some("one\n")
        );
    }

    #[tokio::test]
    async fn rm_recovers_a_half_switched_target_first() {
        let (home, dir) = half_switched().await.unwrap();
        let (result, out) = fleet(home.path(), &["profile", "rm", "two"]).await;
        result.unwrap();
        assert_eq!(out, "removed two\n");
        assert!(!journal_of(home.path(), &dir).exists());
        assert_eq!(read(&dir, "CLAUDE.md"), "one\n");
    }

    #[tokio::test]
    async fn gc_recovers_a_half_switched_target_first() {
        let (home, dir) = half_switched().await.unwrap();
        let (result, _) = fleet(home.path(), &["profile", "gc"]).await;
        result.unwrap();
        assert!(!journal_of(home.path(), &dir).exists());
        assert_eq!(read(&dir, "CLAUDE.md"), "one\n");
    }

    #[tokio::test]
    async fn rm_dry_run_leaves_the_store_unchanged() {
        let (home, dir) = half_switched().await.unwrap();
        let before = (snapshot(&dir), snapshot(root(home.path()).path()));
        let (result, out) = fleet(home.path(), &["profile", "rm", "two", "--dry-run"]).await;
        result.unwrap();
        assert_eq!(out, "would remove two\n");
        assert_eq!((snapshot(&dir), snapshot(root(home.path()).path())), before);
    }

    #[tokio::test]
    async fn recover_dry_run_leaves_the_store_unchanged() {
        let (home, dir) = half_switched().await.unwrap();
        let before = (snapshot(&dir), snapshot(root(home.path()).path()));
        let (result, out) = fleet(
            home.path(),
            &["profile", "recover", "--dry-run", "--target", arg(&dir)],
        )
        .await;
        result.unwrap();
        assert_eq!(out, "would recover: roll back\n");
        assert_eq!((snapshot(&dir), snapshot(root(home.path()).path())), before);
    }

    async fn recover_out(home: &Path, dir: &Path) -> String {
        let (result, out) = fleet(home, &["profile", "recover", "--target", arg(dir)]).await;
        result.unwrap();
        out
    }

    #[tokio::test]
    async fn recover_with_no_journal_does_nothing() {
        let home = tempfile::tempdir().unwrap();
        let dir = applied_one(home.path()).await;
        assert_eq!(recover_out(home.path(), &dir).await, "recovered: nothing\n");
    }

    #[tokio::test]
    async fn recover_rolls_a_staged_switch_back() {
        let (home, dir) = interrupted(false).await.unwrap();
        assert_eq!(
            recover_out(home.path(), &dir).await,
            "recovered: rolled back\n"
        );
        assert_eq!(read(&dir, "CLAUDE.md"), "one\n");
        assert_eq!(recover_out(home.path(), &dir).await, "recovered: nothing\n");
    }

    #[tokio::test]
    async fn recover_rolls_a_committed_switch_forward() {
        let (home, dir) = interrupted(true).await.unwrap();
        assert_eq!(
            recover_out(home.path(), &dir).await,
            "recovered: rolled forward\n"
        );
        assert_eq!(read(&dir, "CLAUDE.md"), "two\n");
        assert_eq!(recover_out(home.path(), &dir).await, "recovered: nothing\n");
    }

    #[tokio::test]
    async fn recover_with_the_store_lock_held_exits_4() {
        let (home, dir) = interrupted(false).await.unwrap();
        let held = store(home.path());
        let _lock = held.lock().unwrap();
        let (result, out) =
            fleet(home.path(), &["profile", "recover", "--target", arg(&dir)]).await;
        assert_refused(result, 4, LOCK_HELD);
        assert_eq!(out, "");
        assert_eq!(read(&dir, "CLAUDE.md"), "one\n");
    }
}
