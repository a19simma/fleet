//! Runs `fleet auth login` and `fleet auth logout` against an in-process `FleetCliLogin` stub, a
//! fake browser and in-memory token stores. The loopback listener is driven over a real socket
//! the way a browser would drive it.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code asserts by panicking"
)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clap::Parser;
use fleet_cli::login::{
    BAD_ORIGIN, Browser, CALLBACK_REFUSED, DENIED, EXPIRED, LOOPBACK_TIMEOUT, LoginSeams,
    NO_BROWSER, NOT_STORED,
};
use fleet_cli::token_store::{MemoryMode, MemoryStore, StoreSet};
use fleet_cli::{Cli, CliError, run_with_seams};
use fleet_proto::v1::fleet_cli_login_server::{FleetCliLogin, FleetCliLoginServer};
use fleet_proto::v1::{
    CliLoginFlow, CliPollStatus, ExchangeCliLoginReply, ExchangeCliLoginRequest, PollCliLoginReply,
    PollCliLoginRequest, RevokeOwnCliTokenReply, RevokeOwnCliTokenRequest, StartCliLoginReply,
    StartCliLoginRequest,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

const TOKEN: &str = "cli-token-0123456789abcdef0123456789";
const OTHER: &str = "env-token-0123456789abcdef0123456789";
const MARKER: &str = "zqxmark";
const HANDLE: &str = "0123456789abcdef0123456789abcdef";
const ORIGIN: &str = "https://fleet.example";
const SECOND: Duration = Duration::from_millis(20);

struct State {
    starts: Vec<StartCliLoginRequest>,
    exchanges: Vec<ExchangeCliLoginRequest>,
    polls: Vec<(String, Instant)>,
    revokes: Vec<Option<String>>,
    start: Vec<Result<StartCliLoginReply, Status>>,
    poll: VecDeque<Result<PollCliLoginReply, Status>>,
    exchange: Result<ExchangeCliLoginReply, Status>,
    revoke: Result<(), Status>,
}

#[derive(Clone)]
struct Stub(Arc<Mutex<State>>);

fn loopback_reply() -> StartCliLoginReply {
    StartCliLoginReply {
        handle: HANDLE.into(),
        expires_in_secs: 600,
        web_origin: ORIGIN.into(),
        ..StartCliLoginReply::default()
    }
}

fn device_reply() -> StartCliLoginReply {
    StartCliLoginReply {
        sign_in_code: "BCDF-GHJK".into(),
        poll_secret: "poll-secret-0123456789".into(),
        interval_secs: 1,
        expires_in_secs: 600,
        web_origin: ORIGIN.into(),
        ..StartCliLoginReply::default()
    }
}

fn approved() -> PollCliLoginReply {
    PollCliLoginReply {
        status: CliPollStatus::Approved.into(),
        token: TOKEN.into(),
        token_id: 9,
        expires_at_ms: 1_800_000_000_000,
        ..PollCliLoginReply::default()
    }
}

fn poll_status(status: CliPollStatus) -> PollCliLoginReply {
    PollCliLoginReply {
        status: status.into(),
        ..PollCliLoginReply::default()
    }
}

impl Stub {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            starts: Vec::new(),
            exchanges: Vec::new(),
            polls: Vec::new(),
            revokes: Vec::new(),
            start: vec![Ok(loopback_reply())],
            poll: VecDeque::new(),
            exchange: Ok(ExchangeCliLoginReply {
                token: TOKEN.into(),
                token_id: 9,
                expires_at_ms: 1_800_000_000_000,
            }),
            revoke: Ok(()),
        })))
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    fn starts(&self) -> Vec<StartCliLoginRequest> {
        self.with(|s| s.starts.clone())
    }
}

#[tonic::async_trait]
impl FleetCliLogin for Stub {
    async fn start_cli_login(
        &self,
        request: Request<StartCliLoginRequest>,
    ) -> Result<Response<StartCliLoginReply>, Status> {
        self.with(|s| {
            s.starts.push(request.into_inner());
            let reply = if s.start.len() > 1 {
                s.start.remove(0)
            } else {
                s.start[0].clone()
            };
            reply.map(Response::new)
        })
    }

