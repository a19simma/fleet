//! F16 `poc.v1.LogService/Follow` bridged to the fake `StreamShellLog`: heartbeats, chunks, refusals, caps, lifetime and cancel.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::{net::SocketAddr, time::Duration};

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use connectrpc::{
    ErrorCode,
    client::{ClientConfig, HttpClient},
};
use fake::{Call, Fake, Reply, SCRIPTED, Step};
use s4_prerender_stream::{
    LogLimits, MAX_LOG_LIFETIME, MAX_LOG_STREAMS, MAX_SESSION_LOG_STREAMS, MESSAGE_BAD_FOLLOW,
    MESSAGE_FORBIDDEN, MESSAGE_SESSION_STREAMS, SESSION_HEADER, Upstream, WebProxy,
    fleet::v1::{ShellStatus as UpShellStatus, StreamShellLogChunk, StreamShellLogRequest},
    proto::poc::v1::{
        FollowRequest, FollowResponse, LogServiceClient, ShellStatus, follow_response,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type Error = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), Error>;
type Client = LogServiceClient<HttpClient>;

const OUTER: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
const ORIGIN: &str = "https://fleet.example";
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const FOLLOW: &str = "/poc.v1.LogService/Follow";

struct Live {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn idle_proxy() -> Result<WebProxy, Error> {
    let origin = url::Url::parse(ORIGIN)?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(WebProxy::new(&origin, &web)?)
}

fn upstream(fake: &Fake, call_timeout: Duration) -> Result<Upstream, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    Ok(Upstream::new(
        channel,
        call_timeout,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    ))
}

async fn start(fake: &Fake, heartbeat: Duration, cap: usize) -> Result<Live, Error> {
    start_with(fake, heartbeat, cap, CALL_TIMEOUT).await
}

async fn start_with(
    fake: &Fake,
    heartbeat: Duration,
    cap: usize,
    call_timeout: Duration,
) -> Result<Live, Error> {
    let limits = LogLimits::default()
        .with_heartbeat(heartbeat)?
        .with_max_streams(cap);
    start_limits(fake, limits, call_timeout).await
}

async fn start_limits(
    fake: &Fake,
    limits: LogLimits,
    call_timeout: Duration,
) -> Result<Live, Error> {
    let app = s4_prerender_stream::app(limits, upstream(fake, call_timeout)?, idle_proxy()?);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    Ok(Live { addr, task })
}

fn client(live: &Live) -> Result<Client, Error> {
    client_as(live, COOKIE)
}

fn client_as(live: &Live, cookie: &'static str) -> Result<Client, Error> {
    let config = ClientConfig::new(format!("http://{}", live.addr).parse()?)
        .with_default_header(header::ORIGIN, ORIGIN)
        .with_default_header(header::COOKIE, cookie);
    Ok(LogServiceClient::new(HttpClient::plaintext(), config))
}

fn follow_request(from_seq: u32) -> FollowRequest {
    FollowRequest {
        job_id: "42".into(),
        command_id: "cmd-1".into(),
        from_seq,
        ..Default::default()
    }
}

fn up_chunk(seq: u32, bytes: &[u8], status: UpShellStatus) -> Step {
    Step::Chunk(StreamShellLogChunk {
        command_id: "cmd-1".to_owned(),
        seq,
        bytes: bytes.to_vec(),
        status: status.into(),
    })
}

enum Frame {
    Chunk(u32, Vec<u8>, String, ShellStatus),
    Heartbeat,
}

fn frame(msg: &FollowResponse) -> Option<Frame> {
    match msg.kind.as_ref()? {
        follow_response::Kind::Chunk(c) => Some(Frame::Chunk(
            c.seq,
            c.bytes.clone(),
            c.command_id.clone(),
            c.status.as_known()?,
        )),
        follow_response::Kind::Heartbeat(_) => Some(Frame::Heartbeat),
    }
}

async fn shell_log_calls(fake: &Fake, want: usize) -> Vec<Call> {
    let deadline = Instant::now() + OUTER;
    loop {
        let calls: Vec<Call> = fake
            .calls()
            .into_iter()
            .filter(|c| c.method == "StreamShellLog")
            .collect();
        if calls.len() >= want || Instant::now() > deadline {
            return calls;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn raw_status(addr: SocketAddr, origin: Option<&str>) -> Result<String, Error> {
    let body = [0u8, 0, 0, 0, 2, b'{', b'}'];
    let origin = origin
        .map(|o| format!("Origin: {o}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "POST {FOLLOW} HTTP/1.1\r\nHost: {addr}\r\n{origin}Cookie: {COOKIE}\r\nContent-Type: application/connect+json\r\nConnect-Protocol-Version: 1\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut sock = TcpStream::connect(addr).await?;
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(&body).await?;
    let mut buf = vec![0u8; 512];
    let n = timeout(OUTER, sock.read(&mut buf)).await??;
    let text = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
    Ok(text.lines().next().unwrap_or_default().to_owned())
}

#[tokio::test]
async fn silence_yields_heartbeats_within_a_wide_band() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![]);
    let live = start(&fake, Duration::from_millis(100), MAX_LOG_STREAMS).await?;
    let started = Instant::now();
    let mut stream = timeout(OUTER, client(&live)?.follow(follow_request(0))).await??;
    for n in 0..3 {
        let msg = timeout(OUTER, stream.message())
            .await??
            .ok_or("stream ended")?
            .to_owned_message();
        assert!(matches!(frame(&msg), Some(Frame::Heartbeat)), "frame {n}");
    }
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(250), "too early: {took:?}");
    assert!(took < OUTER, "too late: {took:?}");
    Ok(())
}

#[tokio::test]
async fn headers_arrive_before_the_first_frame() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![]);
    let live = start(&fake, Duration::from_secs(3600), MAX_LOG_STREAMS).await?;
    let mut stream = timeout(OUTER, client(&live)?.follow(follow_request(0)))
        .await
        .map_err(|_| "no response headers while the upstream is silent")??;
    let quiet = timeout(Duration::from_millis(500), stream.message()).await;
    assert!(quiet.is_err(), "no frame before the heartbeat interval");
    Ok(())
}

#[tokio::test]
async fn chunks_pass_through_with_seq_and_session() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![
        up_chunk(5, b"hello ", UpShellStatus::Running),
        up_chunk(6, b"world", UpShellStatus::Done),
        Step::End,
    ]);
    let live = start(&fake, Duration::from_secs(3600), MAX_LOG_STREAMS).await?;
    let mut stream = timeout(OUTER, client(&live)?.follow(follow_request(5))).await??;
    let mut got = Vec::new();
    while let Some(msg) = timeout(OUTER, stream.message()).await?? {
        got.push(frame(&msg.to_owned_message()).ok_or("unknown frame")?);
    }
    assert!(stream.error().is_none(), "clean end");
    let [
        Frame::Chunk(5, first, cmd1, ShellStatus::SHELL_STATUS_RUNNING),
        Frame::Chunk(6, second, cmd2, ShellStatus::SHELL_STATUS_DONE),
    ] = got.as_slice()
    else {
        return Err("want two chunks, seq 5 running then 6 done".into());
    };
    assert_eq!(
        (first.as_slice(), second.as_slice()),
        (&b"hello "[..], &b"world"[..])
    );
    assert_eq!((cmd1.as_str(), cmd2.as_str()), ("cmd-1", "cmd-1"));
    let calls = shell_log_calls(&fake, 1).await;
    let [call] = calls.as_slice() else {
        return Err("want one StreamShellLog call".into());
    };
    assert_eq!(
        call.session,
        vec!["sid-abc123".to_owned()],
        "{SESSION_HEADER}"
    );
    assert!(call.csrf.is_empty(), "read call carries no csrf");
    let sent: StreamShellLogRequest = call.decode()?;
    assert_eq!(
        (
            sent.job_id.as_str(),
            sent.command_id.as_str(),
            sent.from_seq
        ),
        ("42", "cmd-1", 5)
    );
    Ok(())
}

