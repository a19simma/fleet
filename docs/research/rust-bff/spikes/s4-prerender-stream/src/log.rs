//! F16: `poc.v1.LogService/Follow`, the live shell log bridged to `FleetJobs.StreamShellLog`.
//!
//! A gate in front of the Connect handler checks, in order, exactly one
//! `Origin` byte-equal to `--origin` (else 403 with the
//! [`PageError::Forbidden`] body), the session cookie (else 401
//! `{"error":"unauthenticated"}`), a free slot under the global stream cap
//! (else 503 with the [`PageError::Unavailable`] body) and a free slot under
//! the per-session cap (else 503 with [`MESSAGE_SESSION_STREAMS`]). Sessions
//! are counted by a keyed hash of the cookie value, held only in memory. Both
//! slots are held until the response body drops, so a stream the upstream
//! refuses frees them when it ends.
//!
//! The handler checks the job id (F14 rule) and command id (F15 rule), then
//! answers at once, so response headers go out before the first chunk. A
//! spawned task opens `StreamShellLog` with the session's read credentials
//! and feeds every upstream item into a channel. The reply stream selects
//! over that channel and a heartbeat timer that restarts after every
//! message, so a heartbeat goes out after each `heartbeat` of silence.
//! The open waits at most the upstream call timeout, then ends the stream
//! with `unavailable`. An upstream error is the last item the task sends, so
//! the stream ends after it. Dropping the reply stream, as a client
//! disconnect does, aborts the task and with it the upstream call. The
//! stream ends cleanly once the lifetime passes, and the task stops then too.

use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use connectrpc::{ConnectError, RequestContext, ServiceRequest, ServiceResult, ServiceStream};
use http_body_util::BodyExt;
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinHandle,
    time::Instant,
};
use tonic::Code;

use crate::{
    Credentials, MESSAGE_FORBIDDEN, MESSAGE_INTERNAL, MESSAGE_NOT_FOUND, MESSAGE_UNAVAILABLE,
    PageError, SessionId, Upstream,
    fleet::v1::{StreamShellLogChunk, StreamShellLogRequest, fleet_jobs_client::FleetJobsClient},
    job::parse_id,
    proto::poc::v1::{
        Chunk, FollowRequest, FollowResponse, LogService as Handler, follow_response,
    },
    session::error_json,
    session::session_cookie,
    timing::parse_task_id,
};

/// Default heartbeat interval in ms, well under the 300 s gateway idle cut.
pub const HEARTBEAT_MS: u64 = 30_000;

/// Most `Follow` streams open at once; one more is 503 (decision 4).
pub const MAX_LOG_STREAMS: usize = 16;

/// Most `Follow` streams one session holds at once; one more is 503.
pub const MAX_SESSION_LOG_STREAMS: usize = 4;

/// Longest a `Follow` stream stays open; it then ends cleanly.
pub const MAX_LOG_LIFETIME: Duration = Duration::from_secs(3600);

/// Message of the 503 for a session over [`MAX_SESSION_LOG_STREAMS`].
pub const MESSAGE_SESSION_STREAMS: &str = "Too many live logs are open. Close one and try again.";

/// Upstream items buffered between the upstream task and the reply stream.
const LOG_BUFFER: usize = 16;

/// Connect error message for a malformed job or command id.
pub const MESSAGE_BAD_FOLLOW: &str = "Bad request.";

const MESSAGE_UNAUTHENTICATED: &str = "Sign in again.";

/// The heartbeat interval was zero.
#[derive(Debug)]
pub struct InvalidHeartbeat;

impl std::fmt::Display for InvalidHeartbeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("heartbeat interval must be non-zero")
    }
}

impl std::error::Error for InvalidHeartbeat {}

/// Settings of the `Follow` stream: heartbeat, global and per-session caps, lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogLimits {
    heartbeat: Duration,
    max_streams: usize,
    max_per_session: usize,
    lifetime: Duration,
}

impl Default for LogLimits {
    /// [`HEARTBEAT_MS`], [`MAX_LOG_STREAMS`], [`MAX_SESSION_LOG_STREAMS`] and [`MAX_LOG_LIFETIME`].
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_millis(HEARTBEAT_MS),
            max_streams: MAX_LOG_STREAMS,
            max_per_session: MAX_SESSION_LOG_STREAMS,
            lifetime: MAX_LOG_LIFETIME,
        }
    }
}

impl LogLimits {
    /// Send a heartbeat after `heartbeat` of silence.
    ///
    /// # Errors
    ///
    /// [`InvalidHeartbeat`] when `heartbeat` is zero.
    pub const fn with_heartbeat(mut self, heartbeat: Duration) -> Result<Self, InvalidHeartbeat> {
        if heartbeat.is_zero() {
            return Err(InvalidHeartbeat);
        }
        self.heartbeat = heartbeat;
        Ok(self)
    }

