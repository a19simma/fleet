//! The fleetd half of the answer-from-phone journey: an MCP client talks to `ask_mcp::serve`,
//! which reaches the `ask` service over a live Job socket, which submits to a fake
//! `FleetAskWorker` and long polls it.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fleet_core::Redactor;
use fleet_core::ask::AskKind;
use fleet_proto::v1::fleet_ask_worker_server::{FleetAskWorker, FleetAskWorkerServer};
use fleet_proto::v1::{
    PollAskReply, PollAskRequest, PutAskImageChunk, PutAskImageReply, SubmitAskReply,
    SubmitAskRequest,
};
use fleetd::Config;
use fleetd::ask::{AskGates, AskIdentity, AskService, AskTimings, GrpcAskBackend};
use fleetd::ask_cli::{self, EXIT_FAILED, EXIT_PENDING, SpecSource};
use fleetd::ask_mcp::{AskTransport, SocketTransport, serve};
use fleetd::fetch::{Dialer, Resolver, tls_config_with_roots};
use fleetd::fetch_service::FeedBook;
use fleetd::job_services_with;
use fleetd::jobsock::{
    AGENT_SLICE, JobSocket, Limits, Peer, PeerId, PerJob, ServiceName, Services, socket_path,
};
use fleetd::poller::{Token, channel};
use rustls::RootCertStore;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Request, Response, Status, Streaming};

const JOB: &str = "job1";
const WIDE: Duration = Duration::from_secs(20);
const ANSWERED: i32 = 3;
const OPEN: i32 = 1;

struct Upstream {
    submits: Mutex<Vec<SubmitAskRequest>>,
    polls: AtomicUsize,
    failures: Mutex<Vec<Status>>,
    answer: watch::Sender<Option<PollAskReply>>,
}

struct Fake(Arc<Upstream>);

#[tonic::async_trait]
impl FleetAskWorker for Fake {
    async fn submit_ask(
        &self,
        request: Request<SubmitAskRequest>,
    ) -> Result<Response<SubmitAskReply>, Status> {
        let request = request.into_inner();
        self.0.submits.lock().unwrap().push(request);
        let failure = self.0.failures.lock().unwrap().pop();
        if let Some(status) = failure {
            return Err(status);
        }
        Ok(Response::new(SubmitAskReply {
            ask_id: "ask-1".into(),
            version: 1,
            expires_at_unix: 0,
        }))
    }

    async fn put_ask_image(
        &self,
        _request: Request<Streaming<PutAskImageChunk>>,
    ) -> Result<Response<PutAskImageReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn poll_ask(
        &self,
        _request: Request<PollAskRequest>,
    ) -> Result<Response<PollAskReply>, Status> {
        self.0.polls.fetch_add(1, Ordering::SeqCst);
        let mut rx = self.0.answer.subscribe();
        let reply = match timeout(Duration::from_millis(100), rx.wait_for(Option::is_some)).await {
            Ok(Ok(value)) => {
                let reply = (*value).clone();
                drop(value);
                reply
            }
            _ => None,
        };
        Ok(Response::new(reply.unwrap_or(PollAskReply {
            state: OPEN,
            version: 1,
            outcome_json: None,
        })))
    }
}

struct Agent;

impl Peer for Agent {
    fn identity(&self, _: &UnixStream) -> io::Result<PeerId> {
        Ok(PeerId {
            pid: 7,
            cgroup: format!("0::/{AGENT_SLICE}/fleet-agent@{JOB}.service\n"),
        })
    }
}

struct Rig {
    _dir: TempDir,
    _socket: JobSocket,
    upstream: Arc<Upstream>,
    gates: AskGates,
    path: PathBuf,
}

fn pick(key: &str) -> PollAskReply {
    PollAskReply {
        state: ANSWERED,
        version: 1,
        outcome_json: Some(json!({"outcome": "pick", "key": key}).to_string()),
    }
}

fn rig(timings: AskTimings) -> Rig {
    let (answer, _) = watch::channel(None);
    let upstream = Arc::new(Upstream {
        submits: Mutex::default(),
        polls: AtomicUsize::new(0),
        failures: Mutex::default(),
        answer,
    });
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr: SocketAddr = incoming.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(FleetAskWorkerServer::new(Fake(Arc::clone(&upstream))))
            .serve_with_incoming(incoming),
    );
    let channel = channel(&format!("http://{addr}")).unwrap();
    let token = Token::new("ask-token-0123456789abcdef");
    let backend = GrpcAskBackend::new(channel, &token).unwrap();
    let gates = AskGates::new();
    let service = AskService::new(
        Arc::new(backend),
        AskIdentity {
            job_id: JOB.to_owned(),
            attempt: 1,
            box_name: "alpha".to_owned(),
        },
        gates.gate(JOB),
        Redactor::default(),
    )
    .with_timings(timings);
    let registry = PerJob::new();
    registry.register(JOB, Arc::new(service)).unwrap();
    let mut services = Services::new();
    services.insert(ServiceName::Ask, Arc::new(registry));
    let dir = TempDir::new().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let path = socket_path(&root, JOB).unwrap();
    let parent = path.parent().unwrap();
    std::fs::create_dir_all(parent).unwrap();
    std::fs::set_permissions(parent, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let socket = JobSocket::bind(&path, JOB, services, Arc::new(Agent), Limits::default()).unwrap();
    Rig {
        _dir: dir,
        _socket: socket,
        upstream,
        gates,
        path,
    }
}

