//! `FleetCliLogin` over a real tonic server and the real auth layer (ADR-0098): the three
//! anonymous RPCs ignore every credential, one client address cannot choose its own limit key,
//! and every refusal carries one fixed message. The tests need a Postgres superuser URL in
//! `DATABASE_URL` and live in their own binary because each binds a socket.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code asserts by panicking"
)]

use std::net::SocketAddr;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fleet_proto::v1::fleet_cli_login_client::FleetCliLoginClient;
use fleet_proto::v1::fleet_identity_client::FleetIdentityClient;
use fleet_proto::v1::{
    AuthKind, CliLoginFlow, CliPollStatus, ExchangeCliLoginRequest, PollCliLoginRequest,
    RevokeOwnCliTokenRequest, StartCliLoginRequest, WhoAmIRequest,
};
use fleet_server::auth::{BearerAuth, SESSION_HEADER};
use fleet_server::config::Token;
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::cli_login::{
    CliLogins, Decided, Decision, ERR_CAP, ERR_INVALID, ERR_RATE, Handle, MAX_STARTS_PER_IP,
};
use fleet_server::cred::clock::SystemClock;
use fleet_server::cred::users::Users;
use fleet_server::service::router;
use fleet_server::store::Store;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const WEB_ORIGIN: &str = "https://fleet.example";
const COOKIE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Rig {
    addr: SocketAddr,
    pool: PgPool,
    alice: i64,
}

async fn start(pool: PgPool) -> Rig {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(Users::new(pool.clone()));
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(
        router(&store, &auth.with_web_origin(Some(WEB_ORIGIN.to_owned())))
            .serve_with_incoming(incoming),
    );
    let alice = run(&pool, &AdminCommand::CreateUser("alice".into()), "op")
        .await
        .unwrap()
        .user_id;
    Rig { addr, pool, alice }
}

fn channel(addr: SocketAddr) -> Channel {
    Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy()
}

fn header(value: &str) -> MetadataValue<tonic::metadata::Ascii> {
    MetadataValue::try_from(value).unwrap()
}

fn bearer<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", header(&format!("Bearer {token}")));
    request
}

fn loopback_start() -> StartCliLoginRequest {
    StartCliLoginRequest {
        flow: CliLoginFlow::Loopback.into(),
        code_challenge: URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes())),
        state: "st_ate-1".into(),
        port: 40_000,
        label: "laptop".into(),
    }
}

fn device_start() -> StartCliLoginRequest {
    StartCliLoginRequest {
        flow: CliLoginFlow::Device.into(),
        label: "laptop".into(),
        ..StartCliLoginRequest::default()
    }
}

async fn sign_in(rig: &Rig) -> (i64, String) {
    let mut login = FleetCliLoginClient::new(channel(rig.addr));
    let started = login
        .start_cli_login(loopback_start())
        .await
        .unwrap()
        .into_inner();
    let approver = CliLogins::new(rig.pool.clone(), Arc::new(SystemClock));
    let handle = Handle::new(&started.handle).unwrap();
    let Decided::ApprovedLoopback { auth_code, .. } = approver
        .decide(rig.alice, &handle, Decision::Approve)
        .await
        .unwrap()
    else {
        panic!("not approved");
    };
    let reply = login
        .exchange_cli_login(ExchangeCliLoginRequest {
            auth_code: String::from_utf8(auth_code.expose().to_vec()).unwrap(),
            code_verifier: VERIFIER.into(),
        })
        .await
        .unwrap()
        .into_inner();
    (reply.token_id, reply.token)
}

