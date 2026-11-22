//! The `ask` Job socket service and the runner's view of open Asks (ADR-0102).
//!
//! A Job asks its owner for a decision or a plan approval through `fleetd ask-mcp`, which talks
//! to [`AskService`] over the Job socket. The service validates the spec once with
//! [`fleet_core::ask::AskSpec::from_json`], submits it through an [`AskBackend`], and holds one
//! `PollAsk` long poll per open Ask in a task the service owns. The outcome is returned to the
//! agent exactly once. Each open Ask is recorded in the Job's [`AskGate`], which the runner reads
//! to report `AWAITING_INPUT` and to pause the wall-clock timeout.
//!
//! Every refusal sent to the agent is a fixed code. A server status message is never forwarded.
//! Frames are lines under [`crate::jobsock::MAX_FRAME_BYTES`].

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_core::Redactor;
use fleet_core::ask::{
    AskSpec, MAX_ASKS_PER_JOB, MAX_IDEMPOTENCY_KEY_BYTES, MAX_POLL_WAIT_S, Outcome,
};
use fleet_proto::v1::fleet_ask_worker_client::FleetAskWorkerClient;
use fleet_proto::v1::{
    AskState as WireState, PollAskReply, PollAskRequest, SubmitAskReply, SubmitAskRequest,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::{Code, Request, Status};

use crate::error::Error;
use crate::jobsock::{
    JobContext, MAX_FRAME_BYTES, PerJob, ServeFuture, Service, read_frame, write_frame,
};
use crate::poller::{CALL_BACKSTOP, Token};

pub use crate::ask_text::{ASK_PROTOCOL, outcome_text};

/// The MCP server name the runner injects. Tool ids read `mcp__fleet_ask__<tool>`.
pub const MCP_SERVER: &str = "fleet_ask";

/// The installed `fleetd` binary the MCP config starts.
pub const FLEETD_BINARY: &str = "/usr/local/bin/fleetd";

/// The permission rule that allows every tool of the ask MCP server.
pub const MCP_ALLOWED_TOOLS: &str = "mcp__fleet_ask";

/// Seconds of one `PollAsk`. The channel timeout is [`fleet_proto::CALL_BUDGET`], so the long
/// poll stays under it and the protocol cap [`MAX_POLL_WAIT_S`] is never reached.
pub const POLL_WAIT_S: u32 = 8;

const _: () = assert!(POLL_WAIT_S <= MAX_POLL_WAIT_S);
const _: () = assert!((POLL_WAIT_S as u64) < fleet_proto::CALL_BUDGET.as_secs());

/// Longest one `wait` request blocks before it answers `pending`.
pub const WAIT_SLICE: Duration = Duration::from_secs(60);

/// Most `SubmitAsk` attempts of one request, on a transient failure only.
pub const MAX_SUBMIT_ATTEMPTS: u32 = 3;

/// How long a poll task keeps retrying a dead server past the Ask's expiry.
pub const POLL_GRACE: Duration = Duration::from_secs(120);

const RETRY_BACKOFF: Duration = Duration::from_secs(2);
const MAX_ASK_ID_BYTES: usize = 64;

/// The most time to live a Job may ask for in total. Past it, `submit` answers `limit`.
const MAX_GRANTED_TTL_S: u64 = 8 * 60 * 60;

/// Why a call to the server failed, as a fixed code the agent sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AskFailure {
    /// The server refused the spec.
    Invalid,
    /// The Ask is not open at that version, is not found, or the lease is gone.
    Refused,
    /// A cap on asks was reached.
    Limit,
    /// The server could not be reached or failed.
    Unavailable,
}

impl AskFailure {
    /// Maps a status to a code. The status message is dropped.
    #[must_use]
    pub fn from_status(status: &Status) -> Self {
        match status.code() {
            Code::InvalidArgument => Self::Invalid,
            Code::FailedPrecondition
            | Code::NotFound
            | Code::PermissionDenied
            | Code::Unauthenticated
            | Code::Aborted
            | Code::AlreadyExists => Self::Refused,
            Code::ResourceExhausted => Self::Limit,
            _ => Self::Unavailable,
        }
    }

    /// The fixed code text.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::Refused => "refused",
            Self::Limit => "limit",
            Self::Unavailable => "unavailable",
        }
    }
}

