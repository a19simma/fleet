//! Scripted fake of the `fleet.v1` upstream for tests and the e2e example.
//!
//! [`Fake::start`] serves `FleetSession`, `FleetBoxes`, `FleetJobs` and
//! `FleetAccount` on an ephemeral `127.0.0.1` port. Each RPC answers with the
//! next [`Reply`] queued for its method name by [`Fake::script_queue`], else
//! the [`Reply`] scripted for it, [`Reply::Empty`] when unscripted.
//! `StreamShellLog` plays the [`Step`] list from [`Fake::script_stream`]. Every
//! call is recorded as a [`Call`] with its client, session and CSRF metadata, and a
//! handler dropped before it finished counts as a cancellation.
//!
//! The e2e example includes this file with `#[path]`, so it never enters the
//! shipped binary.
#![expect(
    unreachable_pub,
    reason = "each test binary mounts this module privately"
)]

use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use futures::Stream;
use prost::Message;
use s4_prerender_stream::fleet::v1::{
    CancelJobRequest, CreateApiTokenReply, CreateApiTokenRequest, CreateDeviceCodeReply,
    CreateDeviceCodeRequest, DeletePasskeyReply, DeletePasskeyRequest, EndSessionReply,
    EndSessionRequest, GetJobRequest, GetJobTimingReply, GetJobTimingRequest, GetSessionReply,
    GetSessionRequest, GetStatsReply, GetStatsRequest, Job, ListApiTokensReply,
    ListApiTokensRequest, ListBoxesPageReply, ListBoxesPageRequest, ListJobsPageReply,
    ListJobsPageRequest, ListJobsReply, ListJobsRequest, ListPasskeysReply, ListPasskeysRequest,
    ReadJobEventsReply, ReadJobEventsRequest, ReadTranscriptReply, ReadTranscriptRequest,
    RevokeApiTokenReply, RevokeApiTokenRequest, StreamShellLogChunk, StreamShellLogRequest,
    SubmitJobRequest,
    fleet_account_server::{FleetAccount, FleetAccountServer},
    fleet_boxes_server::{FleetBoxes, FleetBoxesServer},
    fleet_jobs_server::{FleetJobs, FleetJobsServer},
    fleet_session_server::{FleetSession, FleetSessionServer},
};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    task::JoinHandle,
};
use tonic::{
    Code, Request, Response, Status,
    transport::{Server, server::TcpIncoming},
};

/// Every RPC the fake serves, in service order.
pub const METHODS: [&str; 19] = [
    "GetSession",
    "EndSession",
    "ListBoxesPage",
    "SubmitJob",
    "GetJob",
    "ListJobsPage",
    "ListJobs",
    "CancelJob",
    "ReadTranscript",
    "ReadJobEvents",
    "GetStats",
    "GetJobTiming",
    "StreamShellLog",
    "ListApiTokens",
    "CreateApiToken",
    "RevokeApiToken",
    "ListPasskeys",
    "DeletePasskey",
    "CreateDeviceCode",
];

const SESSION_HEADER: &str = "x-fleet-session";
const CLIENT_HEADER: &str = "x-fleet-client";
const CSRF_HEADER: &str = "x-fleet-csrf";
/// Message on every scripted error status; a reply must never carry it.
pub const SCRIPTED: &str = "UPSTREAM-LEAK-7f3a scripted by fake";
const UNDECODABLE: &str = "scripted reply does not decode";

/// How one RPC answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    /// Answer with this prost-encoded message; build it with [`Reply::ok`].
    Ok(Vec<u8>),
    /// Answer with the default message of the reply type.
    Empty,
    /// Fail with this code and a fixed message.
    Status(Code),
    /// Wait this long, then answer [`Reply::Empty`]; a shorter tonic deadline drops the handler and the client sees `Cancelled`.
    Slow(Duration),
    /// Wait this long, then fail with this code and a fixed message.
    Late(Duration, Code),
}

impl Reply {
    /// Script `message` as the ok reply.
    pub fn ok(message: &impl Message) -> Self {
        Self::Ok(message.encode_to_vec())
    }

    async fn resolve<R: Message + Default>(self) -> Result<R, Status> {
        match self {
            Self::Ok(bytes) => {
                R::decode(bytes.as_slice()).map_err(|_| Status::internal(UNDECODABLE))
            }
            Self::Empty => Ok(R::default()),
            Self::Status(code) => Err(Status::new(code, SCRIPTED)),
            Self::Slow(wait) => {
                tokio::time::sleep(wait).await;
                Ok(R::default())
            }
            Self::Late(wait, code) => {
                tokio::time::sleep(wait).await;
                Err(Status::new(code, SCRIPTED))
            }
        }
    }
}

