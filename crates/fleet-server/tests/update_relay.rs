//! The release feed through the real heartbeat path: a poller over an injected source fills the
//! cache and `HeartbeatReply` carries the cached pair, and a manifest whose target URLs leave the
//! configured release path never reaches a reply (ADR-0085). The tests need a Postgres superuser URL
//! in `DATABASE_URL`, which `#[sqlx::test]` reads to create one database per test. They live in
//! their own binary because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::time::Duration;

use fleet_proto::UpdateHost;
use fleet_proto::v1::fleet_ingest_client::FleetIngestClient;
use fleet_proto::v1::fleet_ingest_server::FleetIngestServer;
use fleet_proto::v1::{HeartbeatReply, HeartbeatRequest};
use fleet_server::config::UpdateRepo;
use fleet_server::cred::release::ReleaseRefusal;
use fleet_server::service::{FleetService, UpdateRelay};
use fleet_server::store::Store;
use fleet_server::update_feed::{
    CycleOutcome, FeedCache, FeedPoller, FeedSource, GateOutcome, ReleasePath, SystemJitter,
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