/// A boxed future of one backend call.
pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, AskFailure>> + Send + 'a>>;

/// The two worker RPCs the service uses. A test supplies a fake.
pub trait AskBackend: Send + Sync {
    /// `FleetAskWorker.SubmitAsk`.
    fn submit(&self, request: SubmitAskRequest) -> BackendFuture<'_, SubmitAskReply>;

    /// `FleetAskWorker.PollAsk`.
    fn poll(&self, request: PollAskRequest) -> BackendFuture<'_, PollAskReply>;
}

#[derive(Clone)]
struct Attach(Token);

impl Interceptor for Attach {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        let header = self
            .0
            .header()
            .map_err(|_| Status::unauthenticated("token is not usable"))?;
        request.metadata_mut().insert("authorization", header);
        Ok(request)
    }
}

type Client = FleetAskWorkerClient<InterceptedService<Channel, Attach>>;

/// The production [`AskBackend`]: `FleetAskWorker` over the box channel with the box token.
pub struct GrpcAskBackend {
    channel: Channel,
    attach: Attach,
}

impl std::fmt::Debug for GrpcAskBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrpcAskBackend").finish_non_exhaustive()
    }
}

impl GrpcAskBackend {
    /// A backend over `channel`, reading `token` on every call so a renewal reaches it.
    ///
    /// # Errors
    ///
    /// Fails when the token is not a valid header value. The error never holds it.
    pub fn new(channel: Channel, token: &Token) -> Result<Self, Error> {
        token.header()?;
        Ok(Self {
            channel,
            attach: Attach(token.clone()),
        })
    }

    fn client(&self) -> Client {
        FleetAskWorkerClient::with_interceptor(self.channel.clone(), self.attach.clone())
    }
}

impl AskBackend for GrpcAskBackend {
    fn submit(&self, request: SubmitAskRequest) -> BackendFuture<'_, SubmitAskReply> {
        Box::pin(async move {
            let mut client = self.client();
            tokio::time::timeout(CALL_BACKSTOP, client.submit_ask(request))
                .await
                .map_err(|_| AskFailure::Unavailable)?
                .map(tonic::Response::into_inner)
                .map_err(|status| AskFailure::from_status(&status))
        })
    }

    fn poll(&self, request: PollAskRequest) -> BackendFuture<'_, PollAskReply> {
        Box::pin(async move {
            let mut client = self.client();
            tokio::time::timeout(CALL_BACKSTOP, client.poll_ask(request))
                .await
                .map_err(|_| AskFailure::Unavailable)?
                .map(tonic::Response::into_inner)
                .map_err(|status| AskFailure::from_status(&status))
        })
    }
}

#[derive(Default)]
struct GateState {
    open: HashMap<String, Duration>,
    since: Option<Instant>,
    cap: Duration,
    credit: Duration,
}

/// The open Asks of one Job, read by the runner.
///
/// While any Ask is open the Job reports `AWAITING_INPUT` and its wall-clock timeout is paused.
/// When the last Ask closes, the time it was open becomes a credit the runner adds to its
/// deadline, at most the longest time to live among the Asks open in that stretch.
#[derive(Debug)]
pub struct AskGate {
    state: Mutex<GateState>,
    changed: watch::Sender<bool>,
}

impl std::fmt::Debug for GateState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateState")
            .field("open", &self.open.len())
            .finish_non_exhaustive()
    }
}

impl Default for AskGate {
    fn default() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            changed: watch::channel(false).0,
        }
    }
}

impl AskGate {
    fn state(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records `ask_id` as open for at most `ttl`.
    pub fn open(&self, ask_id: &str, ttl: Duration) {
        let mut state = self.state();
        if state.open.is_empty() {
            state.since = Some(Instant::now());
            state.cap = Duration::ZERO;
        }
        state.cap = state.cap.max(ttl);
        state.open.insert(ask_id.to_owned(), ttl);
        drop(state);
        self.changed.send_replace(true);
    }

    /// Records `ask_id` as closed. Closing an Ask that is not open does nothing.
    pub fn close(&self, ask_id: &str) {
        let mut state = self.state();
        if state.open.remove(ask_id).is_none() || !state.open.is_empty() {
            return;
        }
        if let Some(since) = state.since.take() {
            let credit = since.elapsed().min(state.cap);
            state.credit = state.credit.saturating_add(credit);
        }
        drop(state);
        self.changed.send_replace(false);
    }

    /// Whether an Ask is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        !self.state().open.is_empty()
    }