/// One step of the scripted `StreamShellLog` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Send this chunk.
    Chunk(StreamShellLogChunk),
    /// Send nothing for this long.
    Silence(Duration),
    /// End the stream cleanly.
    End,
    /// Send this status as the stream's error and end.
    Error(Code),
}

/// One recorded RPC call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// Method name as listed in [`METHODS`].
    pub method: &'static str,
    /// Every `x-fleet-client` value sent, in order.
    pub client: Vec<String>,
    /// Every `x-fleet-session` value sent, in order.
    pub session: Vec<String>,
    /// Every `x-fleet-csrf` value sent, in order.
    pub csrf: Vec<String>,
    /// The prost-encoded request message.
    pub request: Vec<u8>,
}

impl Call {
    /// Decode the recorded request as `T`.
    pub fn decode<T: Message + Default>(&self) -> Result<T, prost::DecodeError> {
        T::decode(self.request.as_slice())
    }
}

/// A method name outside [`METHODS`] was scripted.
#[derive(Debug)]
pub struct UnknownMethod;

impl std::fmt::Display for UnknownMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the fake serves no such method")
    }
}

impl std::error::Error for UnknownMethod {}

struct State {
    replies: Mutex<HashMap<&'static str, Reply>>,
    queues: Mutex<HashMap<&'static str, VecDeque<Reply>>>,
    steps: Mutex<Vec<Step>>,
    calls: Mutex<Vec<Call>>,
    cancellations: watch::Sender<usize>,
}

struct CancelGuard {
    state: Arc<State>,
    finished: bool,
}

impl CancelGuard {
    fn finish(&mut self) {
        self.finished = true;
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.state.cancellations.send_modify(|n| *n += 1);
        }
    }
}

#[derive(Clone)]
struct Handler {
    state: Arc<State>,
}

fn values<T>(request: &Request<T>, key: &str) -> Vec<String> {
    request
        .metadata()
        .get_all(key)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .collect()
}

impl Handler {
    fn record<Q: Message>(&self, method: &'static str, request: &Request<Q>) -> Reply {
        let call = Call {
            method,
            client: values(request, CLIENT_HEADER),
            session: values(request, SESSION_HEADER),
            csrf: values(request, CSRF_HEADER),
            request: request.get_ref().encode_to_vec(),
        };
        self.state
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
        let queued = self
            .state
            .queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(method)
            .and_then(VecDeque::pop_front);
        if let Some(reply) = queued {
            return reply;
        }
        self.state
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(method)
            .cloned()
            .unwrap_or(Reply::Empty)
    }

    fn guard(&self) -> CancelGuard {
        CancelGuard {
            state: Arc::clone(&self.state),
            finished: false,
        }
    }

    async fn unary<Q: Message, R: Message + Default>(
        &self,
        method: &'static str,
        request: Request<Q>,
    ) -> Result<Response<R>, Status> {
        let reply = self.record(method, &request);
        let mut guard = self.guard();
        let out = reply.resolve::<R>().await;
        guard.finish();
        out.map(Response::new)
    }
}

struct Cursor {
    steps: VecDeque<Step>,
    guard: CancelGuard,
}

type ChunkStream = Pin<Box<dyn Stream<Item = Result<StreamShellLogChunk, Status>> + Send>>;

fn play(steps: Vec<Step>, guard: CancelGuard) -> ChunkStream {
    let cursor = Cursor {
        steps: steps.into(),
        guard,
    };
    Box::pin(futures::stream::unfold(cursor, |mut c| async move {
        if c.guard.finished {
            return None;
        }
        loop {
            match c.steps.pop_front() {
                Some(Step::Chunk(chunk)) => return Some((Ok(chunk), c)),
                Some(Step::Silence(wait)) => tokio::time::sleep(wait).await,
                Some(Step::End) => {
                    c.guard.finish();
                    return None;
                }
                Some(Step::Error(code)) => {
                    c.guard.finish();
                    return Some((Err(Status::new(code, SCRIPTED)), c));
                }
                None => std::future::pending::<()>().await,
            }
        }
    }))
}

macro_rules! unary_service {
    ($service:ident { $($name:ident, $method:literal, $req:ty, $rep:ty;)* } $($extra:tt)*) => {
        #[tonic::async_trait]
        impl $service for Handler {
            $(
                async fn $name(&self, request: Request<$req>) -> Result<Response<$rep>, Status> {
                    self.unary($method, request).await
                }
            )*
            $($extra)*
        }
    };
}

unary_service!(FleetSession {
    get_session, "GetSession", GetSessionRequest, GetSessionReply;
    end_session, "EndSession", EndSessionRequest, EndSessionReply;
});