    async fn poll_cli_login(
        &self,
        request: Request<PollCliLoginRequest>,
    ) -> Result<Response<PollCliLoginReply>, Status> {
        self.with(|s| {
            s.polls
                .push((request.into_inner().poll_secret, Instant::now()));
            s.poll
                .pop_front()
                .unwrap_or_else(|| Ok(poll_status(CliPollStatus::Pending)))
                .map(Response::new)
        })
    }

    async fn exchange_cli_login(
        &self,
        request: Request<ExchangeCliLoginRequest>,
    ) -> Result<Response<ExchangeCliLoginReply>, Status> {
        self.with(|s| {
            s.exchanges.push(request.into_inner());
            s.exchange.clone().map(Response::new)
        })
    }

    async fn revoke_own_cli_token(
        &self,
        request: Request<RevokeOwnCliTokenRequest>,
    ) -> Result<Response<RevokeOwnCliTokenReply>, Status> {
        self.with(|s| {
            let header = request
                .metadata()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            s.revokes.push(header);
            s.revoke
                .clone()
                .map(|()| Response::new(RevokeOwnCliTokenReply {}))
        })
    }
}

async fn serve(stub: &Stub) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetCliLoginServer::new(stub.clone()))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    url
}

struct FakeBrowser {
    works: bool,
    opened: Mutex<Vec<String>>,
}

impl FakeBrowser {
    fn new(works: bool) -> Arc<Self> {
        Arc::new(Self {
            works,
            opened: Mutex::new(Vec::new()),
        })
    }

    fn urls(&self) -> Vec<String> {
        self.opened.lock().unwrap().clone()
    }

    async fn first_url(&self) -> String {
        for _ in 0..500 {
            if let Some(url) = self.urls().first() {
                return url.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the browser was never opened");
    }
}

impl Browser for FakeBrowser {
    fn open(&self, url: &str) -> bool {
        self.opened.lock().unwrap().push(url.to_owned());
        self.works
    }
}

struct Stores {
    set: StoreSet,
    keychain: Arc<MemoryStore>,
    file: Arc<MemoryStore>,
}

fn stores(keychain: MemoryStore, file: MemoryStore) -> Stores {
    let (keychain, file) = (Arc::new(keychain), Arc::new(file));
    Stores {
        set: StoreSet::new(keychain.clone(), file.clone()),
        keychain,
        file,
    }
}

fn empty() -> Stores {
    stores(
        MemoryStore::new(MemoryMode::Works),
        MemoryStore::new(MemoryMode::Works),
    )
}

async fn run(
    url: &str,
    args: &[&str],
    env: &[(&str, &str)],
    stores: &Stores,
    browser: &Arc<FakeBrowser>,
) -> (Result<(), CliError>, String) {
    let mut full = vec!["fleet", "--server", url, "auth"];
    full.extend_from_slice(args);
    let parsed = Cli::try_parse_from(full).unwrap();
    let mut env: HashMap<String, String> = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    env.entry("DISPLAY".to_owned())
        .or_insert_with(|| ":0".to_owned());
    let seams = LoginSeams::new(browser.clone(), SECOND);
    let mut out = Vec::new();
    let result = run_with_seams(
        parsed,
        move |var| env.get(var).cloned(),
        &stores.set,
        &seams,
        &mut out,
    )
    .await;
    (result, String::from_utf8_lossy(&out).into_owned())
}

async fn http(port: u16, request: String) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply).await;
    reply
}

fn get(path: &str, host: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")
}

async fn callback(port: u16, query: &str) -> String {
    http(
        port,
        get(&format!("/callback{query}"), &format!("127.0.0.1:{port}")),
    )
    .await
}

async fn user_approves(stub: &Stub, browser: &FakeBrowser) -> (u16, String) {
    browser.first_url().await;
    let start = stub.starts().remove(0);
    let port = u16::try_from(start.port).unwrap();
    (port, start.state)
}