#[tokio::test]
async fn heartbeat_timer_restarts_on_every_chunk() -> TestResult {
    let fake = Fake::start().await?;
    let mut steps = Vec::new();
    for seq in 1..=15 {
        steps.push(Step::Silence(Duration::from_millis(200)));
        steps.push(up_chunk(seq, b"x", UpShellStatus::Running));
    }
    steps.push(Step::End);
    fake.script_stream(steps);
    let live = start(&fake, Duration::from_millis(2000), MAX_LOG_STREAMS).await?;
    let started = Instant::now();
    let mut stream = timeout(OUTER, client(&live)?.follow(follow_request(0))).await??;
    let mut seqs = Vec::new();
    let read = timeout(OUTER, async {
        while let Some(msg) = stream.message().await? {
            match frame(&msg.to_owned_message()) {
                Some(Frame::Chunk(seq, ..)) => seqs.push(seq),
                _ => return Err::<(), Error>("heartbeat while chunks keep coming".into()),
            }
        }
        Ok(())
    })
    .await;
    read??;
    assert!(
        started.elapsed() >= Duration::from_millis(2000),
        "ran past one interval"
    );
    assert_eq!(seqs, (1..=15).collect::<Vec<u32>>());
    Ok(())
}

#[tokio::test]
async fn upstream_error_mid_stream_is_a_fixed_connect_error() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![
        up_chunk(1, b"a", UpShellStatus::Running),
        Step::Error(Code::PermissionDenied),
    ]);
    let live = start(&fake, Duration::from_secs(3600), MAX_LOG_STREAMS).await?;
    let mut stream = timeout(OUTER, client(&live)?.follow(follow_request(0))).await??;
    let first = timeout(OUTER, stream.message()).await??.ok_or("chunk")?;
    assert!(matches!(
        frame(&first.to_owned_message()),
        Some(Frame::Chunk(1, ..))
    ));
    let end = timeout(OUTER, stream.message()).await?;
    let err = match end {
        Err(err) => err,
        Ok(None) => stream.error().cloned().ok_or("want an error trailer")?,
        Ok(Some(_)) => return Err("frame after the upstream error".into()),
    };
    assert_eq!(err.code, ErrorCode::PermissionDenied);
    assert_eq!(err.message.as_deref(), Some(MESSAGE_FORBIDDEN));
    assert!(
        !format!("{err:?}").contains(SCRIPTED),
        "upstream text leaked"
    );
    Ok(())
}

