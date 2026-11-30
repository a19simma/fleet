//! Account RPCs from a browser session whose user an admin deletes after the session check.
//! The handler finds no user row under its lock and must answer `UNAUTHENTICATED` with the
//! fixed session message, write nothing and log nothing at error level. The test needs a
//! Postgres superuser URL in `DATABASE_URL` and lives in its own binary because it binds a
//! socket and installs a global tracing subscriber.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code asserts by panicking"
)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_proto::v1::fleet_account_client::FleetAccountClient;
use fleet_proto::v1::{CreateApiTokenReply, CreateApiTokenRequest, DeletePasskeyRequest};
use fleet_server::auth::client_identity::{ClientIdentity, VerifyClient, VerifyFuture};
use fleet_server::auth::{BearerAuth, CSRF_HEADER, SESSION_HEADER, SESSION_INVALID};
use fleet_server::config::{ClientSubject, Token};
use fleet_server::cred::users::Users;
use fleet_server::service::{UpdateRelay, internal_router};
use fleet_server::store::Store;
use hyper::header::HeaderMap;
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Response, Status};
use tracing_subscriber::layer::{Context, SubscriberExt};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const CSRF: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const COOKIE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const LOCK_WAIT_DEADLINE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);
const CONTROL: &str = "positive control";

#[derive(Clone, Default)]
struct Errors(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Errors {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::ERROR {
            self.0
                .lock()
                .unwrap()
                .push(event.metadata().target().to_owned());
        }
    }
}

impl Errors {
    fn install() -> Self {
        let errors = Self::default();
        tracing::subscriber::set_global_default(
            tracing_subscriber::registry().with(errors.clone()),
        )
        .unwrap();
        tracing::error!(target: "control", "{CONTROL}");
        assert_eq!(errors.take(), ["control"], "the capture saw no error event");
        errors
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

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
    addr: SocketAddr,
    pool: PgPool,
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
        internal_router(
            &store,
            &ClientIdentity::new(Trusted),
            &auth,
            (None, None, UpdateRelay::default(), None, None),
            (None, None, None),
        )
        .serve_with_incoming(incoming),
    );
    Rig { addr, pool }
}

async fn alice(pool: &PgPool) -> (i64, i64) {
    let user: i64 =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO web_sessions (id_hash, user_id, csrf, expires_at, last_seen) \
         VALUES (sha256($1::bytea), $2, $3, now() + interval '1 hour', now())",
    )
    .bind(COOKIE.as_bytes())
    .bind(user)
    .bind(CSRF)
    .execute(pool)
    .await
    .unwrap();
    let mut key = 0;
    for credential in [b"one".as_slice(), b"two".as_slice()] {
        key = sqlx::query_scalar(
            "INSERT INTO passkeys (user_id, credential_id, public_key) VALUES ($1, $2, $3) \
             RETURNING id",
        )
        .bind(user)
        .bind(credential)
        .bind(b"key".as_slice())
        .fetch_one(pool)
        .await
        .unwrap();
    }
    (user, key)
}

fn browser<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert(SESSION_HEADER, MetadataValue::try_from(COOKIE).unwrap());
    request
        .metadata_mut()
        .insert(CSRF_HEADER, MetadataValue::try_from(CSRF).unwrap());
    request
}

async fn wait_for_lock_waiter(pool: &PgPool) {
    let deadline = tokio::time::Instant::now() + LOCK_WAIT_DEADLINE;
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND query LIKE 'SELECT id FROM users WHERE id = $1 FOR UPDATE'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the handler never waited on the user lock"
        );
        tokio::time::sleep(POLL).await;
    }
}

async fn delete_during<T, F>(rig: &Rig, user: i64, call: F) -> Result<Response<T>, Status>
where
    T: Send + 'static,
    F: Future<Output = Result<Response<T>, Status>> + Send + 'static,
{
    let mut admin = rig.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(user)
        .fetch_one(&mut *admin)
        .await
        .unwrap();
    let pending = tokio::spawn(call);
    wait_for_lock_waiter(&rig.pool).await;
    for statement in [
        "DELETE FROM passkeys WHERE user_id = $1",
        "DELETE FROM api_tokens WHERE user_id = $1",
        "DELETE FROM web_sessions WHERE user_id = $1",
        "DELETE FROM users WHERE id = $1",
    ] {
        sqlx::query(statement)
            .bind(user)
            .execute(&mut *admin)
            .await
            .unwrap();
    }
    admin.commit().await.unwrap();
    tokio::time::timeout(LOCK_WAIT_DEADLINE, pending)
        .await
        .unwrap()
        .unwrap()
}

fn assert_unauthenticated<T: std::fmt::Debug>(result: Result<T, Status>) {
    let status = result.expect_err("the call passed");
    assert_eq!(status.code(), Code::Unauthenticated, "{status:?}");
    assert_eq!(status.message(), SESSION_INVALID);
}

async fn rows(pool: &PgPool, table_query: &'static str, user: i64) -> i64 {
    sqlx::query_scalar(table_query)
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn account_calls_from_a_user_deleted_after_the_session_check_are_unauthenticated(
    pool: PgPool,
) {
    let errors = Errors::install();
    let rig = start(pool).await;

    let (user, key) = alice(&rig.pool).await;
    let mut client = FleetAccountClient::new(channel(rig.addr));
    let deleted = delete_during(&rig, user, async move {
        client
            .delete_passkey(browser(DeletePasskeyRequest { id: key }))
            .await
    })
    .await;
    assert_unauthenticated(deleted);
    assert_eq!(errors.take(), Vec::<String>::new());
    assert_eq!(
        rows(
            &rig.pool,
            "SELECT count(*) FROM passkeys WHERE user_id = $1",
            user
        )
        .await,
        0
    );

    let (user, _) = alice(&rig.pool).await;
    let mut client = FleetAccountClient::new(channel(rig.addr));
    let created: Result<Response<CreateApiTokenReply>, Status> =
        delete_during(&rig, user, async move {
            client
                .create_api_token(browser(CreateApiTokenRequest {
                    label: "t".to_owned(),
                }))
                .await
        })
        .await;
    assert_unauthenticated(created);
    assert_eq!(errors.take(), Vec::<String>::new());
    assert_eq!(
        rows(
            &rig.pool,
            "SELECT count(*) FROM api_tokens WHERE user_id = $1",
            user
        )
        .await,
        0
    );
    assert_eq!(
        rows(
            &rig.pool,
            "SELECT count(*) FROM api_tokens WHERE user_id <> $1",
            user
        )
        .await,
        0
    );
}

fn channel(addr: SocketAddr) -> Channel {
    Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy()
}
