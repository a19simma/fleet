//! `FleetProfiles.ListInlineContent`: a stored admin lists the inline skills, context files,
//! subagents and tools of every latest Profile version; every other caller gets one fixed
//! refusal. The tests call the handler with a [`Caller`] extension, drive
//! [`BearerAuth::resolve`] for the token classes and shrink the limits through
//! [`inline_review::list_with`]. They need a Postgres superuser URL in `DATABASE_URL`.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code asserts by panicking"
)]

use fleet_core::BoxName;
use fleet_proto::v1::fleet_profiles_server::FleetProfiles;
use fleet_proto::v1::{
    InlineContentFile, InlineContentItem, InlineContentKind, InlineProfileContent,
    ListInlineContentReply, ListInlineContentRequest,
};
use fleet_proto::{ERR_INLINE_CONTENT_ADMIN_ONLY, ERR_INLINE_CONTENT_PAGE_TOKEN};
use fleet_server::auth::{BearerAuth, BoxCaller, Caller};
use fleet_server::config::Token;
use fleet_server::cred::users::{BoxTokenLabel, BoxTokenTtl, Users};
use fleet_server::inline_review::{self, Limits};
use fleet_server::service::FleetService;
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::{Code, Request, Status};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const PATH: &str = "/fleet.v1.FleetProfiles/ListInlineContent";
const SKILL: &str =
    r#"{"skills":[{"name":"lint","files":[{"path":"SKILL.md","text":"run the linter"}]}]}"#;
const CONTEXT: &str = r#"{"context_files":[{"path":"docs/style.md","text":"be terse"}]}"#;
const SUBAGENT: &str = r#"{"subagents":[{"name":"reviewer","body":"review the diff"}]}"#;
const TOOL: &str = r#"{"tools":[{"name":"node","version":"20.11.1"}]}"#;
const PLAIN: &str = r#"{"claude_md":"no inline content here","model":"opus"}"#;

struct World {
    svc: FleetService,
    pool: PgPool,
    alice: i64,
    admin: i64,
}

async fn user(pool: &PgPool, name: &str, is_admin: bool) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username, is_admin) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(is_admin)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn world(pool: PgPool) -> World {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let alice = user(&pool, "alice", false).await;
    let admin = user(&pool, "root", true).await;
    World {
        svc: FleetService::new(store),
        pool,
        alice,
        admin,
    }
}

async fn save(pool: &PgPool, owner: i64, name: &str, json: &str) -> String {
    let profile = fleet_core::Profile::from_stored_json(json.as_bytes()).unwrap();
    let canonical = profile.canonical_json();
    let hash = profile.hash();
    sqlx::query(
        "INSERT INTO profile_blob (hash, content, size) VALUES ($1, $2, $3) \
         ON CONFLICT (hash) DO NOTHING",
    )
    .bind(hash.as_bytes().as_slice())
    .bind(canonical.as_slice())
    .bind(i32::try_from(canonical.len()).unwrap())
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
    sqlx::query(
        "INSERT INTO profile_version (profile_id, version, hash) \
         SELECT p.id, COALESCE(MAX(v.version), 0) + 1, $3 FROM profile p \
         LEFT JOIN profile_version v ON v.profile_id = p.id \
         WHERE p.owner_user_id = $1 AND p.name = $2 GROUP BY p.id",
    )
    .bind(owner)
    .bind(name)
    .bind(hash.as_bytes().as_slice())
    .execute(pool)
    .await
    .unwrap();
    hash.to_string()
}

fn request(
    caller: Option<Caller>,
    body: ListInlineContentRequest,
) -> Request<ListInlineContentRequest> {
    let mut request = Request::new(body);
    if let Some(caller) = caller {
        request.extensions_mut().insert(caller);
    }
    request
}

const fn caller(user_id: i64, is_admin: bool) -> Caller {
    Caller { user_id, is_admin }
}

async fn call(
    w: &World,
    caller: Option<Caller>,
    body: ListInlineContentRequest,
) -> Result<ListInlineContentReply, Status> {
    w.svc
        .list_inline_content(request(caller, body))
        .await
        .map(tonic::Response::into_inner)
}

async fn as_admin(w: &World, body: ListInlineContentRequest) -> ListInlineContentReply {
    call(w, Some(caller(w.admin, true)), body).await.unwrap()
}

fn bodies() -> ListInlineContentRequest {
    ListInlineContentRequest {
        include_bodies: true,
        ..ListInlineContentRequest::default()
    }
}

fn assert_refused(result: Result<ListInlineContentReply, Status>) {
    let status = result.unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied, "{status:?}");
    assert_eq!(status.message(), ERR_INLINE_CONTENT_ADMIN_ONLY);
}