fn timings(slice_ms: u64) -> AskTimings {
    AskTimings {
        wait_slice: Duration::from_millis(slice_ms),
        retry_backoff: Duration::from_millis(10),
        poll_grace: Duration::from_millis(500),
    }
}

struct Client {
    writer: DuplexStream,
    reader: BufReader<DuplexStream>,
    _server: JoinHandle<io::Result<()>>,
    next: u64,
}

impl Client {
    fn start(path: PathBuf) -> Self {
        let (client_out, server_in) = tokio::io::duplex(1 << 20);
        let (server_out, client_in) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let transport = SocketTransport::new(path);
            serve(
                BufReader::new(server_in),
                server_out,
                &transport,
                Duration::from_secs(30),
            )
            .await
        });
        Self {
            writer: client_out,
            reader: BufReader::new(client_in),
            _server: server,
            next: 0,
        }
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let mut text = String::new();
            let read = timeout(WIDE, self.reader.read_line(&mut text))
                .await
                .unwrap();
            assert!(read.unwrap() > 0, "server closed");
            let value: Value = serde_json::from_str(&text).unwrap();
            if value.get("id") == Some(&json!(id)) {
                return value;
            }
        }
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> (bool, String) {
        let reply = self
            .rpc("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        let result = reply.get("result").unwrap();
        (
            result.get("isError").and_then(Value::as_bool).unwrap(),
            result
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .unwrap()
                .to_owned(),
        )
    }
}

fn decision() -> Value {
    json!({
        "question": "Which database?",
        "options": [
            {"key": "pg", "label": "Postgres"},
            {"key": "lite", "label": "SQLite"}
        ]
    })
}

fn submitted(rig: &Rig) -> Vec<SubmitAskRequest> {
    rig.upstream
        .submits
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

#[tokio::test]
async fn a_decision_goes_out_and_the_answer_comes_back_once() {
    let rig = rig(timings(5_000));
    let mut client = Client::start(rig.path.clone());
    let init = client
        .rpc("initialize", json!({"protocolVersion": "2025-03-26"}))
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "fleet-ask");
    let listed = client.rpc("tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names, ["ask_decision", "submit_plan", "ask_wait"]);
    let answer = rig.upstream.answer.clone();
    let gates = rig.gates.clone();
    let answering = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(gates.get(JOB).unwrap().is_open());
        answer.send_replace(Some(pick("lite")));
    });
    let (error, text) = client.tool("ask_decision", decision()).await;
    answering.await.unwrap();
    assert!(!error, "{text}");
    assert!(text.contains("SQLite"), "{text}");
    let sent = submitted(&rig);
    assert_eq!(sent.len(), 1);
    let first = sent.first().unwrap();
    assert_eq!(first.job_id, JOB);
    assert_eq!(first.attempt, 1);
    assert_eq!(first.r#box, "alpha");
    assert!(first.spec_json.contains("\"kind\":\"decision\""));
    assert!(!rig.gates.get(JOB).unwrap().is_open());
    let (error, _) = client.tool("ask_wait", json!({"ask_id": "ask-1"})).await;
    assert!(error, "a delivered outcome is never returned twice");
}

#[tokio::test]
async fn a_slow_answer_returns_pending_then_the_outcome() {
    let rig = rig(timings(150));
    let mut client = Client::start(rig.path.clone());
    let (error, text) = client.tool("ask_decision", decision()).await;
    assert!(!error);
    assert!(text.starts_with("pending"), "{text}");
    assert!(text.contains("ask-1"));
    assert!(rig.gates.get(JOB).unwrap().is_open());
    rig.upstream.answer.send_replace(Some(pick("pg")));
    let (error, text) = client.tool("ask_wait", json!({"ask_id": "ask-1"})).await;
    assert!(!error, "{text}");
    assert!(text.contains("Postgres"), "{text}");
    assert!(!rig.gates.get(JOB).unwrap().is_open());
}