    /// A receiver that holds whether an Ask is open and wakes on every change.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.changed.subscribe()
    }

    /// The credit earned since the last call. The runner adds it to its deadline.
    pub fn take_credit(&self) -> Duration {
        std::mem::take(&mut self.state().credit)
    }
}

/// The gates of the Jobs a runner serves, by Job id.
#[derive(Clone, Debug, Default)]
pub struct AskGates {
    gates: Arc<Mutex<HashMap<String, Arc<AskGate>>>>,
}

impl AskGates {
    /// An empty set of gates.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<AskGate>>> {
        self.gates.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The gate of `job_id`, created on first use.
    #[must_use]
    pub fn gate(&self, job_id: &str) -> Arc<AskGate> {
        Arc::clone(self.map().entry(job_id.to_owned()).or_default())
    }

    /// The gate of `job_id` if one exists.
    #[must_use]
    pub fn get(&self, job_id: &str) -> Option<Arc<AskGate>> {
        self.map().get(job_id).cloned()
    }

    /// Drops the gate of `job_id`.
    pub fn forget(&self, job_id: &str) {
        self.map().remove(job_id);
    }

    /// How many Jobs hold a gate.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map().len()
    }

    /// Whether no Job holds a gate.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map().is_empty()
    }
}

type Polled = Option<Result<PollAskReply, AskFailure>>;