fn auth(users: &Users) -> BearerAuth {
    BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(users.clone())
}

fn bearer(token: &str) -> Vec<u8> {
    format!("Bearer {token}").into_bytes()
}

fn file(path: &str, body: &str, with_body: bool) -> InlineContentFile {
    InlineContentFile {
        path: path.to_owned(),
        size: u64::try_from(body.len()).unwrap(),
        body: with_body.then(|| body.to_owned()),
    }
}

fn item(kind: InlineContentKind, name: &str, files: Vec<InlineContentFile>) -> InlineContentItem {
    InlineContentItem {
        kind: kind.into(),
        name: name.to_owned(),
        files,
        version: String::new(),
    }
}

async fn only_profile(
    w: &World,
    json: &str,
    body: ListInlineContentRequest,
) -> InlineProfileContent {
    let hash = save(&w.pool, w.alice, "p", json).await;
    let mut got = as_admin(w, body).await;
    assert_eq!(got.profiles.len(), 1, "{got:?}");
    assert_eq!(got.next_page_token, "");
    let profile = got.profiles.remove(0);
    assert_eq!(profile.owner, "alice");
    assert_eq!(profile.profile, "p");
    assert_eq!(profile.version, 1);
    assert_eq!(profile.hash, hash);
    assert!(!profile.bodies_withheld);
    profile
}

#[sqlx::test]
async fn an_admin_lists_an_inline_skill(pool: PgPool) {
    let w = world(pool).await;
    let got = only_profile(&w, SKILL, bodies()).await;
    assert_eq!(
        got.items,
        vec![item(
            InlineContentKind::Skill,
            "lint",
            vec![file("SKILL.md", "run the linter", true)]
        )]
    );
}

#[sqlx::test]
async fn an_admin_lists_an_inline_context_file(pool: PgPool) {
    let w = world(pool).await;
    let got = only_profile(&w, CONTEXT, bodies()).await;
    assert_eq!(
        got.items,
        vec![item(
            InlineContentKind::Context,
            "docs/style.md",
            vec![file("docs/style.md", "be terse", true)]
        )]
    );
}

#[sqlx::test]
async fn an_admin_lists_an_inline_subagent(pool: PgPool) {
    let w = world(pool).await;
    let got = only_profile(&w, SUBAGENT, bodies()).await;
    assert_eq!(
        got.items,
        vec![item(
            InlineContentKind::Subagent,
            "reviewer",
            vec![file("agents/reviewer.md", "review the diff", true)]
        )]
    );
}

#[sqlx::test]
async fn an_admin_lists_an_inline_tool_with_its_version(pool: PgPool) {
    let w = world(pool).await;
    let got = only_profile(&w, TOOL, bodies()).await;
    assert_eq!(
        got.items,
        vec![InlineContentItem {
            kind: InlineContentKind::Tool.into(),
            name: "node".to_owned(),
            files: Vec::new(),
            version: "20.11.1".to_owned(),
        }]
    );
}

#[sqlx::test]
async fn bodies_are_left_out_unless_asked_for(pool: PgPool) {
    let w = world(pool).await;
    let got = only_profile(&w, SKILL, ListInlineContentRequest::default()).await;
    assert_eq!(
        got.items,
        vec![item(
            InlineContentKind::Skill,
            "lint",
            vec![file("SKILL.md", "run the linter", false)]
        )]
    );
}

#[sqlx::test]
async fn a_non_admin_is_refused(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "p", SKILL).await;
    assert_refused(call(&w, Some(caller(w.alice, false)), bodies()).await);
}

#[sqlx::test]
async fn a_non_admin_claiming_admin_on_the_request_is_refused(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "p", SKILL).await;
    assert_refused(call(&w, Some(caller(w.alice, true)), bodies()).await);
}

#[sqlx::test]
async fn an_unknown_user_claiming_admin_is_refused(pool: PgPool) {
    let w = world(pool).await;
    assert_refused(call(&w, Some(caller(w.admin + 1000, true)), bodies()).await);
}