#[tokio::test]
async fn a_loopback_sign_in_exchanges_the_code_with_the_pkce_verifier_and_stores_the_token() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let user = async {
        let (port, state) = user_approves(&stub, &browser).await;
        callback(port, &format!("?code=authcode123&state={state}")).await
    };
    let ((result, out), page) = tokio::join!(run(&url, &["login"], &[], &set, &browser), user);
    result.unwrap();
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(
        page.to_ascii_lowercase()
            .contains("cache-control: no-store")
    );
    assert!(
        page.to_ascii_lowercase()
            .contains("referrer-policy: no-referrer")
    );
    assert_eq!(
        browser.urls(),
        vec![format!("{ORIGIN}/cli/confirm/{HANDLE}")]
    );
    let start = stub.starts().remove(0);
    assert_eq!(start.flow, CliLoginFlow::Loopback as i32);
    assert!((1024..=65_535).contains(&start.port));
    assert_ne!(start.label, "");
    assert_eq!(start.state.len(), 22);
    let exchange = stub.with(|s| s.exchanges.clone());
    assert_eq!(exchange.len(), 1);
    assert_eq!(exchange[0].auth_code, "authcode123");
    assert_eq!(exchange[0].code_verifier.len(), 43);
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(exchange[0].code_verifier.as_bytes())),
        start.code_challenge
    );
    assert_eq!(set.keychain.held().as_deref(), Some(TOKEN));
    assert_eq!(set.file.held(), None);
    assert!(out.contains("keychain"), "{out}");
    assert!(out.contains("2027-01-15 08:00 UTC"), "{out}");
    assert!(!out.contains(TOKEN));
}

#[tokio::test]
async fn the_listener_drops_a_bad_state_path_and_host_and_reflects_nothing() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let user = async {
        let (port, state) = user_approves(&stub, &browser).await;
        let host = format!("127.0.0.1:{port}");
        let bad_state = callback(port, &format!("?code=authcode123&state={MARKER}")).await;
        let no_state = callback(port, "?code=authcode123").await;
        let bad_path = http(
            port,
            get(&format!("/other?code=authcode123&state={state}"), &host),
        )
        .await;
        let bad_host = http(
            port,
            get(
                &format!("/callback?code=authcode123&state={state}"),
                "evil.example",
            ),
        )
        .await;
        let wrong_method = http(
            port,
            format!(
                "POST /callback?code=authcode123&state={state} HTTP/1.1\r\nHost: {host}\r\n\r\n"
            ),
        )
        .await;
        let extra = callback(port, &format!("?code=authcode123&state={state}&{MARKER}=1")).await;
        let good = callback(port, &format!("?code=authcode123&state={state}")).await;
        (
            vec![bad_state, no_state, bad_path, bad_host, wrong_method, extra],
            good,
        )
    };
    let ((result, _), (rejected, good)) =
        tokio::join!(run(&url, &["login"], &[], &set, &browser), user);
    result.unwrap();
    for page in &rejected {
        assert!(
            page.starts_with("HTTP/1.1 404") || page.starts_with("HTTP/1.1 400"),
            "{page}"
        );
        assert!(!page.contains(MARKER));
        assert!(!page.contains("authcode123"));
    }
    assert!(good.starts_with("HTTP/1.1 200"), "{good}");
    assert_eq!(stub.with(|s| s.exchanges.len()), 1);
}

#[tokio::test]
async fn sixteen_bad_requests_abort_the_sign_in() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let user = async {
        let (port, _) = user_approves(&stub, &browser).await;
        for _ in 0..16 {
            callback(port, "?code=authcode123&state=wrong").await;
        }
    };
    let ((result, _), ()) = tokio::join!(run(&url, &["login"], &[], &set, &browser), user);
    assert_eq!(result.unwrap_err().to_string(), CALLBACK_REFUSED);
    assert_eq!(stub.with(|s| s.exchanges.len()), 0);
    assert_eq!(set.keychain.held(), None);
}

