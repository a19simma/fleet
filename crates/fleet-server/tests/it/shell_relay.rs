//! The Box shell relay (ADR-0090, ADR-0096) over a real tonic server: a client `OpenShell`
//! stream, a fake fleetd `ServeShell` peer that echoes bytes, and the `shell_session` audit
//! table. Identity reaches the handlers through an interceptor that reads test headers, so
//! the tests need no token store. They need a Postgres superuser URL in `DATABASE_URL` and live
//! in their own binary because they bind sockets. Limits are shrunk through [`ShellLimits`]
//! and waits use real time with a 5 s outer bound.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_proto::v1::fleet_box_shell_client::FleetBoxShellClient;
use fleet_proto::v1::fleet_box_shell_server::FleetBoxShellServer;
use fleet_proto::v1::{
    ListShellTargetsRequest, ShellBoxFrame, ShellBoxReady, ShellClientFrame, ShellEndReason,
    ShellEnded, ShellJobTarget, ShellLoginToken, ShellOpen, ShellTarget, shell_box_frame,
    shell_client_frame, shell_relay_frame, shell_server_frame, shell_target,
};
use fleet_server::auth::{ADMIN_REQUIRED, BoxCaller, Caller, Credential};
use fleet_server::service::{
    FleetService, SHELL_BUSY, SHELL_MESSAGE_MAX, SHELL_NO_JOB, SHELL_NOT_PERMITTED, SHELL_OFF,
    SHELL_RATE_LIMITED, ShellLimits, close_open_sessions,
};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint, Server};
use tonic::{Code, Request, Status, Streaming};
use tracing_subscriber::layer::{Context, SubscriberExt};

const WAIT: Duration = Duration::from_secs(5);
const NOT_YET: Duration = Duration::from_millis(300);
const MARKER: &[u8] = b"SECRET-MARKER-9f3a41c7";
const TOKEN_CANARY: &[u8] = b"sk-canary-token-0d51b7e2\n";

struct Rig {
    addr: SocketAddr,
    pool: PgPool,
    channel: Channel,
    alice: i64,
    bob: i64,
    carol: i64,
    box_name: String,
}

fn identify(mut request: Request<()>) -> Request<()> {
    let text = |name: &str| {
        request
            .metadata()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let user = text("x-test-user");
    let admin = text("x-test-admin").is_some();
    let bound = text("x-test-box").zip(text("x-test-box-user"));
    if let Some(user) = user {
        request.extensions_mut().insert(Caller {
            user_id: user.parse().unwrap(),
            is_admin: admin,
        });
        request
            .extensions_mut()
            .insert(Credential::ApiToken { token_id: 1 });
    }
    if let Some((box_name, owner)) = bound {
        request.extensions_mut().insert(BoxCaller {
            token_id: 1,
            user_id: owner.parse().unwrap(),
            box_name,
        });
    }
    request
}

fn shrunk() -> ShellLimits {
    ShellLimits {
        pairing_expiry: WAIT,
        ..ShellLimits::default()
    }
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username, is_admin) VALUES ($1, false) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn start(pool: PgPool, limits: Option<ShellLimits>) -> Rig {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;
    sqlx::query("UPDATE users SET is_admin = true WHERE id = $1")
        .bind(carol)
        .execute(&pool)
        .await
        .unwrap();
    let box_name: String = sqlx::query_scalar(
        "INSERT INTO managed_box (owner_user_id, name, state, ready_at) \
         VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), 'ready', now()) RETURNING name",
    )
    .bind(alice)
    .fetch_one(&pool)
    .await
    .unwrap();
    let service = FleetService::new(store).with_box_shell(limits);
    let server = FleetBoxShellServer::new(service).max_decoding_message_size(SHELL_MESSAGE_MAX);
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr: SocketAddr = incoming.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(InterceptedService::new(server, |request| {
                Ok(identify(request))
            }))
            .serve_with_incoming(incoming),
    );
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy();
    Rig {
        addr,
        pool,
        channel,
        alice,
        bob,
        carol,
        box_name,
    }
}

fn as_user<T>(message: T, user: i64, admin: bool) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("x-test-user", user.to_string().parse().unwrap());
    if admin {
        request
            .metadata_mut()
            .insert("x-test-admin", "1".parse().unwrap());
    }
    request
}

