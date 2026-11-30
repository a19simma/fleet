//! `FleetIdentity.WhoAmI` over a real tonic server: one case per credential kind, one per
//! refusal, and a check that the reply holds only the caller's own facts and no token value.
//! The tests need a Postgres superuser URL in `DATABASE_URL` and live in their own binary
//! because each one binds a socket.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code asserts by panicking"
)]

use std::net::SocketAddr;

use fleet_core::BoxName;
use fleet_proto::v1::fleet_identity_client::FleetIdentityClient;
use fleet_proto::v1::{AuthKind, WhoAmIReply, WhoAmIRequest};
use fleet_server::auth::client_identity::{ClientIdentity, VerifyClient, VerifyFuture};
use fleet_server::auth::{
    BEARER_INVALID, BearerAuth, CSRF_HEADER, OUT_OF_SCOPE, SESSION_HEADER, SESSION_INVALID,
};
use fleet_server::config::{ClientSubject, Token};
use fleet_server::cred::users::{BoxTokenLabel, BoxTokenTtl, Users};
use fleet_server::service::{UpdateRelay, internal_router, router};
use fleet_server::store::Store;
use hyper::header::HeaderMap;
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};
use tonic_prost::prost::Message;

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const CSRF: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const ALICE_COOKIE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const UNKNOWN_COOKIE: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const ALICE_CAPS: [&str; 2] = ["env:scripts", "profile:tools"];

struct Trusted;

impl VerifyClient for Trusted {
    fn verify_headers<'a>(&'a self, _: &'a HeaderMap) -> VerifyFuture<'a> {
        Box::pin(std::future::ready(Ok(ClientSubject::parse(
            "system:serviceaccount:fleet:fleet-poc",
        )
        .unwrap())))
    }
}