#[tokio::test]
async fn a_loopback_sign_in_that_nobody_approves_times_out_with_the_device_hint() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(StartCliLoginReply {
            expires_in_secs: 2,
            ..loopback_reply()
        })];
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let (result, out) = run(&url, &["login", "--loopback"], &[], &set, &browser).await;
    let err = result.unwrap_err();
    assert_eq!(err.to_string(), LOOPBACK_TIMEOUT);
    assert!(err.to_string().contains("fleet auth login --device"));
    assert_eq!(err.exit_code(), 1);
    assert_eq!(stub.with(|s| s.exchanges.len()), 0);
    assert!(!out.contains(TOKEN));
}

#[tokio::test]
async fn forced_loopback_without_a_browser_fails_with_fixed_text() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(false);
    let set = empty();
    let (result, _) = run(&url, &["login", "--loopback"], &[], &set, &browser).await;
    assert_eq!(result.unwrap_err().to_string(), NO_BROWSER);
    assert_eq!(stub.with(|s| s.exchanges.len()), 0);
    assert_eq!(stub.with(|s| s.polls.len()), 0);
}

#[tokio::test]
async fn automatic_loopback_without_a_browser_falls_back_to_the_device_sign_in() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(loopback_reply()), Ok(device_reply())];
        s.poll = VecDeque::from([Ok(approved())]);
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(false);
    let set = empty();
    let (result, out) = run(&url, &["login"], &[], &set, &browser).await;
    result.unwrap();
    let flows: Vec<i32> = stub.starts().iter().map(|s| s.flow).collect();
    assert_eq!(
        flows,
        vec![CliLoginFlow::Loopback as i32, CliLoginFlow::Device as i32]
    );
    assert!(out.contains("BCDF-GHJK"), "{out}");
    assert_eq!(set.keychain.held().as_deref(), Some(TOKEN));
}

#[tokio::test]
async fn a_device_sign_in_prints_the_code_polls_and_honours_slow_down() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(device_reply())];
        s.poll = VecDeque::from([
            Ok(poll_status(CliPollStatus::Pending)),
            Ok(PollCliLoginReply {
                status: CliPollStatus::SlowDown.into(),
                interval_secs: 4,
                ..PollCliLoginReply::default()
            }),
            Ok(approved()),
        ]);
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let (result, out) = run(&url, &["login", "--device"], &[], &set, &browser).await;
    result.unwrap();
    assert!(out.contains(&format!("{ORIGIN}/cli")), "{out}");
    assert!(!out.contains("confirm"), "{out}");
    assert!(out.contains("BCDF-GHJK"), "{out}");
    assert!(!out.contains("poll-secret"), "{out}");
    assert!(!out.contains(TOKEN));
    assert_eq!(browser.urls().len(), 0);
    let polls = stub.with(|s| s.polls.clone());
    assert_eq!(polls.len(), 3);
    assert!(
        polls
            .iter()
            .all(|(secret, _)| secret == "poll-secret-0123456789")
    );
    assert!(polls[2].1.duration_since(polls[1].1) >= SECOND * 4);
    assert_eq!(set.keychain.held().as_deref(), Some(TOKEN));
}

#[tokio::test]
async fn ssh_selects_the_device_sign_in_without_opening_a_browser() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(device_reply())];
        s.poll = VecDeque::from([Ok(approved())]);
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let (result, _) = run(
        &url,
        &["login"],
        &[("SSH_TTY", "/dev/pts/1")],
        &set,
        &browser,
    )
    .await;
    result.unwrap();
    assert_eq!(stub.starts()[0].flow, CliLoginFlow::Device as i32);
    assert_eq!(browser.urls().len(), 0);
}

