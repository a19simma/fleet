//! The internal listener serves Web Push (ADR-0129) from the same parts as the public one: a
//! `Subscribe` through `internal_router` stores a subscription. The test needs a Postgres
//! superuser URL in `DATABASE_URL` and lives in the integration binary because it binds a
//! socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fleet_proto::v1::SubscribeRequest;
use fleet_proto::v1::fleet_push_client::FleetPushClient;
use fleet_server::auth::BearerAuth;
use fleet_server::auth::client_identity::{ClientIdentity, VerifyClient, VerifyFuture};
use fleet_server::config::{ClientSubject, Token};
use fleet_server::cred::FileSealer;
use fleet_server::cred::users::Users;
use fleet_server::push::{
    Push, PushPost, PushSender, PushStore, PushTransport, TransportError, VapidKey, VapidSubject,
};
use fleet_server::service::{UpdateRelay, internal_router};
use fleet_server::store::Store;
use hyper::header::HeaderMap;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use sqlx::PgPool;
use tonic::Request;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const DEVICE: &str = "https://fcm.googleapis.com/fcm/send/alice-device";

static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

struct Trusted;

impl VerifyClient for Trusted {
    fn verify_headers<'a>(&'a self, _: &'a HeaderMap) -> VerifyFuture<'a> {
        Box::pin(std::future::ready(Ok(ClientSubject::parse(
            "system:serviceaccount:fleet:fleet-ui",
        )
        .unwrap())))
    }
}

struct Silent;

#[tonic::async_trait]
impl PushTransport for Silent {
    async fn post(&self, _: &PushPost<'_>) -> Result<hyper::StatusCode, TransportError> {
        Ok(hyper::StatusCode::CREATED)
    }
}

fn sealer() -> Arc<FileSealer> {
    let path = std::env::temp_dir().join(format!(
        "fleet-internal-push-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    Arc::new(sealer.unwrap())
}

fn vapid_key() -> VapidKey {
    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .unwrap();
    let pem = pem::encode(&pem::Pem::new("PRIVATE KEY", pkcs8.as_ref().to_vec()));
    VapidKey::from_pem(&pem, VapidSubject::parse("mailto:ops@example.com").unwrap()).unwrap()
}

#[sqlx::test]
async fn the_internal_listener_stores_a_push_subscription(pool: PgPool) {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let users = Users::new(pool.clone());
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(users.clone());
    let push_store = PushStore::new(pool.clone(), sealer());
    let sender = PushSender::new(push_store.clone(), vapid_key(), Arc::new(Silent))
        .with_retry_delay(Duration::ZERO);
    let push = Push::new(push_store.clone(), sender);
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(
        internal_router(
            &store,
            &ClientIdentity::new(Trusted),
            &auth,
            (None, None, UpdateRelay::default(), None, None),
            (None, Some(push), None),
        )
        .serve_with_incoming(incoming),
    );
    let alice: i64 =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let made = users.create_api_token(alice, "phone").await.unwrap();
    let token = String::from_utf8(made.token.expose().to_vec()).unwrap();
    let mut point = vec![4_u8];
    point.extend([7_u8; 64]);
    let mut request = Request::new(SubscribeRequest {
        endpoint: DEVICE.to_owned(),
        p256dh: URL_SAFE_NO_PAD.encode(point),
        auth: URL_SAFE_NO_PAD.encode([9_u8; 16]),
    });
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}")).unwrap(),
    );
    let channel: Channel = Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy();

    FleetPushClient::new(channel)
        .subscribe(request)
        .await
        .unwrap();

    let devices = push_store.devices(alice).await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].service_host, "fcm.googleapis.com");
}
