//! The client identity layer on the internal listener (ADR-0082) over a real tonic server.
//! `x-fleet-client` is checked before the bearer token or session, so a refused caller never
//! reaches the user store; the public listener ignores the header. The tests need a Postgres
//! superuser URL in `DATABASE_URL` and live in their own binary because each binds sockets.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code asserts by panicking"
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use fleet_proto::v1::fleet_account_client::FleetAccountClient;
use fleet_proto::v1::fleet_jobs_client::FleetJobsClient;
use fleet_proto::v1::fleet_session_client::FleetSessionClient;
use fleet_proto::v1::{GetSessionRequest, ListApiTokensRequest, SubmitJobRequest};
use fleet_server::auth::client_identity::ClientIdentity;
use fleet_server::auth::client_verifier::{
    CLIENT_HEADER, ClientVerifier, KeySource, KeySourceError, REFUSED_MESSAGE, SystemClock,
};
use fleet_server::auth::{BearerAuth, CSRF_HEADER, SESSION_HEADER, SESSION_NOT_ON_LISTENER};
use fleet_server::config::{ClientSubject, INTERNAL_AUDIENCE, Token};
use fleet_server::cred::users::Users;
use fleet_server::service::{UpdateRelay, internal_router, router};
use fleet_server::store::Store;
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const CSRF: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const COOKIE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ISS: &str = "https://kubernetes.default.svc.cluster.local";
const SUB: &str = "system:serviceaccount:fleet:fleet-poc";
const OTHER_SUB: &str = "system:serviceaccount:fleet:intruder";

struct Keys(Vec<u8>);

impl KeySource for Keys {
    fn fetch(&self) -> impl Future<Output = Result<Vec<u8>, KeySourceError>> + Send {
        std::future::ready(Ok(self.0.clone()))
    }
}

struct Signer {
    enc: EncodingKey,
    jwk: Jwk,
}

fn signer() -> Signer {
    let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let enc = EncodingKey::from_ec_der(&pair.serialize_der());
    let mut jwk = Jwk::from_encoding_key(&enc, Algorithm::ES256).unwrap();
    jwk.common.key_id = Some("k1".to_owned());
    Signer { enc, jwk }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn token(signer: &Signer, sub: &str) -> String {
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("k1".to_owned());
    let claims = json!({
        "iss": ISS,
        "aud": INTERNAL_AUDIENCE,
        "sub": sub,
        "exp": now() + 600,
        "nbf": now(),
        "iat": now(),
    });
    jsonwebtoken::encode(&header, &claims, &signer.enc).unwrap()
}

struct Rig {
    internal: SocketAddr,
    public: SocketAddr,
    pool: PgPool,
    users: Users,
    reads: Arc<AtomicUsize>,
    good: String,
    stranger: String,
    intruder: String,
}

async fn counting_pool(pool: &PgPool, reads: &Arc<AtomicUsize>) -> PgPool {
    let on_connect = Arc::clone(reads);
    let on_acquire = Arc::clone(reads);
    PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |_, _| {
            on_connect.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(())))
        })
        .before_acquire(move |_, _| {
            on_acquire.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(true)))
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

async fn start(pool: PgPool) -> Rig {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(Users::new(counting_pool(&pool, &reads).await));
    let trusted = signer();
    let body = serde_json::to_vec(&json!({ "keys": [&trusted.jwk] })).unwrap();
    let verifier = ClientVerifier::with_clock(
        ISS.to_owned(),
        vec![ClientSubject::parse(SUB).unwrap()],
        Keys(body),
        SystemClock,
    );
    let client = ClientIdentity::new(verifier);
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let internal = incoming.local_addr().unwrap();
    tokio::spawn(
        internal_router(
            &store,
            &client,
            &auth,
            (None, None, UpdateRelay::default(), None, None),
            (None, None, None),
        )
        .serve_with_incoming(incoming),
    );
    let outside = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let public = outside.local_addr().unwrap();
    tokio::spawn(router(&store, &auth).serve_with_incoming(outside));
    let alice: i64 =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO web_sessions (id_hash, user_id, csrf, expires_at, last_seen) \
         VALUES (sha256($1::bytea), $2, $3, now() + interval '1 hour', now())",
    )
    .bind(COOKIE.as_bytes())
    .bind(alice)
    .bind(CSRF)
    .execute(&pool)
    .await
    .unwrap();
    reads.store(0, Ordering::SeqCst);
    Rig {
        internal,
        public,
        users: Users::new(pool.clone()),
        pool,
        reads,
        good: token(&trusted, SUB),
        stranger: token(&signer(), SUB),
        intruder: token(&trusted, OTHER_SUB),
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

fn with_client<T>(mut request: Request<T>, client: &[&str]) -> Request<T> {
    for value in client {
        request.metadata_mut().append(CLIENT_HEADER, header(value));
    }
    request
}

fn browser<T>(message: T, client: &[&str]) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert(SESSION_HEADER, header(COOKIE));
    request.metadata_mut().insert(CSRF_HEADER, header(CSRF));
    with_client(request, client)
}