fn latest(rx: &watch::Receiver<Polled>) -> Polled {
    let value = rx.borrow();
    value.clone()
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Claim {
    Idle,
    InFlight,
    Delivered,
}

struct Tracked {
    spec: AskSpec,
    version: u32,
    result: watch::Receiver<Polled>,
    claim: Claim,
    _task: AbortOnDrop,
}

/// Who a Job's asks are submitted as. The lease and owner checks of the server bind to these.
#[derive(Debug, Clone)]
pub struct AskIdentity {
    /// The Job id.
    pub job_id: String,
    /// The attempt of the claim.
    pub attempt: u32,
    /// The box name of the claim.
    pub box_name: String,
}

/// Timing of one [`AskService`]. A test shrinks it.
#[derive(Debug, Clone, Copy)]
pub struct AskTimings {
    /// Longest one `wait` request blocks.
    pub wait_slice: Duration,
    /// Pause before a poll or submit retry after a transient failure.
    pub retry_backoff: Duration,
    /// How long past expiry a poll task keeps retrying.
    pub poll_grace: Duration,
}

impl Default for AskTimings {
    fn default() -> Self {
        Self {
            wait_slice: WAIT_SLICE,
            retry_backoff: RETRY_BACKOFF,
            poll_grace: POLL_GRACE,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Op {
    Submit {
        spec: serde_json::Value,
        ask_id: Option<String>,
    },
    Wait {
        ask_id: String,
        wait_s: Option<u64>,
    },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Reply {
    Ok {
        ask_id: String,
        version: u32,
        expires_in_s: u32,
    },
    Pending,
    Done {
        state: &'static str,
        outcome: &'static str,
        text: String,
    },
    Error {
        code: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

impl Reply {
    fn encode(&mut self) -> Option<Vec<u8>> {
        loop {
            let bytes = serde_json::to_vec(&*self).ok()?;
            if bytes.len() <= MAX_FRAME_BYTES {
                return Some(bytes);
            }
            let Self::Done { text, .. } = self else {
                return None;
            };
            let mut keep = text.len() / 2;
            while !text.is_char_boundary(keep) {
                keep -= 1;
            }
            text.truncate(keep);
        }
    }

    const fn failed(failure: AskFailure) -> Self {
        Self::Error {
            code: failure.code(),
            detail: None,
        }
    }
}

/// The `ask` service of one Job.
///
/// Register one per Job in a [`crate::jobsock::PerJob`] before the agent launches. Dropping it,
/// which unregistering does, aborts every poll task and so every open long poll.
pub struct AskService {
    backend: Arc<dyn AskBackend>,
    identity: AskIdentity,
    gate: Arc<AskGate>,
    redactor: Redactor,
    timings: AskTimings,
    asks: Mutex<HashMap<String, Tracked>>,
    seq: AtomicU64,
    granted_s: AtomicU64,
    epoch: u128,
}

impl std::fmt::Debug for AskService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AskService")
            .field("job_id", &self.identity.job_id)
            .finish_non_exhaustive()
    }
}

impl AskService {
    /// A service for `identity` that submits through `backend` and records open Asks in `gate`.
    #[must_use]
    pub fn new(
        backend: Arc<dyn AskBackend>,
        identity: AskIdentity,
        gate: Arc<AskGate>,
        redactor: Redactor,
    ) -> Self {
        Self {
            backend,
            identity,
            gate,
            redactor,
            timings: AskTimings::default(),
            asks: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(0),
            granted_s: AtomicU64::new(0),
            epoch: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos()),
        }
    }

    /// Replaces the timings.
    #[must_use]
    pub const fn with_timings(mut self, timings: AskTimings) -> Self {
        self.timings = timings;
        self
    }

    fn asks(&self) -> std::sync::MutexGuard<'_, HashMap<String, Tracked>> {
        self.asks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn idempotency_key(&self) -> String {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let key = format!("{:x}-{seq}", self.epoch);
        debug_assert!(key.len() <= MAX_IDEMPOTENCY_KEY_BYTES);
        key
    }

    async fn handle(&self, frame: &[u8]) -> (Reply, Option<String>) {
        let Ok(request) = serde_json::from_slice::<Op>(frame) else {
            return (Reply::failed(AskFailure::Invalid), None);
        };
        match request {
            Op::Submit { spec, ask_id } => (self.submit(&spec, ask_id).await, None),
            Op::Wait { ask_id, wait_s } => self.wait(ask_id, wait_s).await,
        }
    }

    async fn submit(&self, spec: &serde_json::Value, ask_id: Option<String>) -> Reply {
        let Ok(bytes) = serde_json::to_vec(spec) else {
            return Reply::failed(AskFailure::Invalid);
        };
        let spec = match AskSpec::from_json(&bytes, &self.redactor) {
            Ok(spec) => spec,
            Err(err) => {
                return Reply::Error {
                    code: AskFailure::Invalid.code(),
                    detail: Some(err.to_string()),
                };
            }
        };
        let Ok(canonical) = spec.to_canonical_json() else {
            return Reply::failed(AskFailure::Invalid);
        };
        let Ok(spec_json) = String::from_utf8(canonical) else {
            return Reply::failed(AskFailure::Invalid);
        };
        let ttl_s = spec.ttl_s();
        if let Err(refused) = self.admit(ask_id.as_deref(), ttl_s) {
            return Reply::failed(refused);
        }
        let request = SubmitAskRequest {
            job_id: self.identity.job_id.clone(),
            attempt: self.identity.attempt,
            r#box: self.identity.box_name.clone(),
            idempotency_key: self.idempotency_key(),
            ask_id,
            spec_json,
        };
        let reply = match self.submit_with_retry(request).await {
            Ok(reply) => reply,
            Err(failure) => {
                self.granted_s.fetch_sub(u64::from(ttl_s), Ordering::SeqCst);
                return Reply::failed(failure);
            }
        };
        self.track(&reply, spec, ttl_s);
        Reply::Ok {
            ask_id: reply.ask_id,
            version: reply.version,
            expires_in_s: ttl_s,
        }
    }

    fn admit(&self, ask_id: Option<&str>, ttl_s: u32) -> Result<(), AskFailure> {
        let asks = self.asks();
        let verdict = match ask_id {
            Some(id) if valid_ask_id(id) && asks.contains_key(id) => Ok(()),
            Some(_) => Err(AskFailure::Refused),
            None if asks.len() >= MAX_ASKS_PER_JOB => Err(AskFailure::Limit),
            None => Ok(()),
        };
        drop(asks);
        verdict?;
        let ttl_s = u64::from(ttl_s);
        let granted = self.granted_s.fetch_add(ttl_s, Ordering::SeqCst);
        if granted.saturating_add(ttl_s) > MAX_GRANTED_TTL_S {
            self.granted_s.fetch_sub(ttl_s, Ordering::SeqCst);
            return Err(AskFailure::Limit);
        }
        Ok(())
    }

    async fn submit_with_retry(
        &self,
        request: SubmitAskRequest,
    ) -> Result<SubmitAskReply, AskFailure> {
        let mut attempt = 1;
        loop {
            match self.backend.submit(request.clone()).await {
                Err(AskFailure::Unavailable) if attempt < MAX_SUBMIT_ATTEMPTS => {
                    attempt += 1;
                    tokio::time::sleep(self.timings.retry_backoff).await;
                }
                other => return other,
            }
        }
    }

    fn track(&self, reply: &SubmitAskReply, spec: AskSpec, ttl_s: u32) {
        let ttl = Duration::from_secs(u64::from(ttl_s));
        self.gate.open(&reply.ask_id, ttl);
        let (tx, rx) = watch::channel(None);
        let task = tokio::spawn(poll_task(PollTask {
            backend: Arc::clone(&self.backend),
            identity: self.identity.clone(),
            gate: Arc::clone(&self.gate),
            ask_id: reply.ask_id.clone(),
            version: reply.version,
            ttl,
            timings: self.timings,
            tx,
        }));
        self.asks().insert(
            reply.ask_id.clone(),
            Tracked {
                spec,
                version: reply.version,
                result: rx,
                claim: Claim::Idle,
                _task: AbortOnDrop(task),
            },
        );
    }

    async fn wait(&self, ask_id: String, wait_s: Option<u64>) -> (Reply, Option<String>) {
        let mut rx = {
            let asks = self.asks();
            match asks.get(&ask_id) {
                Some(tracked) if tracked.claim != Claim::Delivered => tracked.result.clone(),
                _ => return (Reply::failed(AskFailure::Refused), None),
            }
        };
        let bound = wait_s
            .map_or(self.timings.wait_slice, Duration::from_secs)
            .min(self.timings.wait_slice);
        let waited = tokio::time::timeout(bound, rx.wait_for(Option::is_some))
            .await
            .map(|reached| reached.map(|_| ()));
        let polled = match waited {
            Ok(Ok(())) => latest(&rx),
            Ok(Err(_)) => Some(Err(AskFailure::Unavailable)),
            Err(_) => None,
        };
        let Some(polled) = polled else {
            return (Reply::Pending, None);
        };
        let (reply, delivered) = {
            let mut asks = self.asks();
            match asks.get_mut(&ask_id) {
                Some(tracked) if tracked.claim == Claim::Idle => {
                    let reply = match polled {
                        Ok(reply) => self.done(tracked, &ask_id, &reply),
                        Err(failure) => Reply::failed(failure),
                    };
                    let done = matches!(reply, Reply::Done { .. });
                    if done {
                        tracked.claim = Claim::InFlight;
                    }
                    (reply, done)
                }
                Some(tracked) if tracked.claim == Claim::InFlight => (Reply::Pending, false),
                _ => (Reply::failed(AskFailure::Refused), false),
            }
        };
        (reply, delivered.then_some(ask_id))
    }

    fn done(&self, tracked: &Tracked, ask_id: &str, reply: &PollAskReply) -> Reply {
        let state = WireState::try_from(reply.state).unwrap_or(WireState::Unspecified);
        let outcome = match state {
            WireState::Expired => Some(Outcome::expired(&tracked.spec)),
            WireState::Answered => reply.outcome_json.as_deref().and_then(|json| {
                Outcome::from_json(json.as_bytes(), &tracked.spec, &self.redactor).ok()
            }),
            WireState::Dismissed => reply
                .outcome_json
                .as_deref()
                .and_then(|json| {
                    Outcome::from_json(json.as_bytes(), &tracked.spec, &self.redactor).ok()
                })
                .or(match &tracked.spec {
                    AskSpec::Decision(_) => Some(Outcome::Dismiss),
                    AskSpec::Plan(_) => Some(Outcome::Reject { reason: None }),
                    _ => None,
                }),
            _ => None,
        };
        let name = state_name(state);
        match (state, outcome) {
            (WireState::Cancelled, _) => Reply::Done {
                state: name,
                outcome: "cancelled",
                text: outcome_text(&tracked.spec, None, ask_id, tracked.version),
            },
            (_, Some(outcome)) => Reply::Done {
                state: name,
                outcome: outcome.name(),
                text: outcome_text(&tracked.spec, Some(&outcome), ask_id, reply.version),
            },
            (_, None) => Reply::failed(AskFailure::Unavailable),
        }
    }

    fn settle(&self, ask_id: &str, sent: bool) {
        if let Some(tracked) = self.asks().get_mut(ask_id) {
            tracked.claim = if sent { Claim::Delivered } else { Claim::Idle };
        }
    }

    async fn serve_stream(&self, ctx: JobContext, stream: UnixStream) {
        let mut reader = BufReader::new(stream);
        let Ok(frame) = read_frame(&mut reader).await else {
            return;
        };
        let gone = async {
            let mut byte = [0u8; 1];
            while matches!(reader.read(&mut byte).await, Ok(read) if read > 0) {}
        };
        let handled = tokio::select! {
            biased;
            handled = self.handle(&frame) => handled,
            () = ctx.cancel.cancelled() => return,
            () = gone => return,
        };
        let (mut reply, delivered) = handled;
        let Some(bytes) = reply.encode() else {
            if let Some(ask_id) = delivered {
                self.settle(&ask_id, false);
            }
            return;
        };
        let mut stream = reader.into_inner();
        let sent = write_frame(&mut stream, &bytes).await.is_ok();
        let _ = stream.shutdown().await;
        if let Some(ask_id) = delivered {
            self.settle(&ask_id, sent);
        }
    }
}

impl Service for AskService {
    fn serve(&self, ctx: JobContext, stream: UnixStream) -> ServeFuture<'_> {
        Box::pin(self.serve_stream(ctx, stream))
    }
}

fn valid_ask_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ASK_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

const fn state_name(state: WireState) -> &'static str {
    match state {
        WireState::Unspecified => "unspecified",
        WireState::Open => "open",
        WireState::Rerolling => "rerolling",
        WireState::Answered => "answered",
        WireState::Dismissed => "dismissed",
        WireState::Expired => "expired",
        WireState::Cancelled => "cancelled",
    }
}

struct PollTask {
    backend: Arc<dyn AskBackend>,
    identity: AskIdentity,
    gate: Arc<AskGate>,
    ask_id: String,
    version: u32,
    ttl: Duration,
    timings: AskTimings,
    tx: watch::Sender<Polled>,
}

async fn poll_task(task: PollTask) {
    let give_up = Instant::now() + task.ttl.saturating_add(task.timings.poll_grace);
    let result = loop {
        if Instant::now() >= give_up {
            break Err(AskFailure::Unavailable);
        }
        let request = PollAskRequest {
            job_id: task.identity.job_id.clone(),
            attempt: task.identity.attempt,
            r#box: task.identity.box_name.clone(),
            ask_id: task.ask_id.clone(),
            version: task.version,
            wait_s: POLL_WAIT_S,
        };
        match task.backend.poll(request).await {
            Ok(reply) => {
                let state = WireState::try_from(reply.state).unwrap_or(WireState::Unspecified);
                let finished = matches!(
                    state,
                    WireState::Answered
                        | WireState::Dismissed
                        | WireState::Expired
                        | WireState::Cancelled
                );
                if finished {
                    break Ok(reply);
                }
                if state != WireState::Open {
                    tokio::time::sleep(task.timings.retry_backoff).await;
                }
            }
            Err(AskFailure::Unavailable) => {
                tokio::time::sleep(task.timings.retry_backoff).await;
            }
            Err(failure) => break Err(failure),
        }
    };
    task.gate.close(&task.ask_id);
    task.tx.send_replace(Some(result));
}

/// Whether a `system/init` line reports that the `fleet_ask` MCP server did not connect.
///
/// That is the case when the server is absent or listed with a status other than `connected`,
/// or the line carries `mcp_server_errors`. A line that is not `system/init` is `false`.
#[must_use]
pub fn init_reports_failure(line: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return false;
    };
    if value.get("type").and_then(|v| v.as_str()) != Some("system")
        || value.get("subtype").and_then(|v| v.as_str()) != Some("init")
    {
        return false;
    }
    let listed = value
        .get("mcp_servers")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(MCP_SERVER));
    let connected = listed
        .and_then(|entry| entry.get("status"))
        .and_then(|v| v.as_str())
        == Some("connected");
    let errors = value
        .get("mcp_server_errors")
        .is_some_and(|errors| match errors {
            serde_json::Value::Array(list) => !list.is_empty(),
            serde_json::Value::Object(map) => !map.is_empty(),
            serde_json::Value::Null => false,
            _ => true,
        });
    !connected || errors
}

