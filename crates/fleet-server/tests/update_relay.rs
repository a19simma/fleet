//! The release feed through the real heartbeat path: a poller over an injected source fills the
//! cache and `HeartbeatReply` carries the cached pair, and a manifest whose target URLs leave the
//! configured release path never reaches a reply (ADR-0085). A `ReleaseFeed` over the
//! `git_hosts` store follows the admin private-address grant of its release host per poll. The tests need a Postgres superuser URL
//! in `DATABASE_URL`, which `#[sqlx::test]` reads to create one database per test. They live in
//! their own binary because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::time::Duration;

use fleet_core::host::{Host, HostName};
use fleet_proto::UpdateHost;
use fleet_proto::v1::fleet_ingest_client::FleetIngestClient;
use fleet_proto::v1::fleet_ingest_server::FleetIngestServer;
use fleet_proto::v1::{HeartbeatReply, HeartbeatRequest};
use fleet_server::config::UpdateRepo;
use fleet_server::cred::https::{FetchError, ForgeGet, ForgeReply, ForgeTransport};
use fleet_server::cred::pinned::vet_all;
use fleet_server::cred::release::{ReleaseFetcher, ReleaseRefusal};
use fleet_server::hosts::{ApproveOutcome, HostStore, RevokeOutcome};
use fleet_server::service::{FleetService, UpdateRelay};
use fleet_server::store::Store;
use fleet_server::update_feed::{
    CycleOutcome, FeedCache, FeedPoller, FeedSource, GateOutcome, ReleaseFeed, ReleasePath,
    SystemJitter,
};
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint, Server};
use tonic_prost::prost::Message;
use tonic_prost::prost::encoding::{DecodeContext, WireType, decode_key, skip_field};

const WAIT: Duration = Duration::from_secs(30);

struct Fixed(Vec<u8>, Vec<u8>);

#[tonic::async_trait]
impl FeedSource for Fixed {
    async fn fetch_pair(&self) -> Result<(Vec<u8>, Vec<u8>), ReleaseRefusal> {
        Ok((self.0.clone(), self.1.clone()))
    }
}

struct Scripted {
    pairs: std::sync::Mutex<Vec<(Vec<u8>, Vec<u8>)>>,
    path: ReleasePath,
}

#[tonic::async_trait]
impl FeedSource for Scripted {
    async fn fetch_pair(&self) -> Result<(Vec<u8>, Vec<u8>), ReleaseRefusal> {
        let mut pairs = self.pairs.lock().unwrap();
        if pairs.is_empty() {
            return Err(ReleaseRefusal::Unavailable);
        }
        Ok(pairs.remove(0))
    }

    fn release_path(&self) -> Option<&ReleasePath> {
        Some(&self.path)
    }
}

fn manifest(seq: u64, url: &str) -> Vec<u8> {
    format!(
        r#"{{"version":"0.5.3","min_protocol":1,"seq":{seq},"targets":{{"x86_64-unknown-linux-gnu":{{"sha256":"{}","size":1,"url":"{url}"}}}}}}"#,
        "a".repeat(64)
    )
    .into_bytes()
}

async fn serve(pool: PgPool, relay: UpdateRelay) -> Channel {
    let store = Store::new(pool);
    store.migrate().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let service = FleetService::new(store).with_update(relay);
    tokio::spawn(
        Server::builder()
            .add_service(FleetIngestServer::new(service))
            .serve_with_incoming(TcpIncoming::from(listener)),
    );
    Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy()
}

async fn heartbeat(channel: &Channel) -> HeartbeatReply {
    FleetIngestClient::new(channel.clone())
        .heartbeat(HeartbeatRequest {
            r#box: format!("box-{}", 1),
            ..HeartbeatRequest::default()
        })
        .await
        .unwrap()
        .into_inner()
}