#[sqlx::test]
async fn a_box_token_is_refused(pool: PgPool) {
    let w = world(pool).await;
    let users = Users::new(w.pool.clone());
    let name = BoxName::new(&format!("box-{}", 1)).unwrap();
    let token = users
        .issue_box_token(
            w.admin,
            &name,
            &BoxTokenLabel::new("t").unwrap(),
            BoxTokenTtl::default(),
        )
        .await
        .unwrap();
    let token = String::from_utf8(token.token.expose().to_vec()).unwrap();
    let err = auth(&users)
        .resolve(PATH, Some(&bearer(&token)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(err.message(), "bearer token not valid for this service");
    let err = auth(&users)
        .resolve(PATH, Some(&bearer(BOX)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    let mut request = request(None, bodies());
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id: w.admin,
        box_name: name.as_str().to_owned(),
    });
    let status = w.svc.list_inline_content(request).await.unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied);
    assert_eq!(status.message(), ERR_INLINE_CONTENT_ADMIN_ONLY);
}

#[sqlx::test]
async fn the_static_client_token_reads_as_bootstrap_and_is_refused(pool: PgPool) {
    let w = world(pool).await;
    let users = Users::new(w.pool.clone());
    let resolved = auth(&users)
        .resolve(PATH, Some(&bearer(CLIENT)))
        .await
        .unwrap();
    assert_refused(call(&w, resolved.caller, bodies()).await);
}

#[sqlx::test]
async fn no_auth_is_refused(pool: PgPool) {
    let w = world(pool).await;
    let users = Users::new(w.pool.clone());
    let err = auth(&users).resolve(PATH, None).await.unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
    assert_refused(call(&w, None, bodies()).await);
}

#[sqlx::test]
async fn only_the_latest_version_is_listed(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "p", SKILL).await;
    let hash = save(&w.pool, w.alice, "p", SUBAGENT).await;
    let got = as_admin(&w, bodies()).await;
    assert_eq!(got.profiles.len(), 1);
    assert_eq!(got.profiles[0].version, 2);
    assert_eq!(got.profiles[0].hash, hash);
    assert_eq!(got.profiles[0].items.len(), 1);
    assert_eq!(got.profiles[0].items[0].name, "reviewer");
}

#[sqlx::test]
async fn a_profile_without_inline_content_is_left_out(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "plain", PLAIN).await;
    save(&w.pool, w.alice, "rich", SKILL).await;
    save(&w.pool, w.alice, "dropped", SKILL).await;
    save(&w.pool, w.alice, "dropped", PLAIN).await;
    let got = as_admin(&w, bodies()).await;
    let names: Vec<&str> = got.profiles.iter().map(|p| p.profile.as_str()).collect();
    assert_eq!(names, vec!["rich"]);
}

async fn walk(w: &World, limits: Limits, limit: u32) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut token = String::new();
    for _ in 0..20 {
        let reply = inline_review::list_with(
            &w.pool,
            Some(w.admin),
            &ListInlineContentRequest {
                limit,
                page_token: token,
                include_bodies: true,
            },
            limits,
        )
        .await
        .unwrap();
        pages.push(reply.profiles.iter().map(|p| p.profile.clone()).collect());
        if reply.next_page_token.is_empty() {
            return pages;
        }
        token = reply.next_page_token;
    }
    panic!("paging did not end");
}

#[sqlx::test]
async fn paging_walks_every_profile_once(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "a", SKILL).await;
    save(&w.pool, w.alice, "b", PLAIN).await;
    save(&w.pool, w.admin, "c", TOOL).await;
    save(&w.pool, w.alice, "d", CONTEXT).await;
    let pages = walk(&w, Limits::default(), 2).await;
    assert_eq!(pages.concat(), vec!["a", "c", "d"]);
    assert_eq!(pages[0], vec!["a", "c"]);
}

#[sqlx::test]
async fn a_limit_over_the_cap_is_cut_to_the_cap(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "a", SKILL).await;
    save(&w.pool, w.alice, "b", SKILL).await;
    save(&w.pool, w.alice, "c", SKILL).await;
    let limits = Limits {
        max_page: 2,
        ..Limits::default()
    };
    let pages = walk(&w, limits, 3).await;
    assert_eq!(pages[0], vec!["a", "b"]);
    assert_eq!(pages.concat(), vec!["a", "b", "c"]);
    let pages = walk(&w, limits, 0).await;
    assert_eq!(pages[0], vec!["a", "b"]);
}

#[test]
fn the_default_limits_are_the_named_constants() {
    let limits = Limits::default();
    assert_eq!(limits.max_page, inline_review::MAX_PAGE);
    assert_eq!(limits.max_body_bytes, inline_review::MAX_REPLY_BODY_BYTES);
    assert_eq!(limits.max_scan_rows, inline_review::MAX_SCAN_ROWS);
    const { assert!(inline_review::DEFAULT_PAGE <= inline_review::MAX_PAGE) };
    const { assert!(inline_review::MAX_REPLY_BODY_BYTES < fleet_server::service::MAX_MESSAGE_BYTES) };
}

