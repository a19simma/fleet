//! Connect server-streaming `Watch` over a real socket, heartbeats and disconnect.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use connectrpc::client::{ClientConfig, HttpClient};
use s4_prerender_stream::{
    MAX_DURATION, MAX_HEARTBEAT, MIN_HEARTBEAT, StreamService, effective_duration,
    effective_heartbeat,
    proto::s4::v1::{StreamServiceClient, WatchRequest},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(10);

struct Live {
    addr: std::net::SocketAddr,
    active: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn idle_proxy() -> s4_prerender_stream::WebProxy {
    let origin = url::Url::parse("https://fleet.example").expect("origin");
    let web = url::Url::parse("http://127.0.0.1:1").expect("web");
    s4_prerender_stream::WebProxy::new(&origin, &web).expect("proxy")
}

async fn start(heartbeat: Duration) -> Live {
    let service = StreamService::new(heartbeat).expect("non-zero interval");
    let active = service.active_streams();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let upstream = s4_prerender_stream::Upstream::lazy("http://127.0.0.1:1").expect("valid uri");
    let app = s4_prerender_stream::app(service, upstream, idle_proxy());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Live { addr, active, task }
}

fn client(live: &Live) -> StreamServiceClient<HttpClient> {
    let uri = format!("http://{}", live.addr).parse().expect("uri");
    StreamServiceClient::new(HttpClient::plaintext(), ClientConfig::new(uri))
}

async fn wait_for(active: &Arc<AtomicUsize>, want: usize) -> bool {
    let deadline = tokio::time::Instant::now() + WAIT;
    while tokio::time::Instant::now() < deadline {
        if active.load(Ordering::SeqCst) == want {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[test]
fn zero_heartbeat_is_rejected() {
    assert!(StreamService::new(Duration::ZERO).is_err());
    assert!(StreamService::new(Duration::from_millis(1)).is_ok());
}

#[tokio::test]
async fn emits_ticks_then_heartbeats_with_rising_seq() {
    let live = start(Duration::from_millis(30)).await;
    let mut stream = client(&live)
        .watch(WatchRequest {
            count: 2,
            ..Default::default()
        })
        .await
        .expect("open");
    let mut seen = Vec::new();
    for _ in 0..5 {
        let msg = timeout(WAIT, stream.message())
            .await
            .expect("no timeout")
            .expect("ok")
            .expect("message");
        seen.push((msg.kind().to_owned(), msg.seq()));
    }
    let kinds: Vec<&str> = seen.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        kinds,
        ["tick", "tick", "heartbeat", "heartbeat", "heartbeat"]
    );
    let seqs: Vec<u64> = seen.iter().map(|(_, s)| *s).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn zero_count_sends_only_heartbeats() {
    let live = start(Duration::from_millis(30)).await;
    let mut stream = client(&live)
        .watch(WatchRequest::default())
        .await
        .expect("open");
    let msg = timeout(WAIT, stream.message())
        .await
        .expect("no timeout")
        .expect("ok")
        .expect("message");
    assert_eq!(msg.kind(), "heartbeat");
    assert_eq!(msg.seq(), 1);
}

#[tokio::test]
async fn heartbeat_waits_for_the_interval() {
    let live = start(Duration::from_secs(3600)).await;
    let mut stream = client(&live)
        .watch(WatchRequest {
            count: 1,
            ..Default::default()
        })
        .await
        .expect("open");
    let first = timeout(WAIT, stream.message())
        .await
        .expect("tick arrives")
        .expect("ok")
        .expect("message");
    assert_eq!(first.kind(), "tick");
    let quiet = timeout(Duration::from_millis(400), stream.message()).await;
    assert!(quiet.is_err(), "no heartbeat before the interval");
}

#[tokio::test]
async fn stream_ends_when_client_disconnects() {
    let live = start(Duration::from_millis(30)).await;
    let mut stream = client(&live)
        .watch(WatchRequest::default())
        .await
        .expect("open");
    let _ = timeout(WAIT, stream.message())
        .await
        .expect("first message");
    assert!(wait_for(&live.active, 1).await, "stream counted while open");
    drop(stream);
    assert!(
        wait_for(&live.active, 0).await,
        "stream dropped after disconnect"
    );
}

#[tokio::test]
async fn heartbeat_ms_overrides_the_constructor_interval() {
    let live = start(Duration::from_secs(3600)).await;
    let mut stream = client(&live)
        .watch(WatchRequest {
            heartbeat_ms: 30,
            ..Default::default()
        })
        .await
        .expect("open");
    for want in 1..=3 {
        let msg = timeout(WAIT, stream.message())
            .await
            .expect("override interval honoured")
            .expect("ok")
            .expect("message");
        assert_eq!((msg.kind(), msg.seq()), ("heartbeat", want));
    }
}

#[tokio::test]
async fn duration_ms_ends_the_stream_cleanly() {
    let live = start(Duration::from_millis(30)).await;
    let mut stream = client(&live)
        .watch(WatchRequest {
            duration_ms: 200,
            ..Default::default()
        })
        .await
        .expect("open");
    let mut seen = 0;
    let end = timeout(WAIT, async {
        loop {
            match stream.message().await.expect("no error before the end") {
                Some(_) => seen += 1,
                None => return,
            }
        }
    })
    .await;
    assert!(end.is_ok(), "stream ended within the wait");
    assert!(seen >= 1, "heartbeats arrived before the end: {seen}");
    assert!(stream.error().is_none(), "clean end, no error trailer");
    assert!(wait_for(&live.active, 0).await, "stream released");
}

#[tokio::test]
async fn duration_ends_the_stream_even_when_the_heartbeat_is_longer() {
    let live = start(Duration::from_secs(3600)).await;
    let mut stream = client(&live)
        .watch(WatchRequest {
            count: 1,
            duration_ms: 600,
            ..Default::default()
        })
        .await
        .expect("open");
    let first = timeout(WAIT, stream.message())
        .await
        .expect("tick")
        .expect("ok")
        .expect("message");
    assert_eq!(first.kind(), "tick");
    let started = tokio::time::Instant::now();
    let end = timeout(WAIT, stream.message())
        .await
        .expect("ends at the duration, not at the heartbeat")
        .expect("ok");
    assert!(end.is_none());
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "ended early: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn zero_heartbeat_and_duration_keep_the_old_behaviour() {
    let live = start(Duration::from_millis(30)).await;
    let mut stream = client(&live)
        .watch(WatchRequest {
            count: 1,
            heartbeat_ms: 0,
            duration_ms: 0,
            ..Default::default()
        })
        .await
        .expect("open");
    let mut kinds = Vec::new();
    for _ in 0..6 {
        let msg = timeout(WAIT, stream.message())
            .await
            .expect("no timeout")
            .expect("ok")
            .expect("stream stays open");
        kinds.push(msg.kind().to_owned());
    }
    assert_eq!(kinds[0], "tick");
    assert!(kinds[1..].iter().all(|k| k == "heartbeat"));
}

#[test]
fn heartbeat_request_is_clamped_to_the_range() {
    let default = Duration::from_secs(30);
    assert_eq!(effective_heartbeat(0, default), default);
    assert_eq!(effective_heartbeat(1, default), MIN_HEARTBEAT);
    assert_eq!(effective_heartbeat(9, default), MIN_HEARTBEAT);
    assert_eq!(effective_heartbeat(10, default), Duration::from_millis(10));
    assert_eq!(effective_heartbeat(11, default), Duration::from_millis(11));
    assert_eq!(effective_heartbeat(60_000, default), MAX_HEARTBEAT);
    assert_eq!(
        effective_heartbeat(59_999, default),
        Duration::from_millis(59_999)
    );
    assert_eq!(effective_heartbeat(60_001, default), MAX_HEARTBEAT);
    assert_eq!(effective_heartbeat(u32::MAX, default), MAX_HEARTBEAT);
    assert_eq!(MIN_HEARTBEAT, Duration::from_millis(10));
    assert_eq!(MAX_HEARTBEAT, Duration::from_millis(60_000));
}

#[test]
fn duration_request_is_clamped_to_the_cap() {
    assert_eq!(effective_duration(0), None);
    assert_eq!(effective_duration(1), Some(Duration::from_millis(1)));
    assert_eq!(
        effective_duration(3_599_999),
        Some(Duration::from_millis(3_599_999))
    );
    assert_eq!(effective_duration(3_600_000), Some(MAX_DURATION));
    assert_eq!(effective_duration(3_600_001), Some(MAX_DURATION));
    assert_eq!(effective_duration(u32::MAX), Some(MAX_DURATION));
    assert_eq!(MAX_DURATION, Duration::from_secs(3600));
}

#[tokio::test]
async fn raw_connect_json_envelopes_on_the_wire() {
    let live = start(Duration::from_millis(30)).await;
    let payload = br#"{"count":1}"#;
    let mut body = vec![0u8];
    body.extend_from_slice(&u32::try_from(payload.len()).expect("len").to_be_bytes());
    body.extend_from_slice(payload);
    let head = format!(
        "POST /s4.v1.StreamService/Watch HTTP/1.1\r\nHost: {}\r\nContent-Type: application/connect+json\r\nConnect-Protocol-Version: 1\r\nContent-Length: {}\r\n\r\n",
        live.addr,
        body.len()
    );
    let mut sock = TcpStream::connect(live.addr).await.expect("connect");
    sock.write_all(head.as_bytes()).await.expect("write");
    sock.write_all(&body).await.expect("write");
    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    let found = timeout(WAIT, async {
        loop {
            let n = sock.read(&mut chunk).await.expect("read");
            assert!(n > 0, "closed early: {}", String::from_utf8_lossy(&raw));
            raw.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&raw);
            if text.contains(r#""kind":"tick""#) && text.contains(r#""kind":"heartbeat""#) {
                return text.into_owned();
            }
        }
    })
    .await
    .expect("both kinds arrive");
    let lower = found.to_lowercase();
    assert!(
        lower.contains("content-type: application/connect+json"),
        "{found}"
    );
    assert!(found.starts_with("HTTP/1.1 200"), "{found}");
}