#[tokio::test]
async fn a_reroll_submits_the_next_version_under_the_same_ask() {
    let rig = rig(timings(5_000));
    let mut client = Client::start(rig.path.clone());
    rig.upstream.answer.send_replace(Some(PollAskReply {
        state: ANSWERED,
        version: 1,
        outcome_json: Some(json!({"outcome": "reroll", "feedback": "cheaper"}).to_string()),
    }));
    let (error, text) = client.tool("ask_decision", decision()).await;
    assert!(!error);
    assert!(text.contains("ask-1") && text.contains("cheaper"), "{text}");
    rig.upstream.answer.send_replace(Some(pick("lite")));
    let mut again = decision();
    again["ask_id"] = json!("ask-1");
    let (error, text) = client.tool("ask_decision", again).await;
    assert!(!error, "{text}");
    let sent = submitted(&rig);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent.get(1).unwrap().ask_id.as_deref(), Some("ask-1"));
}

#[tokio::test]
async fn refusals_carry_a_fixed_text_and_never_the_server_message() {
    let rig = rig(timings(500));
    let mut client = Client::start(rig.path.clone());
    let mut one_option = decision();
    one_option["options"] = json!([{"key": "pg", "label": "Postgres"}]);
    let (error, text) = client.tool("ask_decision", one_option).await;
    assert!(error);
    assert!(text.starts_with("The ask was refused"), "{text}");
    assert_eq!(submitted(&rig).len(), 0);
    let (error, _) = client
        .tool("ask_decision", json!({"question": "q", "ask_id": "../x"}))
        .await;
    assert!(error);
    let (error, text) = client.tool("ask_wait", json!({"ask_id": "nope"})).await;
    assert!(error);
    assert!(text.contains("not open"), "{text}");
    rig.upstream
        .failures
        .lock()
        .unwrap()
        .push(Status::resource_exhausted("secret-server-detail"));
    let (error, text) = client.tool("ask_decision", decision()).await;
    assert!(error);
    assert!(text.contains("Too many asks"), "{text}");
    assert!(!text.contains("secret-server-detail"));
}

#[tokio::test]
async fn an_unavailable_server_is_retried_then_reported_in_fixed_words() {
    let rig = rig(timings(500));
    let mut client = Client::start(rig.path.clone());
    {
        let mut failures = rig.upstream.failures.lock().unwrap();
        for _ in 0..3 {
            failures.push(Status::unavailable("secret-server-detail"));
        }
    }
    let (error, text) = client.tool("ask_decision", decision()).await;
    assert!(error);
    assert!(text.contains("not available"), "{text}");
    assert!(!text.contains("secret-server-detail"));
    assert_eq!(submitted(&rig).len(), 3);
    assert!(!rig.gates.get(JOB).unwrap().is_open());
}

#[derive(Clone)]
struct NoNet;

impl Resolver for NoNet {
    fn resolve(&self, _host: &str) -> impl Future<Output = io::Result<Vec<IpAddr>>> + Send {
        std::future::ready(Err(io::Error::other("no network")))
    }
}

impl Dialer for NoNet {
    fn dial(&self, _addr: SocketAddr) -> impl Future<Output = io::Result<TcpStream>> + Send {
        std::future::ready(Err(io::Error::other("no network")))
    }
}

#[test]
fn the_ask_service_is_offered_only_when_the_box_enables_asks() {
    let feeds = Arc::new(FeedBook::default());
    for (toml, offered) in [("", false), ("ask_enabled = true\n", true)] {
        let config = Config::resolve(Some(toml), &|_| None).unwrap();
        let wired = job_services_with(
            &config,
            &feeds,
            NoNet,
            NoNet,
            tls_config_with_roots(RootCertStore::empty()),
        );
        assert_eq!(
            wired.services.contains_key(&ServiceName::Ask),
            offered,
            "{toml:?}"
        );
    }
}

fn frame(value: &Value) -> Vec<u8> {
    value.to_string().into_bytes()
}

fn reply_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