/// The `--mcp-config` JSON that starts `fleetd ask-mcp` for `job_id`.
///
/// Every entry carries a `type`, because Claude Code skips an entry without one silently. The
/// job id travels in the entry's `env`, since Claude Code starts a stdio server with a reduced
/// environment.
#[must_use]
pub fn mcp_config(job_id: &str) -> String {
    serde_json::json!({
        "mcpServers": {
            MCP_SERVER: {
                "type": "stdio",
                "command": FLEETD_BINARY,
                "args": ["ask-mcp"],
                "env": { "FLEET_JOB_ID": job_id },
            }
        }
    })
    .to_string()
}

/// What the runner needs to register the ask service of a claimed Job.
pub struct AskWiring {
    registry: PerJob<AskService>,
    gates: AskGates,
    backend: Arc<dyn AskBackend>,
    redactor: Redactor,
}

impl std::fmt::Debug for AskWiring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AskWiring").finish_non_exhaustive()
    }
}

impl AskWiring {
    /// The registry the Job socket reads, the gates the agent runner reads, the backend that
    /// reaches the server and the daemon redactor.
    #[must_use]
    pub fn new(
        registry: PerJob<AskService>,
        gates: AskGates,
        backend: Arc<dyn AskBackend>,
        redactor: Redactor,
    ) -> Self {
        Self {
            registry,
            gates,
            backend,
            redactor,
        }
    }