#[tokio::test]
async fn upstream_refusal_at_open_maps_through_the_f22_table() -> TestResult {
    let table = [
        (Code::Unauthenticated, ErrorCode::Unauthenticated),
        (Code::PermissionDenied, ErrorCode::PermissionDenied),
        (Code::NotFound, ErrorCode::NotFound),
        (Code::Unavailable, ErrorCode::Unavailable),
        (Code::DeadlineExceeded, ErrorCode::Unavailable),
        (Code::ResourceExhausted, ErrorCode::Internal),
        (Code::FailedPrecondition, ErrorCode::Internal),
    ];
    for (code, want) in table {
        let fake = Fake::start().await?;
        fake.script("StreamShellLog", Reply::Status(code))?;
        let live = start(&fake, Duration::from_secs(3600), MAX_LOG_STREAMS).await?;
        let got = timeout(OUTER, async {
            let mut stream = client(&live)?.follow(follow_request(0)).await?;
            loop {
                match stream.message().await {
                    Err(err) => return Ok::<_, Error>(err),
                    Ok(None) => return Ok(stream.error().cloned().ok_or("no error")?),
                    Ok(Some(_)) => {}
                }
            }
        })
        .await;
        let err = match got? {
            Ok(err) => err,
            Err(e) => return Err(e),
        };
        assert_eq!(err.code, want, "{code:?}");
        assert!(!format!("{err:?}").contains(SCRIPTED), "{code:?} leaked");
    }
    Ok(())
}