#[sqlx::test]
async fn a_heartbeat_reply_carries_the_cached_pair(pool: PgPool) {
    let cache = FeedCache::new();
    let channel = serve(pool, UpdateRelay::from_feed(cache.clone())).await;

    let empty = heartbeat(&channel).await;
    assert_eq!(empty.update_manifest, None);
    assert_eq!(empty.update_signature, None);

    let manifest = br#"{"seq":7,"tag":"v7"}"#.to_vec();
    let signature = b"minisig-bytes".to_vec();
    let (stop_tx, stop_rx) = watch::channel(false);
    let poller = FeedPoller::new(
        Arc::new(Fixed(manifest.clone(), signature.clone())),
        cache.clone(),
        Duration::from_secs(60),
        Arc::new(SystemJitter),
    );
    let task = poller.spawn(stop_rx);
    let deadline = Instant::now() + WAIT;
    while cache.current().is_none() {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(10)).await;
    }

    let reply = heartbeat(&channel).await;
    assert_eq!(reply.update_manifest, Some(manifest));
    assert_eq!(reply.update_signature, Some(signature));

    stop_tx.send_replace(true);
    timeout(WAIT, task).await.unwrap().unwrap();
}

#[sqlx::test]
async fn foreign_manifest_never_reaches_the_heartbeat_reply(pool: PgPool) {
    let good = manifest(
        5,
        "https://forge.example/simon/fleet-releases/releases/download/v0.5.3/fleetd.tar.gz",
    );
    let foreign = manifest(
        6,
        "https://evil.example/simon/fleet-releases/releases/download/v0.5.4/fleetd.tar.gz",
    );
    let source = Arc::new(Scripted {
        pairs: std::sync::Mutex::new(vec![
            (good.clone(), b"sig-good".to_vec()),
            (foreign, b"sig-foreign".to_vec()),
        ]),
        path: ReleasePath::new(
            &UpdateHost::parse("forge.example").unwrap(),
            &UpdateRepo::parse("simon/fleet-releases").unwrap(),
        ),
    });
    let cache = FeedCache::new();
    let channel = serve(pool, UpdateRelay::from_feed(cache.clone())).await;
    let mut poller = FeedPoller::new(
        source,
        cache.clone(),
        Duration::from_secs(60),
        Arc::new(SystemJitter),
    );

    assert_eq!(
        poller.poll_once().await,
        CycleOutcome::Gate(GateOutcome::First)
    );
    let first = heartbeat(&channel).await;
    assert_eq!(first.update_manifest, Some(good.clone()));

    assert_eq!(
        poller.poll_once().await,
        CycleOutcome::Gate(GateOutcome::ForeignUrl)
    );
    let reply = heartbeat(&channel).await;
    assert_eq!(reply.update_manifest, Some(good));
    assert_eq!(reply.update_signature, Some(b"sig-good".to_vec()));
}

