//! The release feed through the real heartbeat path: a poller over an injected source fills the
//! cache and `HeartbeatReply` carries the cached pair, and a manifest whose target URLs leave the
//! configured release path never reaches a reply (ADR-0085). A `ReleaseFeed` over the
//! `git_hosts` store follows the admin private-address grant of its release host per poll. The
//! tests need a Postgres superuser URL in `DATABASE_URL`, which `#[sqlx::test]` reads to create
//! one database per test. They live in their own binary because each one binds a socket.

#![expect(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test code asserts by panicking"
)]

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
use fleet_server::cred::release::{
    GrantLookupFailed, ReleaseFetcher, ReleaseGrants, ReleaseRefusal,
};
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

enum Step {
    Pair(Vec<u8>, Vec<u8>),
    Refuse(ReleaseRefusal),
    Hang,
}

struct Script {
    steps: std::sync::Mutex<std::collections::VecDeque<Step>>,
    starts: std::sync::Mutex<Vec<Instant>>,
}

impl Script {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            steps: std::sync::Mutex::new(steps.into()),
            starts: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn count(&self) -> usize {
        self.starts.lock().unwrap().len()
    }

    fn gaps(&self) -> Vec<Duration> {
        self.starts
            .lock()
            .unwrap()
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect()
    }
}

#[tonic::async_trait]
impl FeedSource for Script {
    async fn fetch_pair(&self) -> Result<(Vec<u8>, Vec<u8>), ReleaseRefusal> {
        self.starts.lock().unwrap().push(Instant::now());
        let step = self.steps.lock().unwrap().pop_front();
        match step {
            Some(Step::Pair(m, s)) => Ok((m, s)),
            Some(Step::Refuse(refusal)) => Err(refusal),
            Some(Step::Hang) => std::future::pending().await,
            None => Err(ReleaseRefusal::Unavailable),
        }
    }
}

struct Steady(i32);

impl fleet_server::update_feed::Jitter for Steady {
    fn permille(&self) -> i32 {
        self.0
    }
}

fn pair(seq: u64, signature: &[u8]) -> Step {
    Step::Pair(
        manifest(
            seq,
            "https://forge.example/o/r/releases/download/v1/f.tar.gz",
        ),
        signature.to_vec(),
    )
}

fn down() -> Step {
    Step::Refuse(ReleaseRefusal::Unavailable)
}

fn secs(values: &[u64]) -> Vec<Duration> {
    values.iter().map(|s| Duration::from_secs(*s)).collect()
}

