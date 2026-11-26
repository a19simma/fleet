//! Web Push end to end (ADR-0129): the sender, its refusals and the subscription store, with a
//! fake transport in place of the network. The Postgres tests need a superuser URL in
//! `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fleet_core::BoxName;
use fleet_proto::v1::fleet_ask_worker_server::FleetAskWorker;
use fleet_proto::v1::{SubmitAskRequest, SubmitJobRequest};
use fleet_server::auth::BoxCaller;
use fleet_server::cred::FileSealer;
use fleet_server::cred::https::tls_config;
use fleet_server::cred::pinned::{Dial, Resolve};
use fleet_server::push::{
    Fate, MAX_ATTEMPTS, PinnedPush, Push, PushEndpoint, PushKeys, PushPost, PushSender, PushStore,
    PushTransport, TransportError, VapidKey, VapidSubject,
};
use fleet_server::service::FleetService;
use fleet_server::store::Store;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use serde::Deserialize;
use sqlx::PgPool;
use tokio::net::TcpStream;
use tonic::Request;

const FCM: &str = "https://fcm.googleapis.com/fcm/send/alice-device";
const MOZILLA: &str = "https://updates.push.services.mozilla.com/wpush/v2/bob-device";
const DECISION: &str = r#"{"kind":"decision","key":"d1","question":"Which store?","options":[{"key":"pg","label":"Postgres"},{"key":"sqlite","label":"SQLite"}],"recommended_key":"pg","default_key":"pg"}"#;
const PLAN: &str = r#"{"kind":"plan","summary":"Add asks","steps":[{"key":"s1","title":"Schema","risk":"low"},{"key":"s2","title":"Service","risk":"medium","depends_on":["s1"]}],"open_decisions":[{"key":"d1","question":"Which store?","options":[{"key":"pg","label":"Postgres"},{"key":"sqlite","label":"SQLite"}],"affects_step_keys":["s1"]},{"key":"d2","question":"Which queue?","options":[{"key":"a","label":"A"},{"key":"b","label":"B"}],"affects_step_keys":["s2"]}]}"#;

static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone)]
struct Seen {
    host: String,
    authorization: String,
    ttl_s: u32,
    topic: String,
    urgency: String,
}

struct Fake {
    status: Mutex<u16>,
    seen: Mutex<Vec<Seen>>,
}