#[tokio::test]
async fn upstream_that_never_answers_the_open_ends_unavailable_after_the_call_timeout() -> TestResult
{
    let fake = Fake::start().await?;
    fake.script("StreamShellLog", Reply::Slow(Duration::from_secs(3600)))?;
    let call = Duration::from_millis(200);
    let live = start_with(&fake, Duration::from_secs(3600), MAX_LOG_STREAMS, call).await?;
    let started = Instant::now();
    let err = timeout(OUTER, async {
        let mut stream = client(&live)?.follow(follow_request(0)).await?;
        loop {
            match stream.message().await {
                Err(err) => return Ok::<_, Error>(err),
                Ok(None) => return Ok(stream.error().cloned().ok_or("no error")?),
                Ok(Some(_)) => {}
            }
        }
    })
    .await??;
    assert!(started.elapsed() >= call);
    assert_eq!(err.code, ErrorCode::Unavailable);
    assert_eq!(shell_log_calls(&fake, 1).await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn client_disconnect_cancels_the_upstream_call() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![up_chunk(1, b"a", UpShellStatus::Running)]);
    let live = start(&fake, Duration::from_secs(3600), MAX_LOG_STREAMS).await?;
    let follow = client(&live)?;
    let mut stream = timeout(OUTER, follow.follow(follow_request(0))).await??;
    let first = timeout(OUTER, stream.message()).await??.ok_or("chunk")?;
    assert!(matches!(
        frame(&first.to_owned_message()),
        Some(Frame::Chunk(1, ..))
    ));
    let mut cancels = fake.cancellations();
    assert_eq!(
        *cancels.borrow(),
        0,
        "upstream still open before disconnect"
    );
    drop(stream);
    drop(follow);
    timeout(OUTER, cancels.wait_for(|n| *n >= 1))
        .await
        .map_err(|_| "fake saw no cancel after the client left")??;
    Ok(())
}

#[tokio::test]
async fn origin_and_cookie_are_checked_before_any_upstream_call() -> TestResult {
    let fake = Fake::start().await?;
    let refused: [(&[&str], Option<&str>, StatusCode); 10] = [
        (&[], Some(COOKIE), StatusCode::FORBIDDEN),
        (
            &["https://evil.example"],
            Some(COOKIE),
            StatusCode::FORBIDDEN,
        ),
        (
            &["https://fleet.example/"],
            Some(COOKIE),
            StatusCode::FORBIDDEN,
        ),
        (
            &["https://FLEET.example"],
            Some(COOKIE),
            StatusCode::FORBIDDEN,
        ),
        (
            &["https://fleet.example:443"],
            Some(COOKIE),
            StatusCode::FORBIDDEN,
        ),
        (
            &["http://fleet.example"],
            Some(COOKIE),
            StatusCode::FORBIDDEN,
        ),
        (&["null"], Some(COOKIE), StatusCode::FORBIDDEN),
        (&[ORIGIN, ORIGIN], Some(COOKIE), StatusCode::FORBIDDEN),
        (&[ORIGIN], None, StatusCode::UNAUTHORIZED),
        (
            &[ORIGIN],
            Some("__Host-fleet_session=a b"),
            StatusCode::UNAUTHORIZED,
        ),
    ];
    for (n, (origins, cookie, want)) in refused.into_iter().enumerate() {
        let app = s4_prerender_stream::app(
            LogLimits::default(),
            upstream(&fake, CALL_TIMEOUT)?,
            idle_proxy()?,
        );
        let mut req = Request::post(FOLLOW)
            .header(header::CONTENT_TYPE, "application/connect+json")
            .header("connect-protocol-version", "1");
        for origin in origins {
            req = req.header(header::ORIGIN, *origin);
        }
        if let Some(cookie) = cookie {
            req = req.header(header::COOKIE, cookie);
        }
        let res = timeout(OUTER, app.oneshot(req.body(Body::from("{}"))?)).await??;
        assert_eq!(res.status(), want, "row {n}");
        let body = axum::body::to_bytes(res.into_body(), 4096).await?;
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("evil") && !text.contains("sid"),
            "row {n} echoed input"
        );
    }
    assert!(fake.calls().is_empty(), "no upstream call on a refusal");
    Ok(())
}