async fn run_gaps(steps: Vec<Step>, interval: u64, jitter: i32, total: Duration) -> Vec<Duration> {
    let script = Script::new(steps);
    let poller = FeedPoller::new(
        script.clone(),
        FeedCache::new(),
        Duration::from_secs(interval),
        Arc::new(Steady(jitter)),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = poller.spawn(stop_rx);
    sleep(total).await;
    stop_tx.send(true).unwrap();
    handle.await.unwrap();
    script.gaps()
}

#[tokio::test(start_paused = true)]
async fn the_poller_waits_by_backoff_and_jitter_and_only_an_accepted_pair_resets_it() {
    type Row = (&'static str, Vec<Step>, u64, i32, u64, Vec<u64>);
    let table: [Row; 5] = [
        (
            "doubles to the cap and resets after an accepted fetch",
            vec![down(), down(), down(), pair(1, b"s"), pair(1, b"s")],
            1000,
            0,
            200 * 60,
            vec![2000, 3600, 3600, 1000],
        ),
        (
            "a rejected 200 does not reset",
            vec![
                pair(5, b"s"),
                down(),
                pair(4, b"s"),
                pair(5, b"s"),
                pair(5, b"s"),
            ],
            500,
            0,
            100 * 60,
            vec![500, 1000, 2000, 500],
        ),
        (
            "a resigned pair resets",
            vec![pair(5, b"s1"), down(), pair(5, b"s2"), pair(5, b"s2")],
            500,
            0,
            100 * 60,
            vec![500, 1000, 500],
        ),
        (
            "jitter up",
            vec![pair(1, b"s"), pair(1, b"s"), pair(1, b"s")],
            1000,
            100,
            50 * 60,
            vec![1100, 1100],
        ),
        (
            "jitter down",
            vec![pair(1, b"s"), pair(1, b"s"), pair(1, b"s")],
            1000,
            -100,
            50 * 60,
            vec![900, 900],
        ),
    ];
    for (name, steps, interval, jitter, total, expected) in table {
        let gaps = run_gaps(steps, interval, jitter, Duration::from_secs(total)).await;
        assert_eq!(gaps[..expected.len()], secs(&expected), "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_or_a_dropped_sender_ends_the_poller_even_mid_fetch() {
    let script = Script::new(vec![Step::Hang]);
    let cache = FeedCache::new();
    let poller = FeedPoller::new(
        script.clone(),
        cache.clone(),
        Duration::from_mins(15),
        Arc::new(Steady(0)),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = poller.spawn(stop_rx);
    sleep(Duration::from_secs(5000)).await;
    assert_eq!(script.count(), 1);
    assert!(!handle.is_finished());
    assert!(cache.current().is_none());
    stop_tx.send(true).unwrap();
    timeout(Duration::from_secs(1), handle)
        .await
        .unwrap()
        .unwrap();

    let script = Script::new(vec![pair(1, b"s")]);
    let poller = FeedPoller::new(
        script.clone(),
        FeedCache::new(),
        Duration::from_mins(15),
        Arc::new(Steady(0)),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = poller.spawn(stop_rx);
    sleep(Duration::from_secs(100)).await;
    stop_tx.send(true).unwrap();
    timeout(Duration::from_secs(1), handle)
        .await
        .unwrap()
        .unwrap();
    sleep(Duration::from_secs(5000)).await;
    assert_eq!(script.count(), 1);

    let poller = FeedPoller::new(
        Script::new(vec![Step::Hang]),
        FeedCache::new(),
        Duration::from_mins(15),
        Arc::new(Steady(0)),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = poller.spawn(stop_rx);
    drop(stop_tx);
    timeout(Duration::from_secs(1), handle)
        .await
        .unwrap()
        .unwrap();
}

struct Counting {
    delay: Duration,
    seen: std::sync::Mutex<Vec<String>>,
    manifest: Vec<u8>,
    signature: Vec<u8>,
}

#[tonic::async_trait]
impl ForgeTransport for Counting {
    async fn get(&self, request: &ForgeGet<'_>) -> Result<ForgeReply, FetchError> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{}{}", request.host, request.path));
        sleep(self.delay).await;
        let body = if request.path.ends_with(".minisig") {
            self.signature.clone()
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

fn sized_feed(
    delay: Duration,
    manifest: Vec<u8>,
    signature: Vec<u8>,
) -> (ReleaseFeed, Arc<Counting>) {
    let fake = Arc::new(Counting {
        delay,
        seen: std::sync::Mutex::new(Vec::new()),
        manifest,
        signature,
    });
    let feed = ReleaseFeed::new(
        ReleaseFetcher::new(fake.clone(), UpdateHost::parse(RELEASE_HOST).unwrap()),
        UpdateRepo::parse("Own-er/re.po_1").unwrap(),
    );
    (feed, fake)
}

#[tokio::test(start_paused = true)]
async fn the_release_feed_fetches_manifest_then_signature_inside_one_cycle_budget() {
    let (feed, fake) = sized_feed(Duration::ZERO, manifest(3, "u"), b"sig".to_vec());
    assert_eq!(
        feed.fetch_pair().await,
        Ok((manifest(3, "u"), b"sig".to_vec()))
    );
    assert_eq!(
        *fake.seen.lock().unwrap(),
        vec![
            "forge.example/Own-er/re.po_1/releases/download/latest/manifest.json".to_owned(),
            "forge.example/Own-er/re.po_1/releases/download/latest/manifest.json.minisig"
                .to_owned(),
        ]
    );
    let expected = ReleasePath::new(
        &UpdateHost::parse(RELEASE_HOST).unwrap(),
        &UpdateRepo::parse("Own-er/re.po_1").unwrap(),
    );
    assert_eq!(feed.release_path(), Some(&expected));
    assert!(
        expected
            .admits("https://forge.example/Own-er/re.po_1/releases/download/v1.2.3/fleetd.tar.gz")
    );

    let (slow, _) = sized_feed(Duration::from_secs(20), manifest(3, "u"), b"sig".to_vec());
    assert_eq!(slow.fetch_pair().await, Err(ReleaseRefusal::Timeout));
    let (fast, _) = sized_feed(Duration::from_secs(10), manifest(3, "u"), b"sig".to_vec());
    assert!(fast.fetch_pair().await.is_ok());
}

#[tokio::test]
async fn the_release_feed_accepts_the_caps_and_refuses_one_byte_over() {
    let at_manifest = vec![b' '; fleet_proto::MAX_MANIFEST_BYTES];
    let at_signature = vec![b'x'; fleet_proto::MAX_SIGNATURE_BYTES];
    let (feed, _) = sized_feed(Duration::ZERO, at_manifest.clone(), at_signature.clone());
    assert_eq!(feed.fetch_pair().await, Ok((at_manifest, at_signature)));

    let (feed, fake) = sized_feed(
        Duration::ZERO,
        vec![b' '; fleet_proto::MAX_MANIFEST_BYTES + 1],
        b"sig".to_vec(),
    );
    assert_eq!(feed.fetch_pair().await, Err(ReleaseRefusal::TooLarge));
    assert_eq!(fake.seen.lock().unwrap().len(), 1);

    let (feed, _) = sized_feed(
        Duration::ZERO,
        manifest(3, "u"),
        vec![b'x'; fleet_proto::MAX_SIGNATURE_BYTES + 1],
    );
    assert_eq!(feed.fetch_pair().await, Err(ReleaseRefusal::TooLarge));
}

const OBJ: &str = "https://forge.example";
const FIRST: &str = "/o/r/releases/download/latest/manifest.json";
const OCTET: &str = "application/octet-stream";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Hop {
    host: String,
    path: String,
    authorization: bool,
    accept: String,
    allow_private: bool,
}

struct Hops {
    replies: std::sync::Mutex<std::collections::VecDeque<Result<ForgeReply, FetchError>>>,
    seen: std::sync::Mutex<Vec<Hop>>,
    delay: Duration,
}

impl Hops {
    fn script(replies: Vec<Result<ForgeReply, FetchError>>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            replies: std::sync::Mutex::new(replies.into()),
            seen: std::sync::Mutex::new(Vec::new()),
            delay,
        })
    }

    fn of(replies: Vec<ForgeReply>) -> Arc<Self> {
        Self::script(replies.into_iter().map(Ok).collect(), Duration::ZERO)
    }

    fn seen(&self) -> Vec<Hop> {
        self.seen.lock().unwrap().clone()
    }
}

#[tonic::async_trait]
impl ForgeTransport for Hops {
    async fn get(&self, request: &ForgeGet<'_>) -> Result<ForgeReply, FetchError> {
        self.seen.lock().unwrap().push(Hop {
            host: request.host.to_owned(),
            path: request.path.to_owned(),
            authorization: request.authorization.is_some(),
            accept: request.accept.to_owned(),
            allow_private: request.allow_private,
        });
        sleep(self.delay).await;
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(FetchError::Unavailable))
    }
}

fn redirect(status: u16, location: &str) -> ForgeReply {
    ForgeReply {
        status: hyper::StatusCode::from_u16(status).unwrap(),
        body: Vec::new(),
        location: Some(location.to_owned()),
    }
}

fn reply(status: u16, body: &[u8]) -> ForgeReply {
    ForgeReply {
        status: hyper::StatusCode::from_u16(status).unwrap(),
        body: body.to_vec(),
        location: None,
    }
}

fn fetcher_over(hops: &Arc<Hops>) -> ReleaseFetcher {
    ReleaseFetcher::new(hops.clone(), UpdateHost::parse(RELEASE_HOST).unwrap())
}

fn limited(hops: &Arc<Hops>, max_hops: usize, cycle: Duration) -> ReleaseFetcher {
    ReleaseFetcher::with_limits(
        hops.clone(),
        UpdateHost::parse(RELEASE_HOST).unwrap(),
        max_hops,
        cycle,
    )
}

#[tokio::test]
async fn the_release_fetcher_follows_every_redirect_status_on_its_own_host_only() {
    for status in [301, 302, 303, 307, 308] {
        let hops = Hops::of(vec![
            redirect(status, &format!("{OBJ}/a?sig=SECRET")),
            redirect(status, "https://FORGE.Example/b"),
            reply(200, b"body"),
        ]);
        assert_eq!(
            fetcher_over(&hops).fetch(FIRST, 1024).await,
            Ok(b"body".to_vec()),
            "status {status}"
        );
        let seen = hops.seen();
        let paths: Vec<&str> = seen.iter().map(|hop| hop.path.as_str()).collect();
        assert_eq!(paths, [FIRST, "/a?sig=SECRET", "/b"]);
        for hop in seen {
            assert_eq!(hop.host, RELEASE_HOST);
            assert!(!hop.authorization && !hop.allow_private);
            assert_eq!(hop.accept, OCTET);
        }
    }
    let hops = Hops::of(vec![
        redirect(302, "https://evil.example/x"),
        reply(200, b"never"),
    ]);
    assert_eq!(
        fetcher_over(&hops).fetch(FIRST, 1024).await,
        Err(ReleaseRefusal::HostNotAllowed)
    );
    assert_eq!(hops.seen().len(), 1);
}

#[tokio::test]
async fn the_release_fetcher_allows_three_hops_refuses_the_fourth_and_honours_a_shrunk_cap() {
    let chain = |count: usize| {
        let mut replies: Vec<ForgeReply> = (1..=count)
            .map(|n| redirect(302, &format!("{OBJ}/{n}")))
            .collect();
        replies.push(reply(200, b"x"));
        Hops::of(replies)
    };
    assert_eq!(
        fetcher_over(&chain(3)).fetch(FIRST, 8).await,
        Ok(b"x".to_vec())
    );
    let four = chain(4);
    assert_eq!(
        fetcher_over(&four).fetch(FIRST, 8).await,
        Err(ReleaseRefusal::TooManyHops)
    );
    assert_eq!(four.seen().len(), 4);

    let one = chain(1);
    assert_eq!(
        limited(&one, 1, Duration::from_secs(60))
            .fetch(FIRST, 8)
            .await,
        Ok(b"x".to_vec())
    );
    let two = chain(2);
    assert_eq!(
        limited(&two, 1, Duration::from_secs(60))
            .fetch(FIRST, 8)
            .await,
        Err(ReleaseRefusal::TooManyHops)
    );
    assert_eq!(two.seen().len(), 2);
}

#[tokio::test]
async fn the_release_fetcher_refuses_loops_and_bad_final_statuses() {
    let own = Hops::of(vec![
        redirect(302, &format!("{OBJ}/a")),
        redirect(302, &format!("{OBJ}/a")),
        reply(200, b"never"),
    ]);
    assert_eq!(
        fetcher_over(&own).fetch(FIRST, 8).await,
        Err(ReleaseRefusal::Loop)
    );
    assert_eq!(own.seen().len(), 2);
    let cycle = Hops::of(vec![
        redirect(302, &format!("{OBJ}/a")),
        redirect(302, &format!("{OBJ}/b")),
        redirect(302, &format!("{OBJ}/a")),
        reply(200, b"never"),
    ]);
    assert_eq!(
        fetcher_over(&cycle).fetch(FIRST, 8).await,
        Err(ReleaseRefusal::Loop)
    );
    assert_eq!(cycle.seen().len(), 3);

    for status in [201, 204, 206, 404, 500] {
        let hops = Hops::of(vec![reply(status, b"x")]);
        assert_eq!(
            fetcher_over(&hops).fetch(FIRST, 8).await,
            Err(ReleaseRefusal::BadStatus),
            "{status}"
        );
    }
    let bare = Hops::of(vec![reply(302, b"")]);
    assert_eq!(
        fetcher_over(&bare).fetch(FIRST, 8).await,
        Err(ReleaseRefusal::MissingLocation)
    );
    let not_modified = Hops::of(vec![redirect(304, &format!("{OBJ}/a"))]);
    assert_eq!(
        fetcher_over(&not_modified).fetch(FIRST, 8).await,
        Err(ReleaseRefusal::BadStatus)
    );
    assert_eq!(not_modified.seen().len(), 1);
}

#[tokio::test]
async fn the_release_fetcher_caps_the_body_and_maps_transport_errors() {
    let at = Hops::of(vec![reply(200, b"abcd")]);
    assert_eq!(
        fetcher_over(&at).fetch(FIRST, 4).await,
        Ok(b"abcd".to_vec())
    );
    let over = Hops::of(vec![reply(200, b"abcde")]);
    assert_eq!(
        fetcher_over(&over).fetch(FIRST, 4).await,
        Err(ReleaseRefusal::TooLarge)
    );
    for (error, reason) in [
        (FetchError::Blocked, ReleaseRefusal::Blocked),
        (FetchError::Unavailable, ReleaseRefusal::Unavailable),
        (FetchError::TooLarge, ReleaseRefusal::TooLarge),
    ] {
        let hops = Hops::script(vec![Err(error)], Duration::ZERO);
        assert_eq!(fetcher_over(&hops).fetch(FIRST, 8).await, Err(reason));
    }
}

#[tokio::test(start_paused = true)]
async fn the_release_cycle_budget_covers_every_hop_of_one_fetch() {
    let hung = Hops::script(vec![Ok(reply(200, b"x"))], Duration::from_secs(60));
    assert_eq!(
        fetcher_over(&hung).fetch(FIRST, 8).await,
        Err(ReleaseRefusal::Timeout)
    );
    let slow_ok = Hops::script(vec![Ok(reply(200, b"x"))], Duration::from_secs(4));
    assert_eq!(
        limited(&slow_ok, 3, Duration::from_secs(5))
            .fetch(FIRST, 8)
            .await,
        Ok(b"x".to_vec())
    );
    let two_hops = Hops::script(
        vec![Ok(redirect(302, &format!("{OBJ}/a"))), Ok(reply(200, b"x"))],
        Duration::from_secs(4),
    );
    assert_eq!(
        limited(&two_hops, 3, Duration::from_secs(5))
            .fetch(FIRST, 8)
            .await,
        Err(ReleaseRefusal::Timeout)
    );
}

struct Granted {
    value: std::sync::Mutex<Result<Vec<std::net::IpAddr>, GrantLookupFailed>>,
    reads: std::sync::atomic::AtomicUsize,
}

impl Granted {
    fn new(value: Result<Vec<std::net::IpAddr>, GrantLookupFailed>) -> Arc<Self> {
        Arc::new(Self {
            value: std::sync::Mutex::new(value),
            reads: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[tonic::async_trait]
impl ReleaseGrants for Granted {
    async fn approved(
        &self,
        host: &UpdateHost,
    ) -> Result<Vec<std::net::IpAddr>, GrantLookupFailed> {
        assert_eq!(host.as_str(), RELEASE_HOST);
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.value.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_release_grant_reaches_every_hop_on_the_release_host_and_no_other_host() {
    let hops = Hops::of(vec![
        redirect(302, &format!("{OBJ}/a?sig=SECRET")),
        reply(200, b"body"),
    ]);
    let granted = Granted::new(Ok(vec![private_ip()]));
    let fetcher = fetcher_over(&hops).with_grants(granted.clone());
    assert_eq!(fetcher.fetch(FIRST, 1024).await, Ok(b"body".to_vec()));
    let seen = hops.seen();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .all(|hop| hop.allow_private && hop.host == RELEASE_HOST)
    );

    let hops = Hops::of(vec![
        redirect(302, "https://evil.example/x"),
        reply(200, b"never"),
    ]);
    let fetcher = fetcher_over(&hops).with_grants(Granted::new(Ok(vec![private_ip()])));
    assert_eq!(
        fetcher.fetch(FIRST, 1024).await,
        Err(ReleaseRefusal::HostNotAllowed)
    );
    let seen = hops.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].allow_private);
}

#[tokio::test]
async fn the_release_grant_is_read_on_every_fetch_and_a_failed_read_sends_nothing() {
    let hops = Hops::of(vec![reply(200, b"one"), reply(200, b"two")]);
    let granted = Granted::new(Ok(vec![private_ip()]));
    let fetcher = fetcher_over(&hops).with_grants(granted.clone());
    assert_eq!(fetcher.fetch(FIRST, 8).await, Ok(b"one".to_vec()));
    *granted.value.lock().unwrap() = Ok(Vec::new());
    assert_eq!(fetcher.fetch(FIRST, 8).await, Ok(b"two".to_vec()));
    let seen = hops.seen();
    assert!(seen[0].allow_private && !seen[1].allow_private);
    assert_eq!(granted.reads(), 2);

    let hops = Hops::of(vec![reply(200, b"never")]);
    let granted = Granted::new(Err(GrantLookupFailed));
    let fetcher = fetcher_over(&hops).with_grants(granted.clone());
    assert_eq!(
        fetcher.fetch(FIRST, 8).await,
        Err(ReleaseRefusal::GrantUnavailable)
    );
    assert_eq!(hops.seen(), Vec::<Hop>::new());
    assert_eq!(granted.reads(), 1);
}