struct Rig {
    public: SocketAddr,
    internal: SocketAddr,
    users: Users,
    pool: PgPool,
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

async fn grant(pool: &PgPool, user_id: i64, capability: &str) {
    sqlx::query(
        "INSERT INTO user_capabilities (user_id, capability, granted_by) VALUES ($1, $2, $1)",
    )
    .bind(user_id)
    .bind(capability)
    .execute(pool)
    .await
    .unwrap();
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
    let internal = incoming.local_addr().unwrap();
    tokio::spawn(
        internal_router(
            &store,
            &ClientIdentity::new(Trusted),
            &auth,
            (None, None, UpdateRelay::default(), None, None),
            (None, None, None),
        )
        .serve_with_incoming(incoming),
    );
    let outside = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let public = outside.local_addr().unwrap();
    tokio::spawn(router(&store, &auth).serve_with_incoming(outside));
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    for capability in ALICE_CAPS {
        grant(&pool, alice, capability).await;
    }
    grant(&pool, bob, "forge:github_app").await;
    sqlx::query(
        "INSERT INTO web_sessions (id_hash, user_id, csrf, expires_at, last_seen) \
         VALUES (sha256($1::bytea), $2, $3, now() + interval '1 hour', now())",
    )
    .bind(ALICE_COOKIE.as_bytes())
    .bind(alice)
    .bind(CSRF)
    .execute(&pool)
    .await
    .unwrap();
    Rig {
        public,
        internal,
        users,
        pool,
        alice,
        bob,
    }
}

fn client(addr: SocketAddr) -> FleetIdentityClient<Channel> {
    FleetIdentityClient::new(
        Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect_lazy(),
    )
}

fn header(value: &str) -> MetadataValue<tonic::metadata::Ascii> {
    MetadataValue::try_from(value).unwrap()
}

fn bearer(token: &str) -> Request<WhoAmIRequest> {
    let mut request = Request::new(WhoAmIRequest {});
    request
        .metadata_mut()
        .insert("authorization", header(&format!("Bearer {token}")));
    request
}

fn session(cookie: &str) -> Request<WhoAmIRequest> {
    let mut request = Request::new(WhoAmIRequest {});
    request
        .metadata_mut()
        .insert(SESSION_HEADER, header(cookie));
    request.metadata_mut().insert(CSRF_HEADER, header(CSRF));
    request
}

async fn api_token(rig: &Rig, user_id: i64, label: &str) -> (i64, String) {
    let made = rig.users.create_api_token(user_id, label).await.unwrap();
    (
        made.id,
        String::from_utf8(made.token.expose().to_vec()).unwrap(),
    )
}

fn refused(result: Result<tonic::Response<WhoAmIReply>, Status>, code: Code, reason: &str) {
    let status = result.expect_err("the request passed");
    assert_eq!(status.code(), code, "{status:?}");
    assert_eq!(status.message(), reason);
}

#[sqlx::test]
async fn an_api_token_names_its_user_capabilities_and_token(pool: PgPool) {
    let rig = start(pool).await;
    let (id, token) = api_token(&rig, rig.alice, "laptop").await;
    let reply = client(rig.public)
        .who_am_i(bearer(&token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.user_id, rig.alice);
    assert_eq!(reply.username, "alice");
    assert!(!reply.is_admin);
    assert_eq!(reply.capabilities, ALICE_CAPS);
    assert_eq!(reply.auth_kind, AuthKind::ApiToken as i32);
    assert_eq!(reply.token_id, id);
    assert_eq!(reply.token_label, "laptop");
    assert!(reply.token_created_at.ends_with("UTC"), "{reply:?}");
    assert_eq!(reply.server_version, env!("CARGO_PKG_VERSION"));
}

#[sqlx::test]
async fn a_token_reports_its_expiry_and_a_forever_token_reports_none(pool: PgPool) {
    let rig = start(pool).await;
    let (forever, forever_token) = api_token(&rig, rig.alice, "forever").await;
    let (expiring, expiring_token) = api_token(&rig, rig.alice, "expiring").await;
    sqlx::query("UPDATE api_tokens SET expires_at = '2031-03-04 05:06:00+00' WHERE id = $1")
        .bind(expiring)
        .execute(&rig.pool)
        .await
        .unwrap();
    let reply = client(rig.public)
        .who_am_i(bearer(&expiring_token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.token_expires_at, "2031-03-04 05:06 UTC");
    let reply = client(rig.public)
        .who_am_i(bearer(&forever_token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.token_id, forever);
    assert_eq!(reply.token_expires_at, "");
}

#[sqlx::test]
async fn an_admin_token_reports_the_admin_flag(pool: PgPool) {
    let rig = start(pool).await;
    sqlx::query("UPDATE users SET is_admin = true WHERE id = $1")
        .bind(rig.alice)
        .execute(&rig.pool)
        .await
        .unwrap();
    let (_, token) = api_token(&rig, rig.alice, "admin").await;
    let reply = client(rig.public)
        .who_am_i(bearer(&token))
        .await
        .unwrap()
        .into_inner();
    assert!(reply.is_admin);
}

#[sqlx::test]
async fn the_shared_client_token_is_the_bootstrap_user(pool: PgPool) {
    let rig = start(pool).await;
    let reply = client(rig.public)
        .who_am_i(bearer(CLIENT))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.username, "bootstrap");
    assert!(!reply.is_admin);
    assert_eq!(reply.capabilities.len(), 0);
    assert_eq!(reply.auth_kind, AuthKind::SharedClientToken as i32);
    assert_eq!(reply.token_id, 0);
    assert_eq!(reply.token_label, "");
    assert_eq!(reply.token_created_at, "");
    assert_eq!(reply.server_version, env!("CARGO_PKG_VERSION"));
}

#[sqlx::test]
async fn a_browser_session_names_its_user(pool: PgPool) {
    let rig = start(pool).await;
    let reply = client(rig.internal)
        .who_am_i(session(ALICE_COOKIE))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.user_id, rig.alice);
    assert_eq!(reply.username, "alice");
    assert_eq!(reply.capabilities, ALICE_CAPS);
    assert_eq!(reply.auth_kind, AuthKind::Session as i32);
    assert_eq!(reply.token_id, 0);
    assert_eq!(reply.token_label, "");
}

#[sqlx::test]
async fn the_shared_box_token_and_a_per_box_token_are_out_of_scope(pool: PgPool) {
    let rig = start(pool).await;
    refused(
        client(rig.public).who_am_i(bearer(BOX)).await,
        Code::PermissionDenied,
        OUT_OF_SCOPE,
    );
    let n = 1;
    let issued = rig
        .users
        .issue_box_token(
            rig.alice,
            &BoxName::new(&format!("box-{n}")).unwrap(),
            &BoxTokenLabel::new("t").unwrap(),
            BoxTokenTtl::default(),
        )
        .await
        .unwrap();
    let token = String::from_utf8(issued.token.expose().to_vec()).unwrap();
    refused(
        client(rig.public).who_am_i(bearer(&token)).await,
        Code::PermissionDenied,
        OUT_OF_SCOPE,
    );
}

#[sqlx::test]
async fn no_token_and_a_wrong_token_are_unauthenticated(pool: PgPool) {
    let rig = start(pool).await;
    refused(
        client(rig.public)
            .who_am_i(Request::new(WhoAmIRequest {}))
            .await,
        Code::Unauthenticated,
        BEARER_INVALID,
    );
    refused(
        client(rig.public).who_am_i(bearer("flt_wrong")).await,
        Code::Unauthenticated,
        BEARER_INVALID,
    );
}

#[sqlx::test]
async fn a_revoked_token_is_unauthenticated(pool: PgPool) {
    let rig = start(pool).await;
    let (id, token) = api_token(&rig, rig.alice, "gone").await;
    client(rig.public).who_am_i(bearer(&token)).await.unwrap();
    rig.users.revoke_api_token(rig.alice, id).await.unwrap();
    refused(
        client(rig.public).who_am_i(bearer(&token)).await,
        Code::Unauthenticated,
        BEARER_INVALID,
    );
}

#[sqlx::test]
async fn an_unknown_session_is_unauthenticated(pool: PgPool) {
    let rig = start(pool).await;
    refused(
        client(rig.internal).who_am_i(session(UNKNOWN_COOKIE)).await,
        Code::Unauthenticated,
        SESSION_INVALID,
    );
}

#[sqlx::test]
async fn the_reply_holds_only_the_callers_own_facts(pool: PgPool) {
    let rig = start(pool).await;
    let (_, alice_token) = api_token(&rig, rig.alice, "alice-laptop").await;
    let (_, bob_token) = api_token(&rig, rig.bob, "bob-secret-label").await;
    let reply = client(rig.public)
        .who_am_i(bearer(&alice_token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.user_id, rig.alice);
    assert_eq!(reply.capabilities, ALICE_CAPS);
    assert_eq!(reply.token_label, "alice-laptop");
    let wire = String::from_utf8_lossy(&reply.encode_to_vec()).into_owned();
    for foreign in ["bob", "forge:github_app", "bob-secret-label", &bob_token] {
        assert!(!wire.contains(foreign), "{foreign}");
    }
    assert!(!wire.contains(&alice_token), "the reply carries the token");
    let other = client(rig.public)
        .who_am_i(bearer(&bob_token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(other.username, "bob");
    assert_eq!(other.capabilities, ["forge:github_app"]);
}