fn as_box<T>(message: T, owner: i64, box_name: &str) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("x-test-box", box_name.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-test-box-user", owner.to_string().parse().unwrap());
    request
}

fn open_frame(box_name: &str, as_admin: bool) -> ShellClientFrame {
    ShellClientFrame {
        frame: Some(shell_client_frame::Frame::Open(ShellOpen {
            box_name: box_name.to_owned(),
            target: None,
            cols: 80,
            rows: 24,
            as_admin,
            client_kind: "fleet-cli".to_owned(),
        })),
    }
}

fn data_frame(bytes: &[u8]) -> ShellClientFrame {
    ShellClientFrame {
        frame: Some(shell_client_frame::Frame::Data(bytes.to_vec())),
    }
}

fn login_token_open_frame(login: &str) -> ShellClientFrame {
    let Some(shell_client_frame::Frame::Open(mut open)) = open_frame("", false).frame else {
        unreachable!("open_frame builds an open frame")
    };
    open.target = Some(ShellTarget {
        target: Some(shell_target::Target::LoginToken(ShellLoginToken {
            login: login.to_owned(),
        })),
    });
    ShellClientFrame {
        frame: Some(shell_client_frame::Frame::Open(open)),
    }
}

fn job_open_frame(box_name: &str, as_admin: bool, job_id: &str) -> ShellClientFrame {
    let Some(shell_client_frame::Frame::Open(mut open)) = open_frame(box_name, as_admin).frame
    else {
        unreachable!("open_frame builds an open frame")
    };
    open.target = Some(ShellTarget {
        target: Some(shell_target::Target::Job(ShellJobTarget {
            job_id: job_id.to_owned(),
        })),
    });
    ShellClientFrame {
        frame: Some(shell_client_frame::Frame::Open(open)),
    }
}

async fn insert_job(rig: &Rig, job_id: &str, user: i64, state: &str) {
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, box, user_id) \
         VALUES ($1, 'p', 'r', 'main', 'b', false, $2, $3, $4)",
    )
    .bind(job_id)
    .bind(state)
    .bind(&rig.box_name)
    .bind(user)
    .execute(&rig.pool)
    .await
    .unwrap();
}

async fn refused_job(rig: &Rig, caller: (i64, bool), as_admin: bool, job_id: &str) {
    let refused = Session::open(rig, caller, job_open_frame(&rig.box_name, as_admin, job_id))
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code(), Code::NotFound);
    assert_eq!(refused.message(), SHELL_NO_JOB);
}

async fn open_refusal(
    rig: &Rig,
    caller: (i64, bool),
    as_admin: bool,
    box_name: &str,
    job_id: &str,
) -> Status {
    Session::open(rig, caller, job_open_frame(box_name, as_admin, job_id))
        .await
        .err()
        .unwrap()
}

fn assert_same(left: &Status, right: &Status) {
    assert_eq!(left.code(), right.code());
    assert_eq!(left.message(), right.message());
}

async fn control_job_opens(rig: &Rig, job_id: &str) {
    let mut session = Session::open(
        rig,
        (rig.alice, false),
        job_open_frame(&rig.box_name, false, job_id),
    )
    .await
    .unwrap();
    session.opened().await;
    session.echoed(b"x").await;
    let Session { tx, mut replies } = session;
    drop(tx);
    while tokio::time::timeout(WAIT, replies.message())
        .await
        .unwrap()
        .unwrap()
        .is_some()
    {}
    let rows: Vec<Audit> = audit(rig)
        .await
        .into_iter()
        .filter(|row| row.4.as_deref() != Some("refused"))
        .collect();
    assert_eq!(rows.len(), 1);
    let row = rows.first().unwrap();
    assert_eq!(row.1, "job");
    assert_eq!(row.0, rig.alice);
}

struct Session {
    tx: tokio::sync::mpsc::Sender<ShellClientFrame>,
    replies: Streaming<fleet_proto::v1::ShellServerFrame>,
}

impl Session {
    async fn open(rig: &Rig, caller: (i64, bool), first: ShellClientFrame) -> Result<Self, Status> {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.send(first).await.unwrap();
        let replies = FleetBoxShellClient::new(rig.channel.clone())
            .open_shell(as_user(ReceiverStream::new(rx), caller.0, caller.1))
            .await?
            .into_inner();
        Ok(Self { tx, replies })
    }