#[tokio::test]
async fn malformed_ids_are_refused_without_an_upstream_call() -> TestResult {
    let fake = Fake::start().await?;
    let live = start(&fake, Duration::from_secs(3600), MAX_LOG_STREAMS).await?;
    let rows = [
        ("", "cmd-1"),
        ("042", "cmd-1"),
        ("4x", "cmd-1"),
        ("42", ""),
        ("42", "cmd 1"),
        ("42", "cmd/1"),
        ("42", "cmd\n1"),
        ("42", "cmd\u{2028}1"),
    ];
    for (job, command) in rows {
        let req = FollowRequest {
            job_id: job.into(),
            command_id: command.into(),
            ..Default::default()
        };
        let got = timeout(OUTER, async {
            let mut stream = client(&live)?.follow(req).await?;
            match stream.message().await {
                Err(err) => Ok::<_, Error>(Some(err)),
                Ok(_) => Ok(stream.error().cloned()),
            }
        })
        .await;
        let err = match got? {
            Ok(Some(err)) => err,
            Ok(None) => return Err("want an error".into()),
            Err(e) => match e.downcast::<connectrpc::ConnectError>() {
                Ok(err) => *err,
                Err(e) => return Err(e),
            },
        };
        assert_eq!(err.code, ErrorCode::InvalidArgument, "{job:?} {command:?}");
        assert_eq!(err.message.as_deref(), Some(MESSAGE_BAD_FOLLOW));
    }
    assert!(fake.calls().is_empty(), "no upstream call on a bad id");
    Ok(())
}