    /// Registers the ask service of `identity` and creates its gate.
    ///
    /// # Errors
    ///
    /// Fails when the Job already has a service.
    pub fn register(&self, identity: AskIdentity, redactor: &Redactor) -> Result<(), String> {
        let job_id = identity.job_id.clone();
        let gate = self.gates.gate(&job_id);
        let service = AskService::new(
            Arc::clone(&self.backend),
            identity,
            gate,
            self.redactor.merged(redactor),
        );
        self.registry
            .register(&job_id, Arc::new(service))
            .map_err(|err| format!("{err:?}"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use fleet_core::Redactor;
    use fleet_proto::v1::{PollAskReply, SubmitAskReply};
    use serde_json::json;

    use super::{
        AskBackend, AskGate, AskIdentity, AskService, AskTimings, BackendFuture, MAX_FRAME_BYTES,
        MCP_SERVER, Reply, SubmitAskRequest, init_reports_failure, mcp_config,
    };
    use fleet_proto::v1::PollAskRequest;

    struct Endless {
        reply: PollAskReply,
        submits: AtomicU32,
    }

    impl AskBackend for Endless {
        fn submit(&self, _request: SubmitAskRequest) -> BackendFuture<'_, SubmitAskReply> {
            let n = self.submits.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(SubmitAskReply {
                ask_id: format!("a{n}"),
                version: 1,
                expires_at_unix: 0,
            })))
        }

        fn poll(&self, _request: PollAskRequest) -> BackendFuture<'_, PollAskReply> {
            let reply = self.reply.clone();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(reply)
            })
        }
    }

    fn service(reply: PollAskReply) -> (AskService, Arc<AskGate>) {
        let gate = Arc::new(AskGate::default());
        let service = AskService::new(
            Arc::new(Endless {
                reply,
                submits: AtomicU32::new(0),
            }),
            AskIdentity {
                job_id: "job1".to_owned(),
                attempt: 1,
                box_name: "alpha".to_owned(),
            },
            Arc::clone(&gate),
            Redactor::default(),
        )
        .with_timings(AskTimings {
            wait_slice: Duration::from_secs(600),
            retry_backoff: Duration::from_millis(10),
            poll_grace: Duration::from_secs(120),
        });
        (service, gate)
    }

    fn submit_frame(ttl_s: u32) -> Vec<u8> {
        json!({"op": "submit", "ask_id": null, "spec": {
            "kind": "decision", "key": "k", "question": "Which?", "expires_in_s": ttl_s,
            "options": [{"key": "a", "label": "A"}, {"key": "b", "label": "B"}]
        }})
        .to_string()
        .into_bytes()
    }

    fn status(reply: &Reply) -> serde_json::Value {
        serde_json::to_value(reply).expect("reply json")
    }

    fn open_reply(outcome: Option<&str>) -> PollAskReply {
        PollAskReply {
            state: 1,
            version: 1,
            outcome_json: outcome.map(str::to_owned),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_endless_rerolling_server_ends_the_ask_and_closes_the_gate() {
        let rerolling = PollAskReply {
            state: 2,
            ..open_reply(None)
        };
        let (service, gate) = service(rerolling);
        let (reply, _) = service.handle(&submit_frame(60)).await;
        assert_eq!(status(&reply)["status"], "ok");
        let wait = json!({"op": "wait", "ask_id": "a0", "wait_s": 600}).to_string();
        let (reply, delivered) = service.handle(wait.as_bytes()).await;
        assert_eq!(status(&reply)["status"], "error");
        assert!(delivered.is_none());
        assert!(!gate.is_open());
    }

    #[tokio::test(start_paused = true)]
    async fn an_outcome_on_a_state_that_is_not_answered_is_ignored() {
        let (service, gate) = service(open_reply(Some(r#"{"outcome":"pick","key":"a"}"#)));
        service.handle(&submit_frame(60)).await;
        let wait = json!({"op": "wait", "ask_id": "a0", "wait_s": 600}).to_string();
        let (reply, delivered) = service.handle(wait.as_bytes()).await;
        assert_eq!(status(&reply)["status"], "error");
        assert!(delivered.is_none());
        assert!(!gate.is_open());
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_cannot_ask_for_more_total_time_than_the_budget() {
        let (service, _gate) = service(open_reply(None));
        let mut codes = Vec::new();
        for _ in 0..3 {
            let (reply, _) = service.handle(&submit_frame(14_400)).await;
            let value = status(&reply);
            codes.push(value["status"] == "ok");
        }
        assert_eq!(codes, [true, true, false]);
    }

    #[test]
    fn a_reply_over_the_frame_cap_is_cut_to_fit() {
        let mut reply = Reply::Done {
            state: "answered",
            outcome: "steer",
            text: "é\n".repeat(100_000),
        };
        let bytes = reply.encode().expect("fits after cutting");
        assert!(bytes.len() <= MAX_FRAME_BYTES);
        assert!(serde_json::from_slice::<serde_json::Value>(&bytes).is_ok());
    }

    #[test]
    fn the_mcp_config_gives_the_entry_a_type_and_the_job_id() {
        let config: serde_json::Value = serde_json::from_str(&mcp_config("job7")).expect("json");
        let entry = &config["mcpServers"][MCP_SERVER];
        assert_eq!(entry["type"], "stdio");
        assert_eq!(entry["args"], json!(["ask-mcp"]));
        assert_eq!(entry["env"]["FLEET_JOB_ID"], "job7");
    }

    #[test]
    fn init_failure_is_read_from_the_server_status_and_the_error_list() {
        let init = |extra: serde_json::Value| {
            let mut line = json!({"type": "system", "subtype": "init"});
            if let (Some(map), Some(more)) = (line.as_object_mut(), extra.as_object()) {
                map.extend(more.clone());
            }
            line.to_string()
        };
        let connected = json!({"mcp_servers": [{"name": MCP_SERVER, "status": "connected"}]});
        let failed = json!({"mcp_servers": [{"name": MCP_SERVER, "status": "failed"}]});
        let with_errors = json!({
            "mcp_servers": [{"name": MCP_SERVER, "status": "connected"}],
            "mcp_server_errors": [{"name": MCP_SERVER}]
        });
        let cases = [
            (init(connected), false),
            (init(failed), true),
            (init(json!({})), true),
            (init(with_errors), true),
            (json!({"type": "assistant"}).to_string(), false),
            ("not json".to_owned(), false),
        ];
        for (line, expected) in cases {
            assert_eq!(init_reports_failure(line.as_bytes()), expected, "{line}");
        }
    }
}
