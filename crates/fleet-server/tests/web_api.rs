//! The browser UI RPCs over a real tonic server: the session, boxes page, jobs page and
//! account services. Each id-taking RPC answers one fixed `NOT_FOUND` for another user's
//! id and for an unknown id, and each list shows the caller's own rows only. The tests
//! need a Postgres superuser URL in `DATABASE_URL` and live in their own binary because
//! each one binds a socket.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code asserts by panicking"
)]

use std::net::SocketAddr;

use fleet_proto::v1::fleet_account_client::FleetAccountClient;
use fleet_proto::v1::fleet_box_tokens_client::FleetBoxTokensClient;
use fleet_proto::v1::fleet_boxes_client::FleetBoxesClient;
use fleet_proto::v1::fleet_jobs_client::FleetJobsClient;
use fleet_proto::v1::fleet_session_client::FleetSessionClient;
use fleet_proto::v1::{
    BoxPageState, CreateApiTokenRequest, CreateDeviceCodeRequest, DeletePasskeyRequest,
    EndSessionRequest, GetSessionRequest, IssueBoxTokenRequest, JobState, ListApiTokensRequest,
    ListBoxesPageRequest, ListJobsPageRequest, ListPasskeysRequest, RevokeApiTokenRequest,
    SubmitJobRequest,
};
use fleet_server::auth::{
    BearerAuth, CSRF_HEADER, CSRF_INVALID, CSRF_REQUIRED, SESSION_HEADER, SESSION_INVALID,
    SESSION_REQUIRED,
};
use fleet_server::config::Token;
use fleet_server::cred::users::Users;
use fleet_server::service::router;
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const CSRF: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const ALICE_COOKIE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BOB_COOKIE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const UNKNOWN_ID: i64 = 999_999;

struct Rig {
    addr: SocketAddr,
    users: Users,
    pool: PgPool,
    store: Store,
    alice: i64,
    bob: i64,
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn session(pool: &PgPool, user_id: i64, cookie: &str) {
    sqlx::query(
        "INSERT INTO web_sessions (id_hash, user_id, csrf, expires_at, last_seen) \
         VALUES (sha256($1::bytea), $2, $3, now() + interval '1 hour', now())",
    )
    .bind(cookie.as_bytes())
    .bind(user_id)
    .bind(CSRF)
    .execute(pool)
    .await
    .unwrap();
}

async fn passkey(pool: &PgPool, user_id: i64, credential: &[u8]) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO passkeys (user_id, credential_id, public_key) VALUES ($1, $2, $3) \
         RETURNING id",
    )
    .bind(user_id)
    .bind(credential)
    .bind(b"key".as_slice())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn start(pool: PgPool) -> Rig {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let users = Users::new(pool.clone());
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(users.clone());
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(router(&store, &auth).serve_with_incoming(incoming));
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    session(&pool, alice, ALICE_COOKIE).await;
    session(&pool, bob, BOB_COOKIE).await;
    Rig {
        addr,
        users,
        pool,
        store,
        alice,
        bob,
    }
}

fn channel(addr: SocketAddr) -> Channel {
    Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy()
}

fn header(value: &str) -> MetadataValue<tonic::metadata::Ascii> {
    MetadataValue::try_from(value).unwrap()
}

fn browser<T>(message: T, cookie: &str) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert(SESSION_HEADER, header(cookie));
    request.metadata_mut().insert(CSRF_HEADER, header(CSRF));
    request
}

fn bearer<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", header(&format!("Bearer {token}")));
    request
}

async fn api_token(rig: &Rig, user_id: i64) -> String {
    let token = rig.users.create_api_token(user_id, "t").await.unwrap();
    String::from_utf8(token.token.expose().to_vec()).unwrap()
}

fn refused<T: std::fmt::Debug>(result: Result<T, Status>, code: Code, reason: &str) {
    let status = result.expect_err("the request passed");
    assert_eq!(status.code(), code, "{status:?}");
    assert_eq!(status.message(), reason);
}

fn job(key: &str) -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: key.to_owned(),
        prompt: "add hello.txt".to_owned(),
        repo: "https://example.com/org/repo.git".to_owned(),
        base_ref: "main".to_owned(),
        open_pr: false,
        agent: String::new(),
        profile: String::new(),
        environment: String::new(),
    }
}