#[tokio::test]
async fn a_denied_or_expired_device_sign_in_stores_nothing_and_echoes_nothing() {
    let cases = [
        (Ok(poll_status(CliPollStatus::Denied)), DENIED),
        (Err(Status::invalid_argument(MARKER)), EXPIRED),
    ];
    for (answer, text) in cases {
        let stub = Stub::new();
        stub.with(|s| {
            s.start = vec![Ok(device_reply())];
            s.poll = VecDeque::from([answer]);
        });
        let url = serve(&stub).await;
        let browser = FakeBrowser::new(true);
        let set = empty();
        let (result, out) = run(&url, &["login", "--device"], &[], &set, &browser).await;
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), text);
        assert!(!err.to_string().contains(MARKER));
        assert!(!out.contains(MARKER));
        assert_eq!(set.keychain.held(), None);
        assert_eq!(set.file.held(), None);
    }
}

#[tokio::test]
async fn an_unsafe_web_origin_or_handle_is_refused_before_any_browser_opens() {
    let origins = [
        "http://evil.example",
        "https://user@fleet.example",
        "https://fleet.example/\u{7}x",
        "ftp://fleet.example",
        "javascript:alert(1)",
        "",
        "https://",
    ];
    for origin in origins {
        let stub = Stub::new();
        stub.with(|s| {
            s.start = vec![Ok(StartCliLoginReply {
                web_origin: origin.into(),
                ..loopback_reply()
            })];
        });
        let url = serve(&stub).await;
        let browser = FakeBrowser::new(true);
        let set = empty();
        let (result, _) = run(&url, &["login", "--loopback"], &[], &set, &browser).await;
        assert_eq!(result.unwrap_err().to_string(), BAD_ORIGIN, "{origin:?}");
        assert_eq!(browser.urls().len(), 0, "{origin:?}");
    }
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(StartCliLoginReply {
            handle: "../not-hex".into(),
            ..loopback_reply()
        })];
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let (result, _) = run(&url, &["login", "--loopback"], &[], &empty(), &browser).await;
    assert_eq!(result.unwrap_err().to_string(), BAD_ORIGIN);
    assert_eq!(browser.urls().len(), 0);
}

#[tokio::test]
async fn a_loopback_web_origin_over_plain_http_is_accepted() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(StartCliLoginReply {
            web_origin: "http://127.0.0.1:8080/".into(),
            ..loopback_reply()
        })];
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let user = async {
        let (port, state) = user_approves(&stub, &browser).await;
        callback(port, &format!("?code=authcode123&state={state}")).await
    };
    let ((result, _), _) = tokio::join!(run(&url, &["login"], &[], &set, &browser), user);
    result.unwrap();
    assert_eq!(
        browser.urls(),
        vec![format!("http://127.0.0.1:8080/cli/confirm/{HANDLE}")]
    );
}

#[tokio::test]
async fn a_server_refusal_never_reaches_the_terminal() {
    for status in [
        Status::resource_exhausted(MARKER),
        Status::unavailable(MARKER),
        Status::invalid_argument(MARKER),
        Status::internal(MARKER),
    ] {
        let stub = Stub::new();
        stub.with(|s| s.start = vec![Err(status)]);
        let url = serve(&stub).await;
        let browser = FakeBrowser::new(true);
        let (result, out) = run(&url, &["login"], &[], &empty(), &browser).await;
        let err = result.unwrap_err();
        assert!(!err.to_string().contains(MARKER), "{err}");
        assert!(!out.contains(MARKER));
        assert_eq!(err.exit_code(), 1);
    }
}

#[tokio::test]
async fn a_down_keychain_sends_the_token_to_the_file_and_says_so() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(device_reply())];
        s.poll = VecDeque::from([Ok(approved())]);
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = stores(
        MemoryStore::new(MemoryMode::Down),
        MemoryStore::new(MemoryMode::Works),
    );
    let (result, out) = run(&url, &["login", "--device"], &[], &set, &browser).await;
    result.unwrap();
    assert_eq!(set.file.held().as_deref(), Some(TOKEN));
    assert!(out.contains("file"), "{out}");
    assert!(!out.contains(TOKEN));
}