impl Fake {
    fn new(status: u16) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(status),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

#[tonic::async_trait]
impl PushTransport for Fake {
    async fn post(&self, post: &PushPost<'_>) -> Result<hyper::StatusCode, TransportError> {
        self.seen.lock().unwrap().push(Seen {
            host: post.endpoint.host().to_owned(),
            authorization: post.authorization.to_str().unwrap().to_owned(),
            ttl_s: post.ttl_s,
            topic: post.topic.to_owned(),
            urgency: post.urgency.to_owned(),
        });
        Ok(hyper::StatusCode::from_u16(*self.status.lock().unwrap()).unwrap())
    }
}

fn vapid_key() -> VapidKey {
    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .unwrap();
    let pem = pem::encode(&pem::Pem::new("PRIVATE KEY", pkcs8.as_ref().to_vec()));
    VapidKey::from_pem(&pem, VapidSubject::parse("mailto:ops@example.com").unwrap()).unwrap()
}

#[test]
fn a_pkcs8_pem_with_a_trailing_newline_is_accepted() {
    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .unwrap();
    let pem = pem::encode(&pem::Pem::new("PRIVATE KEY", pkcs8.as_ref().to_vec()));
    let subject = VapidSubject::parse("mailto:ops@example.com").unwrap();
    assert!(VapidKey::from_pem(&format!("{pem}\n"), subject).is_ok());
}

#[test]
fn a_sec1_pem_is_refused() {
    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .unwrap();
    let pem = pem::encode(&pem::Pem::new("EC PRIVATE KEY", pkcs8.as_ref().to_vec()));
    let subject = VapidSubject::parse("mailto:ops@example.com").unwrap();
    assert_eq!(
        VapidKey::from_pem(&pem, subject).unwrap_err(),
        fleet_server::push::VapidError::Key
    );
}

fn keys() -> PushKeys {
    let mut point = vec![4_u8];
    point.extend([7_u8; 64]);
    PushKeys::parse(
        &URL_SAFE_NO_PAD.encode(point),
        &URL_SAFE_NO_PAD.encode([9_u8; 16]),
    )
    .unwrap()
}

fn sealer() -> Arc<FileSealer> {
    let path = std::env::temp_dir().join(format!(
        "fleet-push-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    Arc::new(sealer.unwrap())
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

struct World {
    svc: FleetService,
    pool: PgPool,
    store: PushStore,
    sender: PushSender,
    fake: Arc<Fake>,
    alice: i64,
    bob: i64,
    job: String,
}

async fn world(pool: PgPool, status: u16, window: Duration) -> World {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let job = store
        .submit_job_for(
            Some(alice),
            &SubmitJobRequest {
                idempotency_key: "a".to_owned(),
                prompt: "p".to_owned(),
                repo: "https://example.com/o/r.git".to_owned(),
                base_ref: "main".to_owned(),
                open_pr: false,
                agent: String::new(),
                profile: String::new(),
                environment: String::new(),
                platform_off: false,
                claude_login: String::new(),
            },
        )
        .await
        .unwrap()
        .job_id;
    store
        .claim_job_for(&BoxName::new(&bx()).unwrap(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    let push_store = PushStore::new(pool.clone(), sealer());
    let fake = Fake::new(status);
    let sender = PushSender::new(push_store.clone(), vapid_key(), fake.clone())
        .with_retry_delay(Duration::ZERO)
        .with_dedupe_window(window);
    let svc =
        FleetService::new(store).with_push(Some(Push::new(push_store.clone(), sender.clone())));
    World {
        svc,
        pool,
        store: push_store,
        sender,
        fake,
        alice,
        bob,
        job,
    }
}

fn bx() -> String {
    format!("box-{}", 1)
}

impl World {
    async fn submit(&self, spec: &str) {
        sqlx::query("UPDATE ask_version SET created_at = created_at - interval '1 minute'")
            .execute(&self.pool)
            .await
            .unwrap();
        let mut request = Request::new(SubmitAskRequest {
            job_id: self.job.clone(),
            attempt: 1,
            r#box: bx(),
            idempotency_key: "k1".to_owned(),
            ask_id: None,
            spec_json: spec.to_owned(),
        });
        request.extensions_mut().insert(BoxCaller {
            token_id: 1,
            user_id: self.alice,
            box_name: bx(),
        });
        self.svc.submit_ask(request).await.unwrap();
    }

    async fn subscribe(&self, user: i64, endpoint: &str) {
        self.store
            .subscribe(user, &PushEndpoint::parse(endpoint).unwrap(), &keys())
            .await
            .unwrap();
    }

    async fn posts(&self, at_least: usize) -> Vec<Seen> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.fake.seen().len() < at_least && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.fake.seen()
    }
}

#[derive(Deserialize)]
struct Claims {
    aud: String,
    exp: u64,
    sub: String,
}

#[sqlx::test]
async fn submit_posts_once_with_a_valid_vapid_token(pool: PgPool) {
    let world = world(pool, 201, Duration::from_secs(30)).await;
    world.subscribe(world.alice, FCM).await;
    world.submit(DECISION).await;

    let seen = world.posts(1).await;
    assert_eq!(seen.len(), 1);
    let post = &seen[0];
    assert_eq!(post.host, "fcm.googleapis.com");
    assert_eq!(
        (post.ttl_s, post.topic.as_str(), post.urgency.as_str()),
        (3600, "fleet-ask", "normal")
    );

    let (token, key) = post
        .authorization
        .strip_prefix("vapid t=")
        .unwrap()
        .split_once(", k=")
        .unwrap();
    assert_eq!(key, world.sender.public_key());
    let point = URL_SAFE_NO_PAD.decode(key).unwrap();
    let decoding = DecodingKey::from_ec_components(
        &URL_SAFE_NO_PAD.encode(&point[1..33]),
        &URL_SAFE_NO_PAD.encode(&point[33..65]),
    )
    .unwrap();
    let mut validation = Validation::new(Algorithm::ES256);
    validation.set_audience(&["https://fcm.googleapis.com"]);
    let claims = jsonwebtoken::decode::<Claims>(token, &decoding, &validation)
        .unwrap()
        .claims;
    assert_eq!(claims.aud, "https://fcm.googleapis.com");
    assert_eq!(claims.sub, "mailto:ops@example.com");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(claims.exp > now && claims.exp - now < 24 * 3600);
}

#[sqlx::test]
async fn another_users_subscription_is_never_sent_to(pool: PgPool) {
    let world = world(pool, 201, Duration::from_secs(30)).await;
    world.subscribe(world.alice, FCM).await;
    world.subscribe(world.bob, MOZILLA).await;
    world.submit(DECISION).await;

    let hosts: Vec<_> = world.posts(1).await.into_iter().map(|s| s.host).collect();
    assert_eq!(hosts, ["fcm.googleapis.com"]);
}

#[sqlx::test]
async fn a_plan_with_open_decisions_pushes_once_not_per_child(pool: PgPool) {
    let world = world(pool, 201, Duration::ZERO).await;
    world.subscribe(world.alice, FCM).await;
    world.submit(PLAN).await;

    assert_eq!(world.posts(1).await.len(), 1);
}

#[sqlx::test]
async fn a_replayed_submit_does_not_push_again(pool: PgPool) {
    let world = world(pool, 201, Duration::ZERO).await;
    world.subscribe(world.alice, FCM).await;
    world.submit(DECISION).await;
    world.submit(DECISION).await;

    assert_eq!(world.posts(1).await.len(), 1);
}

#[sqlx::test]
async fn a_gone_subscription_is_deleted(pool: PgPool) {
    let world = world(pool, 410, Duration::from_secs(30)).await;
    world.subscribe(world.alice, FCM).await;
    assert_eq!(world.store.devices(world.alice).await.unwrap().len(), 1);

    world.sender.deliver(world.alice).await;

    assert_eq!(world.store.devices(world.alice).await.unwrap().len(), 0);
}

#[sqlx::test]
async fn a_failing_service_gets_a_capped_number_of_tries(pool: PgPool) {
    let world = world(pool, 503, Duration::from_secs(30)).await;
    let endpoint = PushEndpoint::parse(FCM).unwrap();

    assert_eq!(world.sender.send_one(&endpoint).await, Fate::Failed);

    assert_eq!(world.fake.seen().len(), MAX_ATTEMPTS as usize);
}

#[test]
fn endpoints_outside_the_allowlist_are_refused() {
    for raw in [
        "https://evil.example/push/1",
        "http://fcm.googleapis.com/fcm/send/1",
        "https://fcm.googleapis.com.evil.example/1",
        "https://fcm.googleapis.com:8443/fcm/send/1",
        "https://user@fcm.googleapis.com/fcm/send/1",
        "https://fcm.googleapis.com/fcm/send/1#frag",
        "https://10.0.0.1/push",
        "https://localhost/push",
        "https://push.apple.com/1",
    ] {
        assert!(PushEndpoint::parse(raw).is_err(), "{raw}");
    }
    assert!(PushEndpoint::parse(FCM).is_ok());
}

struct Private;

#[tonic::async_trait]
impl Resolve for Private {
    async fn resolve(&self, _host: &str) -> io::Result<Vec<IpAddr>> {
        Ok(vec![
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)),
        ])
    }
}

struct Counting(Arc<AtomicUsize>);

#[tonic::async_trait]
impl Dial for Counting {
    async fn dial(&self, _addr: SocketAddr) -> io::Result<TcpStream> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(io::ErrorKind::ConnectionRefused.into())
    }
}

#[tokio::test]
async fn an_endpoint_resolving_to_a_private_address_is_never_dialled() {
    let dials = Arc::new(AtomicUsize::new(0));
    let transport = PinnedPush::new(Private, Counting(dials.clone()), tls_config().unwrap());
    let key = vapid_key();
    let endpoint = PushEndpoint::parse(FCM).unwrap();
    let authorization = key
        .authorization("https://fcm.googleapis.com", std::time::SystemTime::now())
        .unwrap();

    let result = transport
        .post(&PushPost {
            endpoint: &endpoint,
            authorization: &authorization,
            ttl_s: 60,
            topic: "t",
            urgency: "normal",
        })
        .await;

    assert_eq!(result.unwrap_err(), TransportError::Blocked);
    assert_eq!(dials.load(Ordering::Relaxed), 0);
}