    async fn next(&mut self) -> shell_server_frame::Frame {
        tokio::time::timeout(WAIT, self.replies.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .frame
            .unwrap()
    }

    async fn opened(&mut self) {
        assert!(matches!(
            self.next().await,
            shell_server_frame::Frame::Opened(_)
        ));
    }

    async fn echoed(&mut self, sent: &[u8]) {
        self.tx.send(data_frame(sent)).await.unwrap();
        let frame = self.next().await;
        assert!(matches!(frame, shell_server_frame::Frame::Data(ref got) if got == sent));
    }

    async fn ended(&mut self) -> ShellEnded {
        loop {
            if let shell_server_frame::Frame::Ended(ended) = self.next().await {
                return ended;
            }
        }
    }
}

struct Peer {
    _tx: tokio::sync::mpsc::Sender<ShellBoxFrame>,
}

async fn fleetd(rig: &Rig) -> Peer {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(ShellBoxFrame {
        frame: Some(shell_box_frame::Frame::Ready(ShellBoxReady {})),
    })
    .await
    .unwrap();
    let mut relay = FleetBoxShellClient::new(rig.channel.clone())
        .serve_shell(as_box(ReceiverStream::new(rx), rig.alice, &rig.box_name))
        .await
        .unwrap()
        .into_inner();
    let reply = tx.clone();
    tokio::spawn(async move {
        while let Ok(Some(frame)) = relay.message().await {
            if let Some(shell_relay_frame::Frame::Data(bytes)) = frame.frame {
                let echo = ShellBoxFrame {
                    frame: Some(shell_box_frame::Frame::Data(bytes)),
                };
                if reply.send(echo).await.is_err() {
                    break;
                }
            }
        }
    });
    Peer { _tx: tx }
}

type Audit = (i64, String, String, bool, Option<String>, i64, i64);

async fn audit(rig: &Rig) -> Vec<Audit> {
    sqlx::query_as(
        "SELECT user_id, target_kind, client_kind, admin_override, end_reason, \
         bytes_to_box, bytes_from_box FROM shell_session ORDER BY id",
    )
    .fetch_all(&rig.pool)
    .await
    .unwrap()
}

fn reason(ended: &ShellEnded) -> ShellEndReason {
    ShellEndReason::try_from(ended.reason).unwrap()
}

#[sqlx::test(migrations = false)]
async fn owner_shell_relays_bytes_and_audits_counts_only(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    let _peer = fleetd(&rig).await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    session.opened().await;
    session.echoed(b"hello").await;
    let Session { tx, mut replies } = session;
    drop(tx);
    let ended = loop {
        let frame = tokio::time::timeout(WAIT, replies.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .frame
            .unwrap();
        if let shell_server_frame::Frame::Ended(ended) = frame {
            break ended;
        }
    };
    assert_eq!(reason(&ended), ShellEndReason::ClientClosed);
    assert_eq!(
        audit(&rig).await,
        vec![(
            rig.alice,
            "box".to_owned(),
            "fleet-cli".to_owned(),
            false,
            Some("client_closed".to_owned()),
            5,
            5
        )]
    );
}

#[sqlx::test(migrations = false)]
async fn a_job_that_is_not_running_is_refused(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    let _peer = fleetd(&rig).await;
    insert_job(&rig, "job-done", rig.alice, "SUCCEEDED").await;
    insert_job(&rig, "job-queued", rig.alice, "QUEUED").await;
    insert_job(&rig, "job-live", rig.alice, "RUNNING").await;
    refused_job(&rig, (rig.alice, false), false, "job-done").await;
    refused_job(&rig, (rig.alice, false), false, "job-queued").await;
    refused_job(&rig, (rig.alice, false), false, "job-unknown").await;
    assert_eq!(audit(&rig).await.len(), 0);
    control_job_opens(&rig, "job-live").await;
}

#[sqlx::test(migrations = false)]
async fn another_users_job_is_refused_with_the_unknown_job_text(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    let _peer = fleetd(&rig).await;
    insert_job(&rig, "job-bobs", rig.bob, "RUNNING").await;
    insert_job(&rig, "job-live", rig.alice, "RUNNING").await;
    insert_job(&rig, "job-done", rig.alice, "SUCCEEDED").await;
    let owner = (rig.alice, false);
    let stranger = (rig.bob, false);
    let box_name = rig.box_name.clone();

    let foreign = open_refusal(&rig, owner, false, &box_name, "job-bobs").await;
    let unknown = open_refusal(&rig, owner, false, &box_name, "job-unknown").await;
    let finished = open_refusal(&rig, owner, false, &box_name, "job-done").await;
    assert_eq!(foreign.code(), Code::NotFound);
    assert_eq!(foreign.message(), SHELL_NO_JOB);
    assert_same(&foreign, &unknown);
    assert_same(&finished, &unknown);

    let other_box_live = open_refusal(&rig, stranger, false, &box_name, "job-live").await;
    let other_box_bobs = open_refusal(&rig, stranger, false, &box_name, "job-bobs").await;
    let other_box_unknown = open_refusal(&rig, stranger, false, &box_name, "job-unknown").await;
    assert_eq!(other_box_live.code(), Code::PermissionDenied);
    assert_eq!(other_box_live.message(), SHELL_NOT_PERMITTED);
    assert_same(&other_box_live, &other_box_unknown);
    assert_same(&other_box_bobs, &other_box_unknown);

    refused_job(&rig, (rig.carol, true), true, "job-bobs").await;
    refused_job(&rig, (rig.carol, true), true, "job-unknown").await;
    let refused = audit(&rig).await;
    assert_eq!(refused.len(), 3);
    assert!(
        refused
            .iter()
            .all(|row| row.0 == rig.bob && row.4.as_deref() == Some("refused"))
    );
    control_job_opens(&rig, "job-live").await;
}

#[sqlx::test(migrations = false)]
async fn shell_off_refuses_every_open(pool: PgPool) {
    let rig = start(pool, None).await;
    let refused = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(refused.message(), SHELL_OFF);
    assert_eq!(audit(&rig).await.len(), 0);
}

#[sqlx::test(migrations = false)]
async fn only_the_owner_or_an_admin_with_the_flag_opens(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    let _peer = fleetd(&rig).await;
    let foreign = Session::open(&rig, (rig.bob, false), open_frame(&rig.box_name, false))
        .await
        .err()
        .unwrap();
    assert_eq!(foreign.code(), Code::PermissionDenied);
    assert_eq!(foreign.message(), SHELL_NOT_PERMITTED);
    let flag = Session::open(&rig, (rig.bob, false), open_frame(&rig.box_name, true))
        .await
        .err()
        .unwrap();
    assert_eq!(flag.code(), Code::PermissionDenied);
    assert_eq!(flag.message(), ADMIN_REQUIRED);
    let unflagged = Session::open(&rig, (rig.carol, true), open_frame(&rig.box_name, false))
        .await
        .err()
        .unwrap();
    assert_eq!(unflagged.code(), Code::PermissionDenied);
    assert_eq!(unflagged.message(), SHELL_NOT_PERMITTED);
    let unknown = Session::open(&rig, (rig.bob, false), open_frame("sbx-999999", false))
        .await
        .err()
        .unwrap();
    assert_same(&unknown, &foreign);
    let refused = audit(&rig).await;
    assert_eq!(refused.len(), 3);
    let users: Vec<i64> = refused.iter().map(|row| row.0).collect();
    assert_eq!(users, [rig.bob, rig.bob, rig.carol]);
    let overrides: Vec<bool> = refused.iter().map(|row| row.3).collect();
    assert_eq!(overrides, [false, true, false]);
    for row in &refused {
        assert_eq!(row.4.as_deref(), Some("refused"));
        assert_eq!((row.5, row.6), (0, 0));
    }

    let mut admin = Session::open(&rig, (rig.carol, true), open_frame(&rig.box_name, true))
        .await
        .unwrap();
    admin.opened().await;
    admin.echoed(b"x").await;
    let Session { tx, mut replies } = admin;
    drop(tx);
    while tokio::time::timeout(WAIT, replies.message())
        .await
        .unwrap()
        .unwrap()
        .is_some()
    {}
    let rows = audit(&rig).await;
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].0, rig.carol);
    assert_eq!(rows[3].2, "fleet-cli");
    assert!(rows[3].3);
}