#[tokio::test]
async fn no_keychain_writes_the_file_and_never_touches_the_keychain() {
    for (args, env) in [
        (vec!["login", "--device", "--no-keychain"], vec![]),
        (vec!["login", "--device"], vec![("FLEET_NO_KEYCHAIN", "1")]),
    ] {
        let stub = Stub::new();
        stub.with(|s| {
            s.start = vec![Ok(device_reply())];
            s.poll = VecDeque::from([Ok(approved())]);
        });
        let url = serve(&stub).await;
        let browser = FakeBrowser::new(true);
        let set = stores(
            MemoryStore::holding(OTHER),
            MemoryStore::new(MemoryMode::Works),
        );
        let (result, out) = run(&url, &args, &env, &set, &browser).await;
        result.unwrap();
        assert_eq!(set.file.held().as_deref(), Some(TOKEN));
        assert_eq!(set.keychain.held().as_deref(), Some(OTHER));
        assert_eq!(
            stub.with(|s| s.revokes.clone()),
            Vec::<Option<String>>::new()
        );
        assert!(out.contains("token_source\tfile"), "{out}");
        assert!(
            out.contains("a keychain token from an earlier login may still exist"),
            "{out}"
        );
    }
}

#[tokio::test]
async fn logout_under_the_opt_out_ignores_an_unreachable_keychain() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let set = stores(
        MemoryStore::new(MemoryMode::Down),
        MemoryStore::holding(TOKEN),
    );
    let browser = FakeBrowser::new(true);
    let (result, out) = run(
        &url,
        &["logout"],
        &[("FLEET_NO_KEYCHAIN", "yes")],
        &set,
        &browser,
    )
    .await;
    result.unwrap();
    assert_eq!(set.file.held(), None);
    assert_eq!(
        stub.with(|s| s.revokes.clone()),
        vec![Some(format!("Bearer {TOKEN}"))]
    );
    assert!(!out.contains("could not remove"), "{out}");
}

#[tokio::test]
async fn a_token_that_cannot_be_stored_anywhere_is_reported_without_the_token() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(device_reply())];
        s.poll = VecDeque::from([Ok(approved())]);
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = stores(
        MemoryStore::new(MemoryMode::Down),
        MemoryStore::new(MemoryMode::Down),
    );
    let (result, out) = run(&url, &["login", "--device"], &[], &set, &browser).await;
    let err = result.unwrap_err();
    assert_eq!(err.to_string(), NOT_STORED);
    assert!(!out.contains(TOKEN));
}

#[tokio::test]
async fn logout_revokes_the_stored_token_deletes_both_copies_and_leaves_the_env_alone() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let set = stores(MemoryStore::holding(TOKEN), MemoryStore::holding(TOKEN));
    let browser = FakeBrowser::new(true);
    let (result, out) = run(
        &url,
        &["logout"],
        &[("FLEET_CLIENT_TOKEN", OTHER)],
        &set,
        &browser,
    )
    .await;
    result.unwrap();
    assert_eq!(
        stub.with(|s| s.revokes.clone()),
        vec![Some(format!("Bearer {TOKEN}"))]
    );
    assert_eq!(set.keychain.held(), None);
    assert_eq!(set.file.held(), None);
    assert!(out.contains("revoked"), "{out}");
    assert!(out.contains("keychain"), "{out}");
    assert!(out.contains("FLEET_CLIENT_TOKEN"), "{out}");
    assert!(!out.contains(TOKEN) && !out.contains(OTHER));
}

#[tokio::test]
async fn logout_deletes_the_local_copies_even_when_the_revoke_fails() {
    for status in [Status::unavailable(MARKER), Status::not_found(MARKER)] {
        let stub = Stub::new();
        stub.with(|s| s.revoke = Err(status));
        let url = serve(&stub).await;
        let set = stores(MemoryStore::holding(TOKEN), MemoryStore::holding(TOKEN));
        let browser = FakeBrowser::new(true);
        let (result, out) = run(&url, &["logout"], &[], &set, &browser).await;
        result.unwrap();
        assert_eq!(set.keychain.held(), None);
        assert_eq!(set.file.held(), None);
        assert!(out.contains("not revoked") || out.contains("kept"), "{out}");
        assert!(!out.contains(MARKER));
        assert_eq!(stub.with(|s| s.revokes.len()), 1);
    }
}