#[tokio::test]
async fn stream_cap_admits_exactly_the_cap_then_503() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![]);
    let cap = 2;
    let live = start(&fake, Duration::from_secs(3600), cap).await?;
    let follow = client(&live)?;
    let mut open = Vec::new();
    for n in 0..cap {
        let opened = timeout(OUTER, follow.follow(follow_request(0))).await?;
        open.push(opened.map_err(|e| format!("stream {n} under the cap refused: {e:?}"))?);
    }
    assert_eq!(open.len(), cap);
    assert_eq!(shell_log_calls(&fake, cap).await.len(), cap);
    assert_eq!(
        raw_status(live.addr, Some(ORIGIN)).await?,
        "HTTP/1.1 503 Service Unavailable"
    );
    assert_eq!(
        shell_log_calls(&fake, cap).await.len(),
        cap,
        "no call over the cap"
    );
    open.pop();
    let mut freed = false;
    let deadline = Instant::now() + OUTER;
    while Instant::now() < deadline {
        if raw_status(live.addr, Some(ORIGIN)).await? == "HTTP/1.1 200 OK" {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(freed, "a closed stream frees its slot");
    Ok(())
}

#[test]
fn stream_cap_is_16() {
    assert_eq!(MAX_LOG_STREAMS, 16);
}

#[test]
fn default_limits_are_the_named_constants() {
    assert_eq!(MAX_SESSION_LOG_STREAMS, 4);
    assert_eq!(MAX_LOG_LIFETIME, Duration::from_secs(3600));
    let limits = LogLimits::default();
    assert_eq!(limits.heartbeat(), Duration::from_secs(30));
    assert_eq!(limits.max_streams(), MAX_LOG_STREAMS);
    assert_eq!(limits.max_per_session(), MAX_SESSION_LOG_STREAMS);
    assert_eq!(limits.lifetime(), MAX_LOG_LIFETIME);
    assert!(LogLimits::default().with_heartbeat(Duration::ZERO).is_err());
}

async fn raw_refusal(addr: SocketAddr) -> Result<String, Error> {
    let body = [0u8, 0, 0, 0, 2, b'{', b'}'];
    let head = format!(
        "POST {FOLLOW} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {ORIGIN}\r\nCookie: {COOKIE}\r\nContent-Type: application/connect+json\r\nConnect-Protocol-Version: 1\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut sock = TcpStream::connect(addr).await?;
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(&body).await?;
    let mut buf = Vec::new();
    timeout(OUTER, sock.read_to_end(&mut buf)).await??;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[tokio::test]
async fn session_cap_refuses_the_fifth_stream_but_not_another_session() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![]);
    let live = start(&fake, Duration::from_secs(3600), MAX_LOG_STREAMS).await?;
    let mine = client(&live)?;
    let mut open = Vec::new();
    for n in 0..MAX_SESSION_LOG_STREAMS {
        let opened = timeout(OUTER, mine.follow(follow_request(0))).await?;
        open.push(opened.map_err(|e| format!("stream {n} under the session cap refused: {e:?}"))?);
    }
    assert_eq!(open.len(), MAX_SESSION_LOG_STREAMS);
    let want = MAX_SESSION_LOG_STREAMS;
    assert_eq!(shell_log_calls(&fake, want).await.len(), want);
    let refusal = raw_refusal(live.addr).await?;
    assert!(
        refusal.starts_with("HTTP/1.1 503 Service Unavailable"),
        "{refusal}"
    );
    assert!(refusal.contains(MESSAGE_SESSION_STREAMS), "{refusal}");
    assert!(!refusal.contains("sid-abc123"), "cookie echoed");
    assert_eq!(
        shell_log_calls(&fake, want + 1).await.len(),
        want,
        "no call over the session cap"
    );
    let theirs = client_as(&live, "__Host-fleet_session=sid-other")?;
    let other = timeout(OUTER, theirs.follow(follow_request(0))).await?;
    assert!(other.is_ok(), "another session still gets a slot");
    open.pop();
    let mut freed = false;
    let deadline = Instant::now() + OUTER;
    while Instant::now() < deadline {
        if raw_status(live.addr, Some(ORIGIN)).await? == "HTTP/1.1 200 OK" {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(freed, "a dropped stream frees its session slot");
    Ok(())
}

#[tokio::test]
async fn lifetime_ends_a_heartbeat_only_stream_cleanly() -> TestResult {
    let fake = Fake::start().await?;
    fake.script_stream(vec![]);
    let limits = LogLimits::default()
        .with_heartbeat(Duration::from_millis(100))?
        .with_lifetime(Duration::from_millis(450));
    let live = start_limits(&fake, limits, CALL_TIMEOUT).await?;
    let started = Instant::now();
    let follow = client(&live)?;
    let mut stream = timeout(OUTER, follow.follow(follow_request(0))).await??;
    let beats = timeout(OUTER, async {
        let mut beats = 0;
        while let Some(msg) = stream.message().await? {
            if !matches!(frame(&msg.to_owned_message()), Some(Frame::Heartbeat)) {
                return Err::<usize, Error>("not a heartbeat".into());
            }
            beats += 1;
        }
        Ok(beats)
    })
    .await
    .map_err(|_| "stream outlived its lifetime")??;
    let took = started.elapsed();
    assert!(beats >= 2, "heartbeats before the end: {beats}");
    assert!(
        took < Duration::from_millis(450) * 10,
        "ended far past the lifetime: {took:?}"
    );
    let mut cancels = fake.cancellations();
    timeout(OUTER, cancels.wait_for(|n| *n >= 1))
        .await
        .map_err(|_| "upstream call outlived the stream lifetime")??;
    Ok(())
}

#[tokio::test]
async fn retired_watch_path_is_404() -> TestResult {
    let fake = Fake::start().await?;
    for method in [Method::POST, Method::GET] {
        let app = s4_prerender_stream::app(
            LogLimits::default(),
            upstream(&fake, CALL_TIMEOUT)?,
            idle_proxy()?,
        );
        let req = Request::builder()
            .method(method.clone())
            .uri("/s4.v1.StreamService/Watch")
            .header(header::ORIGIN, ORIGIN)
            .header(header::COOKIE, COOKIE)
            .header(header::CONTENT_TYPE, "application/connect+json")
            .body(Body::from(r#"{"count":1}"#))?;
        let res = timeout(OUTER, app.oneshot(req)).await??;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method}");
    }
    assert_eq!(fake.calls(), Vec::<Call>::new());
    Ok(())
}

#[tokio::test]
async fn follow_body_over_4_kib_is_413() -> TestResult {
    let fake = Fake::start().await?;
    let app = s4_prerender_stream::app(
        LogLimits::default(),
        upstream(&fake, CALL_TIMEOUT)?,
        idle_proxy()?,
    );
    let req = Request::post(FOLLOW)
        .header(header::ORIGIN, ORIGIN)
        .header(header::COOKIE, COOKIE)
        .header(header::CONTENT_TYPE, "application/connect+json")
        .body(Body::from(vec![b' '; 4097]))?;
    let res = timeout(OUTER, app.oneshot(req)).await??;
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fake.calls(), Vec::<Call>::new());
    Ok(())
}