unary_service!(FleetBoxes {
    list_boxes_page, "ListBoxesPage", ListBoxesPageRequest, ListBoxesPageReply;
});

unary_service!(FleetJobs {
    submit_job, "SubmitJob", SubmitJobRequest, Job;
    get_job, "GetJob", GetJobRequest, Job;
    list_jobs_page, "ListJobsPage", ListJobsPageRequest, ListJobsPageReply;
    list_jobs, "ListJobs", ListJobsRequest, ListJobsReply;
    cancel_job, "CancelJob", CancelJobRequest, Job;
    read_transcript, "ReadTranscript", ReadTranscriptRequest, ReadTranscriptReply;
    read_job_events, "ReadJobEvents", ReadJobEventsRequest, ReadJobEventsReply;
    get_stats, "GetStats", GetStatsRequest, GetStatsReply;
    get_job_timing, "GetJobTiming", GetJobTimingRequest, GetJobTimingReply;
}
    type StreamShellLogStream = ChunkStream;

    async fn stream_shell_log(
        &self,
        request: Request<StreamShellLogRequest>,
    ) -> Result<Response<ChunkStream>, Status> {
        self.unary::<_, ()>("StreamShellLog", request).await?;
        let steps = self
            .state
            .steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(Response::new(play(steps, self.guard())))
    }
);

unary_service!(FleetAccount {
    list_api_tokens, "ListApiTokens", ListApiTokensRequest, ListApiTokensReply;
    create_api_token, "CreateApiToken", CreateApiTokenRequest, CreateApiTokenReply;
    revoke_api_token, "RevokeApiToken", RevokeApiTokenRequest, RevokeApiTokenReply;
    list_passkeys, "ListPasskeys", ListPasskeysRequest, ListPasskeysReply;
    delete_passkey, "DeletePasskey", DeletePasskeyRequest, DeletePasskeyReply;
    create_device_code, "CreateDeviceCode", CreateDeviceCodeRequest, CreateDeviceCodeReply;
});

/// A running fake upstream; dropping it stops the server.
pub struct Fake {
    addr: SocketAddr,
    state: Arc<State>,
    shutdown: Option<oneshot::Sender<()>>,
    server: JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Fake {
    /// Bind `127.0.0.1:0` and serve the four services.
    pub async fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(State {
            replies: Mutex::new(HashMap::new()),
            queues: Mutex::new(HashMap::new()),
            steps: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            cancellations: watch::Sender::new(0),
        });
        let handler = Handler {
            state: Arc::clone(&state),
        };
        let (shutdown, stop) = oneshot::channel();
        let router = Server::builder()
            .add_service(FleetSessionServer::new(handler.clone()))
            .add_service(FleetBoxesServer::new(handler.clone()))
            .add_service(FleetJobsServer::new(handler.clone()))
            .add_service(FleetAccountServer::new(handler));
        let server = tokio::spawn(router.serve_with_incoming_shutdown(
            TcpIncoming::from(listener),
            async {
                let _ = stop.await;
            },
        ));
        Ok(Self {
            addr,
            state,
            shutdown: Some(shutdown),
            server,
        })
    }

    /// The bound address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// `http://` URI of the bound address, for a tonic `Channel`.
    pub fn uri(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Script every later call of `method` to answer with `reply`.
    pub fn script(&self, method: &str, reply: Reply) -> Result<(), UnknownMethod> {
        let key = METHODS
            .iter()
            .find(|m| **m == method)
            .ok_or(UnknownMethod)?;
        self.state
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, reply);
        Ok(())
    }

    /// Queue `replies` for the next calls of `method`, one per call, ahead of its [`Fake::script`] reply.
    pub fn script_queue(&self, method: &str, replies: Vec<Reply>) -> Result<(), UnknownMethod> {
        let key = METHODS
            .iter()
            .find(|m| **m == method)
            .ok_or(UnknownMethod)?;
        self.state
            .queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_default()
            .extend(replies);
        Ok(())
    }

    /// Script the body every later `StreamShellLog` plays; a list without
    /// [`Step::End`] or [`Step::Error`] holds the stream open after its last step.
    pub fn script_stream(&self, steps: Vec<Step>) {
        *self
            .state
            .steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = steps;
    }

    /// Every call so far, in arrival order.
    pub fn calls(&self) -> Vec<Call> {
        self.state
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Count of handlers and streams dropped before they finished.
    pub fn cancellations(&self) -> watch::Receiver<usize> {
        self.state.cancellations.subscribe()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(stop) = self.shutdown.take() {
            let _ = stop.send(());
        }
        self.server.abort();
    }
}