fn bearer<T>(message: T, token: &str, client: &[&str]) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", header(&format!("Bearer {token}")));
    with_client(request, client)
}

fn refused<T: std::fmt::Debug>(result: Result<T, Status>) {
    let status = result.expect_err("the request passed");
    assert_eq!(status.code(), Code::Unauthenticated, "{status:?}");
    assert_eq!(status.message(), REFUSED_MESSAGE);
}

async fn api_token(rig: &Rig) -> String {
    let alice: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'alice'")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    let token = rig.users.create_api_token(alice, "t").await.unwrap();
    String::from_utf8(token.token.expose().to_vec()).unwrap()
}

fn job() -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: "k".to_owned(),
        prompt: "add hello.txt".to_owned(),
        repo: "https://example.com/org/repo.git".to_owned(),
        base_ref: "main".to_owned(),
        open_pr: false,
        agent: String::new(),
        profile: String::new(),
        environment: String::new(),
        platform_off: false,
        claude_login: String::new(),
    }
}

async fn jobs(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM jobs")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn rejected_client_never_reads_session_store(pool: PgPool) {
    let rig = start(pool).await;
    let mut session = FleetSessionClient::new(channel(rig.internal));
    let hostile: [&[&str]; 6] = [
        &[],
        &[""],
        &["not-a-token"],
        &[&rig.stranger],
        &[&rig.intruder],
        &[&rig.good, &rig.good],
    ];
    for client in hostile {
        refused(
            session
                .get_session(browser(GetSessionRequest {}, client))
                .await,
        );
        assert_eq!(rig.reads.load(Ordering::SeqCst), 0, "{client:?}");
    }
    session
        .get_session(browser(GetSessionRequest {}, &[&rig.good]))
        .await
        .unwrap();
    assert!(
        rig.reads.load(Ordering::SeqCst) > 0,
        "the counter saw no read"
    );
}

#[sqlx::test]
async fn bearer_in_authorization_without_client_token_refused(pool: PgPool) {
    let rig = start(pool).await;
    let token = api_token(&rig).await;
    let mut account = FleetAccountClient::new(channel(rig.internal));
    let mut submit = FleetJobsClient::new(channel(rig.internal));
    for client in [&[][..], &[rig.stranger.as_str()][..]] {
        refused(
            account
                .list_api_tokens(bearer(ListApiTokensRequest {}, &token, client))
                .await,
        );
        refused(submit.submit_job(bearer(job(), CLIENT, client)).await);
    }
    assert_eq!(rig.reads.load(Ordering::SeqCst), 0);
    assert_eq!(jobs(&rig.pool).await, 0);
    let listed = account
        .list_api_tokens(bearer(ListApiTokensRequest {}, &token, &[&rig.good]))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.tokens.len(), 1);
}

#[sqlx::test]
async fn valid_client_and_session_reaches_handler(pool: PgPool) {
    let rig = start(pool).await;
    let reply = FleetSessionClient::new(channel(rig.internal))
        .get_session(browser(GetSessionRequest {}, &[&rig.good]))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.username, "alice");
    assert_eq!(reply.csrf, CSRF);
}

#[sqlx::test]
async fn public_listener_ignores_client_header(pool: PgPool) {
    let rig = start(pool).await;
    let token = api_token(&rig).await;
    let mut account = FleetAccountClient::new(channel(rig.public));
    for client in [&[][..], &["not-a-token"][..], &[rig.stranger.as_str()][..]] {
        let listed = account
            .list_api_tokens(bearer(ListApiTokensRequest {}, &token, client))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(listed.tokens.len(), 1, "{client:?}");
    }
    let status = FleetSessionClient::new(channel(rig.public))
        .get_session(browser(GetSessionRequest {}, &[&rig.good]))
        .await
        .expect_err("a session passed on the public listener");
    assert_eq!(status.code(), Code::PermissionDenied);
    assert_eq!(status.message(), SESSION_NOT_ON_LISTENER);
}