#[sqlx::test(migrations = false)]
async fn an_unnamed_open_with_several_boxes_is_refused_with_their_names(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    let second: String = sqlx::query_scalar(
        "INSERT INTO managed_box (owner_user_id, name, state, ready_at) \
         VALUES ($1, 'second', 'ready', now()) RETURNING name",
    )
    .bind(rig.alice)
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    let refused = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .err()
        .unwrap();
    assert_eq!(refused.code(), Code::InvalidArgument);
    assert_eq!(
        refused.message(),
        fleet_core::box_name_required_text([rig.box_name.as_str(), second.as_str()])
    );
}

#[sqlx::test(migrations = false)]
async fn a_second_session_in_one_box_is_refused(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    let _first = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    let second = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .err()
        .unwrap();
    assert_eq!(second.code(), Code::AlreadyExists);
    assert_eq!(second.message(), SHELL_BUSY);
    assert_eq!(audit(&rig).await.len(), 1);
}

#[sqlx::test(migrations = false)]
async fn pairing_expires_when_the_box_never_serves(pool: PgPool) {
    let limits = ShellLimits {
        pairing_expiry: Duration::from_millis(400),
        ..ShellLimits::default()
    };
    let rig = start(pool, Some(limits)).await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    let ended = session.ended().await;
    assert_eq!(reason(&ended), ShellEndReason::PairingExpired);
    let rows = audit(&rig).await;
    assert_eq!(rows[0].4.as_deref(), Some("pairing_expired"));
    assert_eq!((rows[0].5, rows[0].6), (0, 0));
}