#[sqlx::test]
async fn get_session_names_the_signed_in_user_and_csrf(pool: PgPool) {
    let rig = start(pool).await;
    let mut client = FleetSessionClient::new(channel(rig.addr));
    let reply = client
        .get_session(browser(GetSessionRequest {}, ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.user_id, rig.alice);
    assert_eq!(reply.username, "alice");
    assert!(!reply.is_admin);
    assert_eq!(reply.csrf, CSRF);
}

#[sqlx::test]
async fn end_session_ends_only_that_session(pool: PgPool) {
    let rig = start(pool).await;
    let mut client = FleetSessionClient::new(channel(rig.addr));
    client
        .end_session(browser(EndSessionRequest {}, ALICE_COOKIE))
        .await
        .unwrap();
    refused(
        client
            .get_session(browser(GetSessionRequest {}, ALICE_COOKIE))
            .await,
        Code::Unauthenticated,
        SESSION_INVALID,
    );
    client
        .get_session(browser(GetSessionRequest {}, BOB_COOKIE))
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_write_over_the_wire_needs_the_csrf_header(pool: PgPool) {
    let rig = start(pool).await;
    let mut client = FleetSessionClient::new(channel(rig.addr));
    let mut request = Request::new(EndSessionRequest {});
    request
        .metadata_mut()
        .insert(SESSION_HEADER, header(ALICE_COOKIE));
    refused(
        client.end_session(request).await,
        Code::PermissionDenied,
        CSRF_REQUIRED,
    );
    client
        .get_session(browser(GetSessionRequest {}, ALICE_COOKIE))
        .await
        .unwrap();
}

#[sqlx::test]
async fn duplicate_headers_on_the_wire_are_refused(pool: PgPool) {
    let rig = start(pool).await;
    let mut client = FleetSessionClient::new(channel(rig.addr));
    let mut twice = browser(GetSessionRequest {}, ALICE_COOKIE);
    twice
        .metadata_mut()
        .append(SESSION_HEADER, header(ALICE_COOKIE));
    refused(
        client.get_session(twice).await,
        Code::Unauthenticated,
        SESSION_INVALID,
    );
    let mut csrf_twice = browser(EndSessionRequest {}, ALICE_COOKIE);
    csrf_twice.metadata_mut().append(CSRF_HEADER, header(CSRF));
    refused(
        client.end_session(csrf_twice).await,
        Code::PermissionDenied,
        CSRF_INVALID,
    );
    client
        .get_session(browser(GetSessionRequest {}, ALICE_COOKIE))
        .await
        .unwrap();
}

#[sqlx::test]
async fn boxes_page_lists_the_callers_boxes_only(pool: PgPool) {
    let rig = start(pool).await;
    let token = api_token(&rig, rig.alice).await;
    FleetBoxTokensClient::new(channel(rig.addr))
        .issue_box_token(bearer(
            IssueBoxTokenRequest {
                r#box: format!("box-{}", 7),
                label: "l".to_owned(),
                ttl_days: None,
            },
            &token,
        ))
        .await
        .unwrap();
    let mut client = FleetBoxesClient::new(channel(rig.addr));
    let mine = client
        .list_boxes_page(browser(ListBoxesPageRequest {}, ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(mine.rows.len(), 1);
    assert_eq!(mine.rows[0].name, format!("box-{}", 7));
    assert_eq!(mine.rows[0].state, i32::from(BoxPageState::Never));
    assert!(mine.as_of_ms > 0);
    let theirs = client
        .list_boxes_page(browser(ListBoxesPageRequest {}, BOB_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(theirs.rows.len(), 0);
}

#[sqlx::test]
async fn jobs_page_lists_the_callers_jobs_only(pool: PgPool) {
    let rig = start(pool).await;
    let mine = rig
        .store
        .submit_job_for(Some(rig.alice), &job("alice"))
        .await
        .unwrap();
    let mut client = FleetJobsClient::new(channel(rig.addr));
    let page = |cookie: &'static str, state: Option<i32>| {
        browser(
            ListJobsPageRequest {
                state,
                r#box: None,
                repo: None,
                since_ms: None,
                archived: false,
            },
            cookie,
        )
    };
    let alice = client
        .list_jobs_page(page(ALICE_COOKIE, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(alice.jobs.len(), 1);
    assert_eq!(alice.jobs[0].job_id, mine.job_id);
    assert_eq!(alice.jobs[0].state, i32::from(JobState::Queued));
    let queued = client
        .list_jobs_page(page(ALICE_COOKIE, Some(JobState::Queued.into())))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(queued.jobs.len(), 1);
    let running = client
        .list_jobs_page(page(ALICE_COOKIE, Some(JobState::Running.into())))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(running.jobs.len(), 0);
    let bob = client
        .list_jobs_page(page(BOB_COOKIE, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(bob.jobs.len(), 0);
}

#[sqlx::test]
async fn jobs_page_refuses_an_unknown_or_unspecified_state(pool: PgPool) {
    let rig = start(pool).await;
    let mut client = FleetJobsClient::new(channel(rig.addr));
    for state in [i32::from(JobState::Unspecified), 999] {
        refused(
            client
                .list_jobs_page(browser(
                    ListJobsPageRequest {
                        state: Some(state),
                        r#box: None,
                        repo: None,
                        since_ms: None,
                        archived: false,
                    },
                    ALICE_COOKIE,
                ))
                .await,
            Code::InvalidArgument,
            "invalid job state",
        );
    }
}

#[sqlx::test]
async fn api_tokens_list_create_and_revoke_are_owner_scoped(pool: PgPool) {
    let rig = start(pool).await;
    let mut client = FleetAccountClient::new(channel(rig.addr));
    let created = client
        .create_api_token(browser(
            CreateApiTokenRequest {
                label: " laptop ".to_owned(),
            },
            ALICE_COOKIE,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        rig.users
            .authenticate(created.token.as_bytes())
            .await
            .unwrap(),
        Some(rig.alice)
    );
    let listed = client
        .list_api_tokens(browser(ListApiTokensRequest {}, ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.tokens.len(), 1);
    assert_eq!(listed.tokens[0].id, created.id);
    assert_eq!(listed.tokens[0].label, "laptop");
    let hidden = client
        .list_api_tokens(browser(ListApiTokensRequest {}, BOB_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(hidden.tokens.len(), 0);
    for id in [created.id, UNKNOWN_ID] {
        refused(
            client
                .revoke_api_token(browser(RevokeApiTokenRequest { id }, BOB_COOKIE))
                .await,
            Code::NotFound,
            "token not found",
        );
    }
    let still = client
        .list_api_tokens(browser(ListApiTokensRequest {}, ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert!(!still.tokens[0].revoked);
    client
        .revoke_api_token(browser(
            RevokeApiTokenRequest { id: created.id },
            ALICE_COOKIE,
        ))
        .await
        .unwrap();
    let after = client
        .list_api_tokens(browser(ListApiTokensRequest {}, ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert!(after.tokens[0].revoked);
}

#[sqlx::test]
async fn create_api_token_refuses_a_bad_label(pool: PgPool) {
    let rig = start(pool).await;
    let mut client = FleetAccountClient::new(channel(rig.addr));
    for label in ["a\nb".to_owned(), "x\u{85}y".to_owned(), "x".repeat(65)] {
        refused(
            client
                .create_api_token(browser(CreateApiTokenRequest { label }, ALICE_COOKIE))
                .await,
            Code::InvalidArgument,
            "invalid label",
        );
    }
    let none = client
        .list_api_tokens(browser(ListApiTokensRequest {}, ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(none.tokens.len(), 0);
}

#[sqlx::test]
async fn account_rpcs_accept_a_per_user_api_token(pool: PgPool) {
    let rig = start(pool).await;
    let token = api_token(&rig, rig.alice).await;
    let listed = FleetAccountClient::new(channel(rig.addr))
        .list_api_tokens(bearer(ListApiTokensRequest {}, &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.tokens.len(), 1);
}

#[sqlx::test]
async fn passkeys_list_and_delete_are_owner_scoped(pool: PgPool) {
    let rig = start(pool).await;
    let first = passkey(&rig.pool, rig.alice, b"one").await;
    let second = passkey(&rig.pool, rig.alice, b"two").await;
    let mut client = FleetAccountClient::new(channel(rig.addr));
    let listed = client
        .list_passkeys(browser(ListPasskeysRequest {}, ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    let ids: Vec<i64> = listed.passkeys.iter().map(|key| key.id).collect();
    assert_eq!(ids, [first, second]);
    let hidden = client
        .list_passkeys(browser(ListPasskeysRequest {}, BOB_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(hidden.passkeys.len(), 0);
    for id in [first, UNKNOWN_ID] {
        refused(
            client
                .delete_passkey(browser(DeletePasskeyRequest { id }, BOB_COOKIE))
                .await,
            Code::NotFound,
            "passkey not found",
        );
    }
    client
        .delete_passkey(browser(DeletePasskeyRequest { id: first }, ALICE_COOKIE))
        .await
        .unwrap();
    refused(
        client
            .delete_passkey(browser(DeletePasskeyRequest { id: second }, ALICE_COOKIE))
            .await,
        Code::FailedPrecondition,
        "the last passkey cannot be deleted",
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM passkeys WHERE user_id = $1")
        .bind(rig.alice)
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(left, 1);
}

#[sqlx::test]
async fn create_device_code_needs_a_session(pool: PgPool) {
    let rig = start(pool).await;
    let mut client = FleetAccountClient::new(channel(rig.addr));
    let reply = client
        .create_device_code(browser(CreateDeviceCodeRequest {}, ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.expires_in_minutes, 10);
    assert_eq!(reply.code.len(), 64);
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM setup_codes WHERE user_id = $1 AND used_at IS NULL",
    )
    .bind(rig.alice)
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(open, 1);
    let token = api_token(&rig, rig.alice).await;
    refused(
        client
            .create_device_code(bearer(CreateDeviceCodeRequest {}, &token))
            .await,
        Code::PermissionDenied,
        SESSION_REQUIRED,
    );
    let none: i64 = sqlx::query_scalar("SELECT count(*) FROM setup_codes WHERE user_id = $1")
        .bind(rig.bob)
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(none, 0);
}