#[tokio::test]
async fn an_abandoned_wait_does_not_consume_the_outcome() {
    let rig = rig(timings(5_000));
    let transport = SocketTransport::new(rig.path.clone());
    let submit = json!({"op": "submit", "ask_id": null, "spec": {
        "kind": "decision", "key": "k", "question": "Which?",
        "options": [{"key": "pg", "label": "Postgres"}, {"key": "lite", "label": "SQLite"}]
    }});
    let opened = reply_of(&transport.call(frame(&submit)).await.unwrap());
    assert_eq!(opened["status"], "ok");
    let wait = json!({"op": "wait", "ask_id": "ask-1", "wait_s": 30});
    let first = {
        let transport = SocketTransport::new(rig.path.clone());
        let wait = frame(&wait);
        tokio::spawn(async move { transport.call(wait).await })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    first.abort();
    let _ = first.await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let second = {
        let transport = SocketTransport::new(rig.path.clone());
        let wait = frame(&wait);
        tokio::spawn(async move { transport.call(wait).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    rig.upstream.answer.send_replace(Some(pick("lite")));
    let done = reply_of(&timeout(WIDE, second).await.unwrap().unwrap().unwrap());
    assert_eq!(done["status"], "done", "{done}");
}

#[tokio::test]
async fn an_unreadable_outcome_is_not_reported_as_already_answered() {
    let rig = rig(timings(5_000));
    let transport = SocketTransport::new(rig.path.clone());
    let submit = json!({"op": "submit", "ask_id": null, "spec": {
        "kind": "decision", "key": "k", "question": "Which?",
        "options": [{"key": "pg", "label": "Postgres"}, {"key": "lite", "label": "SQLite"}]
    }});
    transport.call(frame(&submit)).await.unwrap();
    rig.upstream.answer.send_replace(Some(PollAskReply {
        state: ANSWERED,
        version: 1,
        outcome_json: Some("junk".to_owned()),
    }));
    let wait = frame(&json!({"op": "wait", "ask_id": "ask-1", "wait_s": 5}));
    let first = reply_of(&transport.call(wait.clone()).await.unwrap());
    let second = reply_of(&transport.call(wait).await.unwrap());
    assert_eq!(first["code"], "unavailable", "{first}");
    assert_eq!(second["code"], "unavailable", "{second}");
}

struct Shell {
    out: Vec<u8>,
    err: Vec<u8>,
}

impl Shell {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            err: Vec::new(),
        }
    }

    fn stdout(&self) -> Value {
        serde_json::from_slice(&self.out).unwrap()
    }

    fn stderr(&self) -> String {
        String::from_utf8(self.err.clone()).unwrap()
    }
}

async fn shell_submit(socket: Option<PathBuf>, spec: &Value) -> (u8, Shell) {
    let mut shell = Shell::new();
    let mut stdin = io::Cursor::new(spec.to_string().into_bytes());
    let code = ask_cli::submit(
        socket,
        AskKind::Decision,
        &SpecSource::Stdin,
        &mut stdin,
        &mut shell.out,
        &mut shell.err,
    )
    .await;
    (code, shell)
}

async fn shell_wait(socket: Option<PathBuf>, ask_id: &str, timeout_s: u32) -> (u8, Shell) {
    let mut shell = Shell::new();
    let code = ask_cli::wait(socket, ask_id, timeout_s, &mut shell.out, &mut shell.err).await;
    (code, shell)
}

#[tokio::test]
async fn the_shell_submits_a_decision_then_waits_for_the_answer() {
    let rig = rig(timings(5_000));
    let (code, shell) = shell_submit(Some(rig.path.clone()), &decision()).await;
    assert_eq!(code, 0, "{}", shell.stderr());
    assert_eq!(shell.stdout()["ask_id"], "ask-1");
    assert_eq!(submitted(&rig).len(), 1);
    rig.upstream.answer.send_replace(Some(pick("lite")));
    let (code, shell) = shell_wait(Some(rig.path.clone()), "ask-1", 25).await;
    assert_eq!(code, 0, "{}", shell.stderr());
    let reply = shell.stdout();
    assert_eq!(reply["status"], "done");
    assert_eq!(reply["outcome"], "pick");
    assert!(reply["text"].as_str().unwrap().contains("SQLite"));
}

#[tokio::test]
async fn the_shell_without_a_job_socket_gets_a_fixed_error() {
    let (code, shell) = shell_submit(None, &decision()).await;
    assert_eq!(code, EXIT_FAILED);
    assert_eq!(shell.out.len(), 0);
    assert_eq!(shell.stderr(), "fleetd ask: no job socket\n");
    let (code, shell) = shell_wait(None, "ask-1", 1).await;
    assert_eq!(code, EXIT_FAILED);
    assert_eq!(shell.stderr(), "fleetd ask: no job socket\n");
}

#[tokio::test]
async fn the_shell_refuses_an_invalid_spec_before_sending() {
    let rig = rig(timings(500));
    let mut one_option = decision();
    one_option["options"] = json!([{"key": "pg", "label": "secret-label"}]);
    let (code, shell) = shell_submit(Some(rig.path.clone()), &one_option).await;
    assert_eq!(code, EXIT_FAILED);
    assert_eq!(shell.out.len(), 0);
    assert!(
        shell.stderr().contains("the spec was refused"),
        "{}",
        shell.stderr()
    );
    assert!(!shell.stderr().contains("secret-label"));
    assert_eq!(submitted(&rig).len(), 0);
}

#[tokio::test]
async fn the_shell_exits_75_while_the_ask_is_pending() {
    let rig = rig(timings(150));
    let (code, _) = shell_submit(Some(rig.path.clone()), &decision()).await;
    assert_eq!(code, 0);
    let (code, shell) = shell_wait(Some(rig.path.clone()), "ask-1", 1).await;
    assert_eq!(code, EXIT_PENDING);
    assert_eq!(shell.stdout()["status"], "pending");
}