#[sqlx::test]
async fn the_body_bytes_bound_ends_the_page_early(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "a", SKILL).await;
    save(&w.pool, w.alice, "b", SUBAGENT).await;
    let both = "run the linter".len() + "review the diff".len();
    let limits = Limits {
        max_body_bytes: both - 1,
        ..Limits::default()
    };
    let pages = walk(&w, limits, 10).await;
    assert_eq!(pages[0], vec!["a"]);
    assert_eq!(pages.concat(), vec!["a", "b"]);
    let limits = Limits {
        max_body_bytes: both,
        ..Limits::default()
    };
    let pages = walk(&w, limits, 10).await;
    assert_eq!(pages[0], vec!["a", "b"]);
}

#[sqlx::test]
async fn a_profile_over_the_body_bound_alone_comes_back_without_bodies(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "a", SKILL).await;
    let limits = Limits {
        max_body_bytes: "run the linter".len() - 1,
        ..Limits::default()
    };
    let reply = inline_review::list_with(&w.pool, Some(w.admin), &bodies(), limits)
        .await
        .unwrap();
    assert_eq!(reply.profiles.len(), 1);
    assert!(reply.profiles[0].bodies_withheld);
    assert_eq!(
        reply.profiles[0].items[0].files,
        vec![file("SKILL.md", "run the linter", false)]
    );
    assert_eq!(reply.next_page_token, "");
}

#[sqlx::test]
async fn the_scan_bound_returns_a_short_page_with_a_token(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "a", PLAIN).await;
    save(&w.pool, w.alice, "b", PLAIN).await;
    save(&w.pool, w.alice, "c", PLAIN).await;
    save(&w.pool, w.alice, "d", SKILL).await;
    let limits = Limits {
        max_scan_rows: 2,
        ..Limits::default()
    };
    let pages = walk(&w, limits, 10).await;
    assert_eq!(pages[0], Vec::<String>::new());
    assert_eq!(pages.concat(), vec!["d"]);
}

#[sqlx::test]
async fn a_page_token_the_server_did_not_issue_is_refused(pool: PgPool) {
    let w = world(pool).await;
    for token in [
        "abc",
        "-1",
        "0",
        "+1",
        " 1",
        "1 ",
        "1\n",
        "1\r\n",
        "1\u{2028}",
        "\u{ff11}",
        "01",
        "99999999999999999999",
        "9223372036854775808",
        "1e3",
        "0x10",
    ] {
        let status = call(
            &w,
            Some(caller(w.admin, true)),
            ListInlineContentRequest {
                page_token: token.to_owned(),
                ..ListInlineContentRequest::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{token:?}");
        assert_eq!(status.message(), ERR_INLINE_CONTENT_PAGE_TOKEN, "{token:?}");
    }
}

#[sqlx::test]
async fn a_bad_page_token_from_a_non_admin_gets_the_admin_refusal(pool: PgPool) {
    let w = world(pool).await;
    let status = call(
        &w,
        Some(caller(w.alice, false)),
        ListInlineContentRequest {
            page_token: "abc".to_owned(),
            ..ListInlineContentRequest::default()
        },
    )
    .await;
    assert_refused(status);
}

#[sqlx::test]
async fn a_blob_that_does_not_decode_is_flagged_and_the_listing_goes_on(pool: PgPool) {
    let w = world(pool).await;
    save(&w.pool, w.alice, "a", SKILL).await;
    let bad = "07".repeat(32);
    sqlx::query("INSERT INTO profile_blob (hash, content, size) VALUES (decode($1, 'hex'), $2, 9)")
        .bind(&bad)
        .bind(b"{not json".as_slice())
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO profile (owner_user_id, name, visibility) VALUES ($1, 'b', 'private')",
    )
    .bind(w.alice)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO profile_version (profile_id, version, hash) \
         SELECT id, 1, decode($2, 'hex') FROM profile WHERE owner_user_id = $1 AND name = 'b'",
    )
    .bind(w.alice)
    .bind(&bad)
    .execute(&w.pool)
    .await
    .unwrap();
    save(&w.pool, w.alice, "c", SUBAGENT).await;
    for body in [bodies(), ListInlineContentRequest::default()] {
        let got = as_admin(&w, body).await;
        let names: Vec<&str> = got.profiles.iter().map(|p| p.profile.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
        assert_eq!(got.next_page_token, "");
        let flagged: Vec<bool> = got.profiles.iter().map(|p| p.unreadable).collect();
        assert_eq!(flagged, vec![false, true, false]);
        let b = &got.profiles[1];
        assert_eq!((b.owner.as_str(), b.version), ("alice", 1));
        assert_eq!(b.hash, bad);
        assert_eq!(b.items, Vec::<InlineContentItem>::new());
        assert!(!b.bodies_withheld);
    }
}

#[test]
fn the_body_cap_leaves_room_under_the_shared_reply_cap() {
    assert_eq!(
        inline_review::MAX_REPLY_BODY_BYTES * 2,
        fleet_proto::MAX_INLINE_REPLY_BYTES
    );
}