#[tokio::test]
async fn logout_with_nothing_stored_calls_no_rpc_and_says_so() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let set = empty();
    let browser = FakeBrowser::new(true);
    let (result, out) = run(&url, &["logout"], &[], &set, &browser).await;
    result.unwrap();
    assert_eq!(stub.with(|s| s.revokes.len()), 0);
    assert!(out.contains("nothing"), "{out}");
}

#[tokio::test]
async fn a_transient_poll_failure_is_retried_until_the_approval_arrives() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(device_reply())];
        s.poll = VecDeque::from([
            Err(Status::unavailable(MARKER)),
            Err(Status::deadline_exceeded(MARKER)),
            Ok(approved()),
        ]);
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let (result, out) = run(&url, &["login", "--device"], &[], &set, &browser).await;
    result.unwrap();
    assert_eq!(stub.with(|s| s.polls.len()), 3);
    assert_eq!(set.keychain.held().as_deref(), Some(TOKEN));
    assert!(!out.contains(MARKER));
}

#[tokio::test]
async fn five_poll_failures_in_a_row_end_the_device_sign_in_with_fixed_text() {
    let stub = Stub::new();
    stub.with(|s| {
        s.start = vec![Ok(device_reply())];
        s.poll = (0..8).map(|_| Err(Status::unavailable(MARKER))).collect();
    });
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = empty();
    let (result, out) = run(&url, &["login", "--device"], &[], &set, &browser).await;
    let err = result.unwrap_err();
    assert!(!err.to_string().contains(MARKER));
    assert_eq!(stub.with(|s| s.polls.len()), 5);
    assert_eq!(set.keychain.held(), None);
    assert!(!out.contains(MARKER));
}

#[tokio::test]
async fn logout_fails_when_a_local_copy_could_not_be_removed() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let set = stores(
        MemoryStore::new(MemoryMode::Down),
        MemoryStore::holding(TOKEN),
    );
    let browser = FakeBrowser::new(true);
    let (result, out) = run(&url, &["logout"], &[], &set, &browser).await;
    let err = result.unwrap_err();
    assert!(err.to_string().contains("incomplete"), "{err}");
    assert_eq!(err.exit_code(), 1);
    assert_eq!(set.file.held(), None);
    assert!(out.contains("could not remove the keychain entry"), "{out}");
}

#[tokio::test]
async fn a_second_login_revokes_the_token_it_replaces() {
    let stub = Stub::new();
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = stores(
        MemoryStore::holding(OTHER),
        MemoryStore::new(MemoryMode::Works),
    );
    let user = async {
        let (port, state) = user_approves(&stub, &browser).await;
        callback(port, &format!("?code=authcode123&state={state}")).await
    };
    let ((result, out), _) = tokio::join!(run(&url, &["login"], &[], &set, &browser), user);
    result.unwrap();
    assert_eq!(
        stub.with(|s| s.revokes.clone()),
        vec![Some(format!("Bearer {OTHER}"))]
    );
    assert_eq!(set.keychain.held().as_deref(), Some(TOKEN));
    assert!(!out.contains(OTHER));
}

#[tokio::test]
async fn a_failed_revoke_of_the_replaced_token_does_not_block_the_sign_in() {
    let stub = Stub::new();
    stub.with(|s| s.revoke = Err(Status::unavailable(MARKER)));
    let url = serve(&stub).await;
    let browser = FakeBrowser::new(true);
    let set = stores(
        MemoryStore::holding(OTHER),
        MemoryStore::new(MemoryMode::Works),
    );
    let user = async {
        let (port, state) = user_approves(&stub, &browser).await;
        callback(port, &format!("?code=authcode123&state={state}")).await
    };
    let ((result, out), _) = tokio::join!(run(&url, &["login"], &[], &set, &browser), user);
    result.unwrap();
    assert_eq!(stub.with(|s| s.revokes.len()), 1);
    assert_eq!(set.keychain.held().as_deref(), Some(TOKEN));
    assert!(!out.contains(MARKER));
}