#[sqlx::test(migrations = false)]
async fn a_frame_over_the_cap_ends_the_session(pool: PgPool) {
    let limits = ShellLimits {
        frame_max: 8,
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    let _peer = fleetd(&rig).await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    session.opened().await;
    session.echoed(b"12345678").await;
    session.tx.send(data_frame(b"123456789")).await.unwrap();
    let ended = session.ended().await;
    assert_eq!(reason(&ended), ShellEndReason::Refused);
    let rows = audit(&rig).await;
    assert_eq!(rows[0].4.as_deref(), Some("refused"));
    assert_eq!(rows[0].5, 8);
}

#[sqlx::test(migrations = false)]
async fn an_idle_session_ends_at_the_idle_limit(pool: PgPool) {
    let limits = ShellLimits {
        idle: Duration::from_millis(1000),
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    let _peer = fleetd(&rig).await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    session.opened().await;
    assert!(
        tokio::time::timeout(NOT_YET, session.replies.message())
            .await
            .is_err(),
        "the session must outlive a third of the idle limit"
    );
    let ended = session.ended().await;
    assert_eq!(reason(&ended), ShellEndReason::Idle);
    assert_eq!(audit(&rig).await[0].4.as_deref(), Some("idle"));
}

#[sqlx::test(migrations = false)]
async fn an_active_session_ends_at_the_hard_limit(pool: PgPool) {
    let limits = ShellLimits {
        hard: Duration::from_millis(1000),
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    let _peer = fleetd(&rig).await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    session.opened().await;
    let ended = tokio::time::timeout(WAIT, async {
        loop {
            tokio::select! {
                frame = session.replies.message() => {
                    if let Some(shell_server_frame::Frame::Ended(ended)) =
                        frame.unwrap().unwrap().frame
                    {
                        return ended;
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(200)) => {
                    let _ = session.tx.send(data_frame(b"k")).await;
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(reason(&ended), ShellEndReason::HardLimit);
    assert_eq!(audit(&rig).await[0].4.as_deref(), Some("hard_limit"));
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<String>>>);

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap()
            .push(format!("{} {}", event.metadata().target(), fields.0));
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

fn leaks(text: &str) -> bool {
    [MARKER, TOKEN_CANARY.split_at(TOKEN_CANARY.len() - 1).0]
        .into_iter()
        .any(|bytes| {
            text.contains(std::str::from_utf8(bytes).unwrap()) || text.contains(&hex(bytes))
        })
}

async fn every_table(pool: &PgPool) -> String {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut all = String::new();
    for table in tables {
        let rows: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT string_agg(r::text, E'\\n') FROM \"{table}\" r"
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        all.push_str(&rows.unwrap_or_default());
    }
    all
}

#[sqlx::test(migrations = false)]
async fn no_shell_byte_reaches_a_table_or_a_log_line(pool: PgPool) {
    let captured = Captured::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(captured.clone()))
        .unwrap();
    tracing::info!(target: "control", "{}", std::str::from_utf8(MARKER).unwrap());
    assert!(
        captured.0.lock().unwrap().iter().any(|line| leaks(line)),
        "the capture sees a marker it is given"
    );
    captured.0.lock().unwrap().clear();
    let rig = start(pool, Some(shrunk())).await;
    sqlx::query("CREATE TABLE scan_control (v text)")
        .execute(&rig.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO scan_control VALUES ($1)")
        .bind(std::str::from_utf8(MARKER).unwrap())
        .execute(&rig.pool)
        .await
        .unwrap();
    assert!(
        leaks(&every_table(&rig.pool).await),
        "the scan sees a marker it is given"
    );
    sqlx::query("DROP TABLE scan_control")
        .execute(&rig.pool)
        .await
        .unwrap();

    let _peer = fleetd(&rig).await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    session.opened().await;
    session.echoed(MARKER).await;
    let Session { tx, mut replies } = session;
    drop(tx);
    while tokio::time::timeout(WAIT, replies.message())
        .await
        .unwrap()
        .unwrap()
        .is_some()
    {}
    assert_eq!(audit(&rig).await[0].5, i64::try_from(MARKER.len()).unwrap());
    assert!(!leaks(&every_table(&rig.pool).await));
    let lines = captured.0.lock().unwrap().join("\n");
    assert!(!leaks(&lines));
}

#[sqlx::test(migrations = false)]
async fn a_login_token_session_relays_the_token_and_keeps_none_of_it(pool: PgPool) {
    let captured = Captured::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(captured.clone()))
        .unwrap();
    let rig = start(pool, Some(shrunk())).await;
    let _peer = fleetd(&rig).await;
    let mut session = Session::open(&rig, (rig.alice, false), login_token_open_frame("work"))
        .await
        .unwrap();
    session.opened().await;
    session.echoed(TOKEN_CANARY).await;
    let Session { tx, mut replies } = session;
    drop(tx);
    while tokio::time::timeout(WAIT, replies.message())
        .await
        .unwrap()
        .unwrap()
        .is_some()
    {}
    let rows = audit(&rig).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "box");
    assert_eq!(rows[0].5, i64::try_from(TOKEN_CANARY.len()).unwrap());
    assert!(!leaks(&every_table(&rig.pool).await));
    let lines = captured.0.lock().unwrap().join("\n");
    assert!(lines.contains("login token session open"), "{lines}");
    assert!(lines.contains("login token session closed"), "{lines}");
    assert!(lines.contains("login=\"work\""), "{lines}");
    assert!(
        lines.contains(&format!("bytes_to_box={}", TOKEN_CANARY.len())),
        "{lines}"
    );
    assert!(!leaks(&lines));
}

#[sqlx::test(migrations = false)]
async fn a_login_token_open_with_a_bad_name_or_the_admin_override_is_refused(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    for login in ["", "Work", "a/b", "..", "-x", "a b", &"a".repeat(33)] {
        let refused = Session::open(&rig, (rig.alice, false), login_token_open_frame(login))
            .await
            .err()
            .unwrap();
        assert_eq!(refused.code(), Code::InvalidArgument, "{login:?}");
    }
    let Some(shell_client_frame::Frame::Open(mut open)) = login_token_open_frame("work").frame
    else {
        unreachable!("login_token_open_frame builds an open frame")
    };
    open.as_admin = true;
    let refused = Session::open(
        &rig,
        (rig.alice, true),
        ShellClientFrame {
            frame: Some(shell_client_frame::Frame::Open(open)),
        },
    )
    .await
    .err()
    .unwrap();
    assert_eq!(refused.code(), Code::InvalidArgument);
}

async fn peer_that<F>(rig: &Rig, behave: F) -> Peer
where
    F: FnOnce(
            tokio::sync::mpsc::Sender<ShellBoxFrame>,
            Streaming<fleet_proto::v1::ShellRelayFrame>,
        ) + Send
        + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(ShellBoxFrame {
        frame: Some(shell_box_frame::Frame::Ready(ShellBoxReady {})),
    })
    .await
    .unwrap();
    let own = Endpoint::from_shared(format!("http://{}", rig.addr))
        .unwrap()
        .connect_lazy();
    let relay = FleetBoxShellClient::new(own)
        .serve_shell(as_box(ReceiverStream::new(rx), rig.alice, &rig.box_name))
        .await
        .unwrap()
        .into_inner();
    behave(tx.clone(), relay);
    Peer { _tx: tx }
}

fn stall(rig: &Rig, user: i64) -> tokio::sync::mpsc::Sender<ShellClientFrame> {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let channel = rig.channel.clone();
    tokio::spawn(async move {
        let _ = FleetBoxShellClient::new(channel)
            .open_shell(as_user(ReceiverStream::new(rx), user, false))
            .await;
    });
    tx
}

#[sqlx::test(migrations = false)]
async fn opens_past_the_per_user_window_are_refused(pool: PgPool) {
    let limits = ShellLimits {
        opens_per_user: 2,
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    for _ in 0..2 {
        let refused = Session::open(&rig, (rig.bob, false), open_frame(&rig.box_name, false))
            .await
            .err()
            .unwrap();
        assert_eq!(refused.message(), SHELL_NOT_PERMITTED);
    }
    let limited = Session::open(&rig, (rig.bob, false), open_frame(&rig.box_name, false))
        .await
        .err()
        .unwrap();
    assert_eq!(limited.code(), Code::ResourceExhausted);
    assert_eq!(limited.message(), SHELL_RATE_LIMITED);
    assert_eq!(audit(&rig).await.len(), 2);
    let _peer = fleetd(&rig).await;
    let other = Session::open(&rig, (rig.alice, false), open_frame("", false)).await;
    assert!(other.is_ok());
}

#[sqlx::test(migrations = false)]
async fn streams_awaiting_the_first_frame_are_capped_per_user_and_globally(pool: PgPool) {
    let limits = ShellLimits {
        waiting_per_user: 1,
        waiting_global: 2,
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    let first = stall(&rig, rig.alice);
    let _second = stall(&rig, rig.bob);
    tokio::time::sleep(NOT_YET).await;
    let same_user = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .err()
        .unwrap();
    assert_eq!(same_user.code(), Code::ResourceExhausted);
    assert_eq!(same_user.message(), SHELL_RATE_LIMITED);
    let global = Session::open(&rig, (rig.carol, false), open_frame("", false))
        .await
        .err()
        .unwrap();
    assert_eq!(global.code(), Code::ResourceExhausted);
    assert_eq!(global.message(), SHELL_RATE_LIMITED);
    drop(first);
    tokio::time::sleep(NOT_YET).await;
    let freed = Session::open(&rig, (rig.carol, true), open_frame(&rig.box_name, true)).await;
    assert!(freed.is_ok());
}

#[sqlx::test(migrations = false)]
async fn a_demoted_admin_session_ends_refused(pool: PgPool) {
    let limits = ShellLimits {
        admin_recheck: Duration::from_millis(200),
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    let _peer = fleetd(&rig).await;
    let mut session = Session::open(&rig, (rig.carol, true), open_frame(&rig.box_name, true))
        .await
        .unwrap();
    session.opened().await;
    session.echoed(b"x").await;
    sqlx::query("UPDATE users SET is_admin = false WHERE id = $1")
        .bind(rig.carol)
        .execute(&rig.pool)
        .await
        .unwrap();
    let ended = session.ended().await;
    assert_eq!(reason(&ended), ShellEndReason::Refused);
    assert_eq!(audit(&rig).await[0].4.as_deref(), Some("refused"));
}

#[sqlx::test(migrations = false)]
async fn listing_as_admin_writes_one_admin_audit_row(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    let mut client = FleetBoxShellClient::new(rig.channel.clone());
    let refused = client
        .list_shell_targets(as_user(
            ListShellTargetsRequest { as_admin: true },
            rig.bob,
            false,
        ))
        .await
        .unwrap_err();
    assert_eq!(refused.message(), ADMIN_REQUIRED);
    let count = |rig: &Rig| {
        let pool = rig.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM admin_audit WHERE action = 'shell_targets_list'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(count(&rig).await, 0);
    client
        .list_shell_targets(as_user(
            ListShellTargetsRequest { as_admin: true },
            rig.carol,
            true,
        ))
        .await
        .unwrap();
    assert_eq!(count(&rig).await, 1);
    client
        .list_shell_targets(as_user(
            ListShellTargetsRequest { as_admin: false },
            rig.alice,
            false,
        ))
        .await
        .unwrap();
    assert_eq!(count(&rig).await, 1);
}

#[sqlx::test(migrations = false)]
async fn startup_closes_open_sessions_as_server_stopped(pool: PgPool) {
    let rig = start(pool, Some(shrunk())).await;
    let box_id: i64 = sqlx::query_scalar("SELECT id FROM managed_box")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    for ended in [false, true] {
        let sql = if ended {
            "INSERT INTO shell_session (user_id, managed_box_id, target_kind, client_kind, \
             admin_override, ended_at, end_reason) \
             VALUES ($1, $2, 'box', 'fleet-cli', false, now(), 'exited')"
        } else {
            "INSERT INTO shell_session (user_id, managed_box_id, target_kind, client_kind, \
             admin_override) VALUES ($1, $2, 'box', 'fleet-cli', false)"
        };
        sqlx::query(sql)
            .bind(rig.alice)
            .bind(box_id)
            .execute(&rig.pool)
            .await
            .unwrap();
    }
    assert_eq!(close_open_sessions(&rig.pool).await.unwrap(), 1);
    let reasons: Vec<Option<String>> = audit(&rig).await.into_iter().map(|row| row.4).collect();
    assert_eq!(
        reasons,
        [Some("server_stopped".to_owned()), Some("exited".to_owned())]
    );
    assert_eq!(close_open_sessions(&rig.pool).await.unwrap(), 0);
}

#[sqlx::test(migrations = false)]
async fn activity_in_one_direction_keeps_the_session_past_the_idle_limit(pool: PgPool) {
    let limits = ShellLimits {
        idle: Duration::from_millis(1000),
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    let _mute = peer_that(&rig, |_tx, mut relay| {
        tokio::spawn(async move { while let Ok(Some(_)) = relay.message().await {} });
    })
    .await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    session.opened().await;
    let end = tokio::time::Instant::now() + Duration::from_millis(1800);
    while tokio::time::Instant::now() < end {
        session.tx.send(data_frame(b"k")).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(600), session.replies.message())
                .await
                .is_err(),
            "the session ended while the client was active"
        );
    }
    let ended = session.ended().await;
    assert_eq!(reason(&ended), ShellEndReason::Idle);
}

#[sqlx::test(migrations = false)]
async fn box_output_keeps_the_session_past_the_idle_limit(pool: PgPool) {
    let limits = ShellLimits {
        idle: Duration::from_millis(1000),
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    let _talker = peer_that(&rig, |tx, mut relay| {
        tokio::spawn(async move { while let Ok(Some(_)) = relay.message().await {} });
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(600)).await;
                let frame = ShellBoxFrame {
                    frame: Some(shell_box_frame::Frame::Data(b"o".to_vec())),
                };
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
    })
    .await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    session.opened().await;
    let end = tokio::time::Instant::now() + Duration::from_millis(1800);
    let mut seen = 0;
    while tokio::time::Instant::now() < end {
        assert!(matches!(
            session.next().await,
            shell_server_frame::Frame::Data(_)
        ));
        seen += 1;
    }
    assert!(seen >= 2);
}

#[sqlx::test(migrations = false)]
async fn a_stalled_box_does_not_block_box_output_and_the_hard_limit_is_reported(pool: PgPool) {
    let limits = ShellLimits {
        hard: Duration::from_millis(3000),
        idle: Duration::from_secs(60),
        rate_frames: 1_000_000,
        ..shrunk()
    };
    let rig = start(pool, Some(limits)).await;
    let _stalled = peer_that(&rig, |tx, relay| {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let frame = ShellBoxFrame {
                frame: Some(shell_box_frame::Frame::Data(MARKER.to_vec())),
            };
            let _ = tx.send(frame).await;
            let _held = relay;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
    })
    .await;
    let mut session = Session::open(&rig, (rig.alice, false), open_frame("", false))
        .await
        .unwrap();
    session.opened().await;
    let flood = vec![b'f'; 8 * 1024];
    let sender = session.tx.clone();
    let pump = tokio::spawn(async move { while sender.send(data_frame(&flood)).await.is_ok() {} });
    let marker = loop {
        match session.next().await {
            shell_server_frame::Frame::Data(bytes) => break bytes,
            shell_server_frame::Frame::Ended(ended) => panic!("ended early: {ended:?}"),
            shell_server_frame::Frame::Opened(_) => {}
        }
    };
    assert_eq!(marker, MARKER);
    let ended = session.ended().await;
    pump.abort();
    assert_eq!(reason(&ended), ShellEndReason::HardLimit);
    assert_eq!(audit(&rig).await[0].4.as_deref(), Some("hard_limit"));
}