#[sqlx::test]
async fn heartbeat_reply_carries_only_fields_1_to_3(pool: PgPool) {
    let cache = FeedCache::new();
    let channel = serve(pool, UpdateRelay::from_feed(cache.clone())).await;
    cache.offer(br#"{"seq":7}"#, b"minisig-bytes");
    let reply = heartbeat(&channel).await;
    assert_eq!(reply.update_signature, Some(b"minisig-bytes".to_vec()));

    let bytes = reply.encode_to_vec();
    let mut buf = bytes.as_slice();
    let mut seen = Vec::new();
    while !buf.is_empty() {
        let (tag, wire_type) = decode_key(&mut buf).unwrap();
        let expected = if tag == 1 {
            WireType::Varint
        } else {
            WireType::LengthDelimited
        };
        assert_eq!(wire_type, expected, "field {tag}");
        seen.push(tag);
        skip_field(wire_type, tag, &mut buf, DecodeContext::default()).unwrap();
    }
    assert!(seen.iter().all(|tag| (1..=3).contains(tag)), "{seen:?}");
    assert!(seen.contains(&2) && seen.contains(&3), "{seen:?}");
}

const RELEASE_HOST: &str = "forge.example";

fn private_ip() -> std::net::IpAddr {
    std::net::IpAddr::from([10, 0, 0, 5])
}

struct PrivateForge {
    manifest: Vec<u8>,
    reached: std::sync::Mutex<usize>,
}

#[tonic::async_trait]
impl ForgeTransport for PrivateForge {
    async fn get(&self, request: &ForgeGet<'_>) -> Result<ForgeReply, FetchError> {
        vet_all(&[private_ip()], request.allow_private, request.approved_ips)
            .map_err(|_| FetchError::Blocked)?;
        *self.reached.lock().unwrap() += 1;
        let body = if request.path.ends_with(".minisig") {
            b"sig".to_vec()
        } else {
            self.manifest.clone()
        };
        Ok(ForgeReply {
            status: hyper::StatusCode::OK,
            body,
            location: None,
        })
    }
}

struct GrantWorld {
    hosts: HostStore,
    admin: i64,
    name: HostName,
    forge: Arc<PrivateForge>,
    cache: FeedCache,
    poller: FeedPoller,
}

async fn grant_world(pool: PgPool) -> GrantWorld {
    Store::new(pool.clone()).migrate().await.unwrap();
    let admin: i64 = sqlx::query_scalar(
        "INSERT INTO users (username, is_admin) VALUES ('root', true) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let hosts = HostStore::new(pool);
    hosts
        .add(admin, &Host::user_added(RELEASE_HOST).unwrap())
        .await
        .unwrap();
    let forge = Arc::new(PrivateForge {
        manifest: manifest(
            9,
            "https://forge.example/simon/fleet-releases/releases/download/v0.5.3/fleetd.tar.gz",
        ),
        reached: std::sync::Mutex::new(0),
    });
    let fetcher = ReleaseFetcher::new(forge.clone(), UpdateHost::parse(RELEASE_HOST).unwrap())
        .with_grants(Arc::new(hosts.clone()));
    let feed = ReleaseFeed::new(fetcher, UpdateRepo::parse("simon/fleet-releases").unwrap());
    let cache = FeedCache::new();
    let poller = FeedPoller::new(
        Arc::new(feed),
        cache.clone(),
        Duration::from_secs(60),
        Arc::new(SystemJitter),
    );
    GrantWorld {
        hosts,
        admin,
        name: HostName::normalise(RELEASE_HOST).unwrap(),
        forge,
        cache,
        poller,
    }
}

#[sqlx::test]
async fn release_feed_follows_the_host_grant_and_its_revoke(pool: PgPool) {
    let mut w = grant_world(pool).await;
    assert_eq!(
        w.poller.poll_once().await,
        CycleOutcome::Fetch(ReleaseRefusal::Blocked)
    );
    assert_eq!(*w.forge.reached.lock().unwrap(), 0);
    assert!(w.cache.current().is_none());

    let approved = w
        .hosts
        .approve(w.admin, &w.name, &[private_ip()])
        .await
        .unwrap();
    assert!(matches!(approved, ApproveOutcome::Approved(_)));
    assert_eq!(
        w.poller.poll_once().await,
        CycleOutcome::Gate(GateOutcome::First)
    );
    assert_eq!(*w.forge.reached.lock().unwrap(), 2);
    let held = w.cache.current().unwrap();

    let revoked = w.hosts.revoke(w.admin, &w.name).await.unwrap();
    assert!(matches!(revoked, RevokeOutcome::Revoked(_)));
    assert_eq!(
        w.poller.poll_once().await,
        CycleOutcome::Fetch(ReleaseRefusal::Blocked)
    );
    assert_eq!(*w.forge.reached.lock().unwrap(), 2);
    assert_eq!(w.cache.current().unwrap(), held);
}

#[sqlx::test]
async fn a_failed_grant_read_refuses_and_keeps_the_last_good_pair(pool: PgPool) {
    let mut w = grant_world(pool.clone()).await;
    let approved = w
        .hosts
        .approve(w.admin, &w.name, &[private_ip()])
        .await
        .unwrap();
    assert!(matches!(approved, ApproveOutcome::Approved(_)));
    assert_eq!(
        w.poller.poll_once().await,
        CycleOutcome::Gate(GateOutcome::First)
    );
    let held = w.cache.current().unwrap();

    pool.close().await;
    assert_eq!(
        w.poller.poll_once().await,
        CycleOutcome::Fetch(ReleaseRefusal::GrantUnavailable)
    );
    assert_eq!(*w.forge.reached.lock().unwrap(), 2);
    assert_eq!(w.cache.current().unwrap(), held);
}