    /// Hold at most `max` streams open across all sessions.
    #[must_use]
    pub const fn with_max_streams(mut self, max: usize) -> Self {
        self.max_streams = max;
        self
    }

    /// Hold at most `max` streams open for one session.
    #[must_use]
    pub const fn with_max_per_session(mut self, max: usize) -> Self {
        self.max_per_session = max;
        self
    }

    /// End every stream cleanly `lifetime` after it opens.
    #[must_use]
    pub const fn with_lifetime(mut self, lifetime: Duration) -> Self {
        self.lifetime = lifetime;
        self
    }

    /// Heartbeat interval.
    pub const fn heartbeat(self) -> Duration {
        self.heartbeat
    }

    /// Concurrent stream cap across all sessions.
    pub const fn max_streams(self) -> usize {
        self.max_streams
    }

    /// Concurrent stream cap for one session.
    pub const fn max_per_session(self) -> usize {
        self.max_per_session
    }

    /// Longest a stream stays open.
    pub const fn lifetime(self) -> Duration {
        self.lifetime
    }
}

struct Sessions {
    keys: RandomState,
    max: usize,
    open: Mutex<HashMap<u64, usize>>,
}

struct SessionSlot {
    sessions: Arc<Sessions>,
    key: u64,
}

impl Sessions {
    fn take(self: &Arc<Self>, id: &SessionId) -> Option<SessionSlot> {
        let key = self.keys.hash_one(id);
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let held = open.entry(key).or_default();
        if *held >= self.max {
            return None;
        }
        *held += 1;
        Some(SessionSlot {
            sessions: Arc::clone(self),
            key,
        })
    }
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        let mut open = self
            .sessions
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = open.get_mut(&self.key) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                open.remove(&self.key);
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Gate {
    origin: HeaderValue,
    slots: Arc<Semaphore>,
    sessions: Arc<Sessions>,
}

impl Gate {
    pub(crate) fn new(origin: HeaderValue, limits: LogLimits) -> Self {
        Self {
            origin,
            slots: Arc::new(Semaphore::new(limits.max_streams)),
            sessions: Arc::new(Sessions {
                keys: RandomState::new(),
                max: limits.max_per_session,
                open: Mutex::new(HashMap::new()),
            }),
        }
    }
}

fn origin_ok(headers: &HeaderMap, origin: &HeaderValue) -> bool {
    let mut sent = headers.get_all(header::ORIGIN).iter();
    match (sent.next(), sent.next()) {
        (Some(one), None) => one.as_bytes() == origin.as_bytes(),
        _ => false,
    }
}

pub(crate) async fn gate(State(gate): State<Gate>, mut req: Request, next: Next) -> Response {
    if !origin_ok(req.headers(), &gate.origin) {
        return PageError::Forbidden.into_response();
    }
    let id = match session_cookie(
        req.headers()
            .get_all(header::COOKIE)
            .iter()
            .map(HeaderValue::as_bytes),
    ) {
        Ok(id) => id,
        Err(refusal) => return refusal.into_response(),
    };
    let Ok(slot) = Arc::clone(&gate.slots).try_acquire_owned() else {
        return PageError::Unavailable.into_response();
    };
    let Some(session_slot) = gate.sessions.take(&id) else {
        return error_json(
            PageError::Unavailable.status(),
            "unavailable",
            Some(MESSAGE_SESSION_STREAMS),
        );
    };
    req.extensions_mut().insert(id);
    let (parts, body) = next.run(req).await.into_parts();
    let held = body.map_frame(move |frame| {
        let _ = (&slot, &session_slot);
        frame
    });
    Response::from_parts(parts, Body::new(held))
}

/// The `poc.v1.LogService` Connect handler.
pub(crate) struct LogService {
    upstream: Upstream,
    heartbeat: Duration,
    lifetime: Duration,
}

impl LogService {
    pub(crate) const fn new(upstream: Upstream, limits: LogLimits) -> Self {
        Self {
            upstream,
            heartbeat: limits.heartbeat,
            lifetime: limits.lifetime,
        }
    }
}

fn connect_error(code: Code) -> ConnectError {
    match PageError::from_code(code) {
        PageError::Unauthenticated => ConnectError::unauthenticated(MESSAGE_UNAUTHENTICATED),
        PageError::Forbidden => ConnectError::permission_denied(MESSAGE_FORBIDDEN),
        PageError::NotFound => ConnectError::not_found(MESSAGE_NOT_FOUND),
        PageError::Unavailable => ConnectError::unavailable(MESSAGE_UNAVAILABLE),
        PageError::Internal => ConnectError::internal(MESSAGE_INTERNAL),
    }
}

type Item = Result<StreamShellLogChunk, Code>;

async fn pump(
    upstream: Upstream,
    id: SessionId,
    req: StreamShellLogRequest,
    tx: mpsc::Sender<Item>,
) {
    let mut client = FleetJobsClient::with_interceptor(upstream.channel(), Credentials::Read(id));
    let opened = tokio::time::timeout(upstream.call_timeout(), client.stream_shell_log(req)).await;
    let mut chunks = match opened {
        Ok(Ok(reply)) => reply.into_inner(),
        Ok(Err(status)) => {
            let _ = tx.send(Err(status.code())).await;
            return;
        }
        Err(_) => {
            let _ = tx.send(Err(Code::Unavailable)).await;
            return;
        }
    };
    loop {
        let item = match chunks.message().await {
            Ok(Some(chunk)) => Ok(chunk),
            Ok(None) => return,
            Err(status) => Err(status.code()),
        };
        let last = item.is_err();
        if tx.send(item).await.is_err() || last {
            return;
        }
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Follow {
    rx: mpsc::Receiver<Item>,
    _task: AbortOnDrop,
    heartbeat: Duration,
    deadline: Instant,
}

fn chunk(c: StreamShellLogChunk) -> FollowResponse {
    let chunk = Chunk {
        command_id: c.command_id,
        seq: c.seq,
        bytes: c.bytes,
        status: c.status.into(),
        ..Default::default()
    };
    FollowResponse {
        kind: Some(follow_response::Kind::Chunk(Box::new(chunk))),
        ..Default::default()
    }
}

fn heartbeat() -> FollowResponse {
    FollowResponse {
        kind: Some(follow_response::Kind::Heartbeat(Box::default())),
        ..Default::default()
    }
}

async fn next_frame(mut f: Follow) -> Option<(Result<FollowResponse, ConnectError>, Follow)> {
    let beat = Instant::now() + f.heartbeat;
    let wake = beat.min(f.deadline);
    tokio::select! {
        item = f.rx.recv() => match item {
            Some(Ok(c)) => Some((Ok(chunk(c)), f)),
            Some(Err(code)) => Some((Err(connect_error(code)), f)),
            None => None,
        },
        () = tokio::time::sleep_until(wake) => {
            (wake < f.deadline).then(|| (Ok(heartbeat()), f))
        }
    }
}

impl Handler for LogService {
    async fn follow(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, FollowRequest>,
    ) -> ServiceResult<ServiceStream<impl connectrpc::Encodable<FollowResponse> + Send + use<>>>
    {
        let Some(id) = ctx.extensions().get::<SessionId>().cloned() else {
            return Err(ConnectError::unauthenticated(MESSAGE_UNAUTHENTICATED));
        };
        let view = request.view();
        let (Some(job_id), Some(command_id)) =
            (parse_id(view.job_id), parse_task_id(view.command_id))
        else {
            return Err(ConnectError::invalid_argument(MESSAGE_BAD_FOLLOW));
        };
        let req = StreamShellLogRequest {
            job_id,
            command_id,
            from_seq: view.from_seq,
        };
        let (tx, rx) = mpsc::channel(LOG_BUFFER);
        let deadline = Instant::now() + self.lifetime;
        let pumped = pump(self.upstream.clone(), id, req, tx);
        let task = tokio::spawn(async move {
            let _ = tokio::time::timeout_at(deadline, pumped).await;
        });
        let follow = Follow {
            rx,
            _task: AbortOnDrop(task),
            heartbeat: self.heartbeat,
            deadline,
        };
        let frames: ServiceStream<FollowResponse> =
            Box::pin(futures::stream::unfold(follow, next_frame));
        connectrpc::Response::ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::origin_ok;
    use axum::http::{HeaderMap, HeaderValue, header};

    fn headers(values: &[&[u8]]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for v in values {
            if let Ok(v) = HeaderValue::from_bytes(v) {
                map.append(header::ORIGIN, v);
            }
        }
        map
    }

    #[test]
    fn origin_must_be_one_exact_value() {
        let want = HeaderValue::from_static("https://fleet.example");
        assert!(origin_ok(&headers(&[b"https://fleet.example"]), &want));
        let hostile: [&[&[u8]]; 19] = [
            &[],
            &[b""],
            &[b"null"],
            &[b"https://fleet.example/"],
            &[b"https://FLEET.example"],
            &[b"HTTPS://fleet.example"],
            &[b"https://fleet.example:443"],
            &[b"http://fleet.example"],
            &[b"https://fleet.example "],
            &[b" https://fleet.example"],
            &[b"https://fleet.example\t"],
            &[b"https://fleet.example.evil"],
            &[b"https://evil@fleet.example"],
            &[b"https://fleet\\example"],
            &[b"https://[::1]"],
            &[b"https://fleet.example\xc2\x85"],
            &[b"https://fleet.example\xe2\x80\xa8"],
            &[b"https://fleet.example", b"https://fleet.example"],
            &[b"https://evil.example", b"https://fleet.example"],
        ];
        for (n, case) in hostile.iter().enumerate() {
            assert!(!origin_ok(&headers(case), &want), "row {n}");
        }
    }
}