#[sqlx::test]
async fn a_loopback_sign_in_without_credentials_mints_a_working_token(pool: PgPool) {
    let rig = start(pool).await;
    let (_, token) = sign_in(&rig).await;
    let mut identity = FleetIdentityClient::new(channel(rig.addr));
    let who = identity
        .who_am_i(bearer(WhoAmIRequest {}, &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(who.username, "alice");
    assert_eq!(who.auth_kind, AuthKind::ApiToken as i32);
    assert!(who.token_label.starts_with("fleet cli laptop"));
}

#[sqlx::test]
async fn a_device_start_and_first_poll_work_without_credentials(pool: PgPool) {
    let rig = start(pool).await;
    let mut login = FleetCliLoginClient::new(channel(rig.addr));
    let started = login
        .start_cli_login(device_start())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(started.poll_secret.len(), 64);
    assert_eq!(started.sign_in_code.len(), 9);
    let polled = login
        .poll_cli_login(PollCliLoginRequest {
            poll_secret: started.poll_secret,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(polled.status, CliPollStatus::Pending as i32);
    assert_eq!(polled.token, "");
}

#[sqlx::test]
async fn credentials_on_an_anonymous_path_are_ignored(pool: PgPool) {
    let rig = start(pool).await;
    let mut login = FleetCliLoginClient::new(channel(rig.addr));
    login
        .start_cli_login(bearer(device_start(), "not-a-real-token"))
        .await
        .unwrap();
    let mut with_session = Request::new(device_start());
    with_session
        .metadata_mut()
        .insert(SESSION_HEADER, header(COOKIE));
    login.start_cli_login(with_session).await.unwrap();
    let mut both = bearer(device_start(), CLIENT);
    both.metadata_mut().insert(SESSION_HEADER, header(COOKIE));
    login.start_cli_login(both).await.unwrap();
}

#[sqlx::test]
async fn a_forwarded_header_cannot_pick_the_limit_key(pool: PgPool) {
    let rig = start(pool).await;
    let mut login = FleetCliLoginClient::new(channel(rig.addr));
    for n in 0..MAX_STARTS_PER_IP {
        let mut request = Request::new(device_start());
        request
            .metadata_mut()
            .insert("x-forwarded-for", header(&format!("203.0.113.{n}")));
        login.start_cli_login(request).await.unwrap();
    }
    let mut request = Request::new(device_start());
    request
        .metadata_mut()
        .insert("x-forwarded-for", header("198.51.100.77"));
    let refused = login.start_cli_login(request).await.unwrap_err();
    assert_eq!(refused.code(), Code::ResourceExhausted);
    assert_eq!(refused.message(), ERR_RATE);
}

#[sqlx::test]
async fn unknown_malformed_and_wrong_requests_get_one_answer(pool: PgPool) {
    let rig = start(pool).await;
    let mut login = FleetCliLoginClient::new(channel(rig.addr));
    let unknown = "ab".repeat(32);
    let polls = [unknown.as_str(), "short", "", "ZZ"];
    for secret in polls {
        let refused = login
            .poll_cli_login(PollCliLoginRequest {
                poll_secret: secret.to_owned(),
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument, "{secret}");
        assert_eq!(refused.message(), ERR_INVALID, "{secret}");
    }
    let refused = login
        .exchange_cli_login(ExchangeCliLoginRequest {
            auth_code: "cd".repeat(16),
            code_verifier: VERIFIER.into(),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::InvalidArgument);
    assert_eq!(refused.message(), ERR_INVALID);
    let mut bad = loopback_start();
    bad.port = 80;
    let refused = login.start_cli_login(bad).await.unwrap_err();
    assert_eq!(refused.code(), Code::InvalidArgument);
    assert_eq!(refused.message(), ERR_INVALID);
    let refused = login
        .start_cli_login(StartCliLoginRequest::default())
        .await
        .unwrap_err();
    assert_eq!(refused.message(), ERR_INVALID);
}

#[sqlx::test]
async fn a_cli_token_revokes_only_itself(pool: PgPool) {
    let rig = start(pool).await;
    let (_, token) = sign_in(&rig).await;
    let (_, other) = sign_in(&rig).await;
    let mut login = FleetCliLoginClient::new(channel(rig.addr));
    let anonymous = login
        .revoke_own_cli_token(RevokeOwnCliTokenRequest {})
        .await
        .unwrap_err();
    assert_eq!(anonymous.code(), Code::Unauthenticated);
    let static_token = login
        .revoke_own_cli_token(bearer(RevokeOwnCliTokenRequest {}, CLIENT))
        .await
        .unwrap_err();
    assert_eq!(static_token.code(), Code::PermissionDenied);
    let web = Users::new(rig.pool.clone())
        .create_api_token(rig.alice, "web")
        .await
        .unwrap();
    let web_value = String::from_utf8(web.token.expose().to_vec()).unwrap();
    let not_cli = login
        .revoke_own_cli_token(bearer(RevokeOwnCliTokenRequest {}, &web_value))
        .await
        .unwrap_err();
    assert_eq!(not_cli.code(), Code::NotFound);
    login
        .revoke_own_cli_token(bearer(RevokeOwnCliTokenRequest {}, &token))
        .await
        .unwrap();
    let mut identity = FleetIdentityClient::new(channel(rig.addr));
    let dead = identity
        .who_am_i(bearer(WhoAmIRequest {}, &token))
        .await
        .unwrap_err();
    assert_eq!(dead.code(), Code::Unauthenticated);
    identity
        .who_am_i(bearer(WhoAmIRequest {}, &other))
        .await
        .unwrap();
}

#[sqlx::test]
async fn the_token_cap_reaches_the_client_as_a_fixed_message(pool: PgPool) {
    let rig = start(pool).await;
    sqlx::query(
        "INSERT INTO api_tokens (user_id, hash, label, created_at, origin, expires_at) \
         SELECT $1, sha256(gen_random_uuid()::text::bytea), 'seed', now() - interval '1 hour', \
         'cli_login', now() + interval '1 day' FROM generate_series(1, 10)",
    )
    .bind(rig.alice)
    .execute(&rig.pool)
    .await
    .unwrap();
    let mut login = FleetCliLoginClient::new(channel(rig.addr));
    let started = login
        .start_cli_login(loopback_start())
        .await
        .unwrap()
        .into_inner();
    let approver = CliLogins::new(rig.pool.clone(), Arc::new(SystemClock));
    let handle = Handle::new(&started.handle).unwrap();
    let Decided::ApprovedLoopback { auth_code, .. } = approver
        .decide(rig.alice, &handle, Decision::Approve)
        .await
        .unwrap()
    else {
        panic!("not approved");
    };
    let refused = login
        .exchange_cli_login(ExchangeCliLoginRequest {
            auth_code: String::from_utf8(auth_code.expose().to_vec()).unwrap(),
            code_verifier: VERIFIER.into(),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::ResourceExhausted);
    assert_eq!(refused.message(), ERR_CAP);
}

#[sqlx::test]
async fn a_start_names_the_web_origin_for_both_flows(pool: PgPool) {
    let rig = start(pool).await;
    let mut login = FleetCliLoginClient::new(channel(rig.addr));
    let loopback = login
        .start_cli_login(loopback_start())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(loopback.web_origin, WEB_ORIGIN);
    let device = login
        .start_cli_login(device_start())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(device.web_origin, WEB_ORIGIN);
}

#[sqlx::test]
async fn a_server_without_a_web_origin_refuses_a_start_and_stores_nothing(pool: PgPool) {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(Users::new(pool.clone()));
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(router(&store, &auth).serve_with_incoming(incoming));
    let mut login = FleetCliLoginClient::new(channel(addr));
    for request in [loopback_start(), device_start()] {
        let status = login.start_cli_login(request).await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(status.message(), "sign-in not available");
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM cli_login_request")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}
