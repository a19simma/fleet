//! The `FleetBoxShell` RPCs (ADR-0090, ADR-0096): the server relays a PTY between a client and a
//! box without ever dialling the box.
//!
//! fleetd opens `ServeShell` outbound with a per-Box token and sends `ready`; the stream waits
//! in the [`Hub`] and serves exactly one session. A client's `OpenShell` validates its first
//! frame once ([`Open::parse`]), checks the owner, claims the box's one session slot, writes a
//! `shell_session` row and waits up to `pairing_expiry` for the box's stream. The session then
//! runs under an idle limit, a hard limit, a frame cap and a client frame rate cap, every limit
//! an injected value of [`ShellLimits`]. The server forwards bytes and counts them; it never
//! stores or logs one. Every refusal carries a fixed message: no client value reaches a status,
//! a frame or a log line.
//!
//! Each `OpenShell` first spends one slot of the caller's open window, which no outcome
//! refunds, and holds one slot of the per-User and global caps on streams that have sent no
//! first frame. The authorisation reads and locks the caller's user row and the box row in the
//! transaction that writes the `shell_session` row. A denial for a box that exists writes a
//! `shell_session` row that ends `refused` at once; it never stores the client's box name. An
//! admin override rechecks `users.is_admin` every [`ShellLimits::admin_recheck`] and ends the
//! session `refused` after a demotion. The relay loop keeps one pending frame per direction, so
//! a peer that stops reading one direction cannot stall the other. A session row still open
//! when the server starts is closed `server_stopped` by [`close_open_sessions`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use fleet_core::{BoxName, LoginName, SHELL_FRAME_MAX, SHELL_HARD_LIMIT, SHELL_IDLE_LIMIT};
use fleet_proto::v1::fleet_box_shell_server::FleetBoxShell;
use fleet_proto::v1::{
    ListShellTargetsReply, ListShellTargetsRequest, ShellBoxFrame, ShellBoxHome, ShellClientFrame,
    ShellEndReason, ShellEnded, ShellJobTarget, ShellLoginDerive, ShellLoginInstall,
    ShellLoginToken, ShellOpen, ShellOpened, ShellRelayFrame, ShellResize, ShellServerFrame,
    ShellStart, ShellTarget, ShellTargetInfo, shell_box_frame, shell_client_frame,
    shell_relay_frame, shell_server_frame, shell_target,
};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, interval_at, sleep, sleep_until, timeout};
use tonic::codegen::BoxStream;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use super::FleetService;
use crate::auth::{ADMIN_REQUIRED, BoxCaller, Caller, Credential};

mod internal;
pub(super) use internal::Scheduler;

/// `FAILED_PRECONDITION` text while `FLEET_BOX_SHELL` is off.
pub const SHELL_OFF: &str = "box shell is off";

/// `PERMISSION_DENIED` text when the token names no User.
pub const SHELL_NEEDS_USER_TOKEN: &str = crate::auth::SHELL_NEEDS_USER_TOKEN;

/// `PERMISSION_DENIED` text when the caller may not open a shell in the box, or the box does not
/// exist. The two look alike so a name probe learns nothing.
pub const SHELL_NOT_PERMITTED: &str = "you may not open a shell in this box";

/// `PERMISSION_DENIED` text when `ServeShell` has no per-Box token of the box's owner.
pub const SHELL_BOX_TOKEN_REQUIRED: &str = "a box token of the box's owner is required";

/// `ALREADY_EXISTS` text when the box already has a shell session.
pub const SHELL_BUSY: &str = "a shell is already open in this box";

/// `INVALID_ARGUMENT` text for a first frame that is not a valid open request.
pub const SHELL_OPEN_INVALID: &str = "shell open request is not valid";

/// `INVALID_ARGUMENT` text when the first frame of `ServeShell` is not `ready`.
pub const SHELL_READY_INVALID: &str = "first frame must be ready";

/// `DEADLINE_EXCEEDED` text when no first frame arrives in time.
pub const SHELL_FIRST_FRAME_LATE: &str = "first frame did not arrive in time";

/// `NOT_FOUND` text when the caller has no managed box and named none.
pub const SHELL_NO_BOX: &str = "you have no managed box";

/// `NOT_FOUND` text when the Job is unknown, not running, or not the box owner's Job.
///
/// One text for all three, so a Job id cannot be probed.
pub const SHELL_NO_JOB: &str = "job is not running in this box";

/// `RESOURCE_EXHAUSTED` text when a User opens shells too fast, or too many streams of Users wait
/// for a first frame.
pub const SHELL_RATE_LIMITED: &str = "too many shell opens, try again later";

/// `FAILED_PRECONDITION` text when the box is not `ready`.
pub const SHELL_BOX_NOT_READY: &str = "box is not ready";

/// `INTERNAL` text when the shell store fails.
pub const SHELL_STORE_FAILED: &str = "shell store error";

/// Largest terminal dimension in rows or columns.
pub const MAX_TERMINAL_DIM: u32 = 1000;

/// Longest `client_kind`, in bytes.
pub const MAX_CLIENT_KIND_BYTES: usize = 32;

/// Longest Job id, in bytes.
pub const MAX_JOB_ID_BYTES: usize = crate::jobs::MAX_JOB_ID_BYTES;

const MESSAGE_OVERHEAD: usize = 4096;
const CHANNEL_DEPTH: usize = 8;
const MAX_TARGET_ROWS: i64 = 2000;
const DEFAULT_RATE_FRAMES: usize = 200;
const DEFAULT_RATE_WINDOW: Duration = Duration::from_secs(1);
const DEFAULT_PAIRING_EXPIRY: Duration = Duration::from_secs(60);
const DEFAULT_OPENS_PER_USER: usize = 20;
const DEFAULT_OPEN_WINDOW: Duration = Duration::from_secs(60);
const DEFAULT_WAITING_PER_USER: usize = 4;
const DEFAULT_WAITING_GLOBAL: usize = 64;
const DEFAULT_ADMIN_RECHECK: Duration = Duration::from_secs(30);
const DEFAULT_END_SEND: Duration = Duration::from_secs(5);
const ADMIN_RECHECK_QUERY_BOUND: Duration = Duration::from_secs(5);
const END_ATTEMPTS: u32 = 3;
const END_BACKOFF: Duration = Duration::from_millis(200);

const FIND_CALLER: &str = "SELECT is_admin FROM users WHERE id = $1 FOR SHARE";
const IS_ADMIN: &str = "SELECT is_admin FROM users WHERE id = $1";
const FIND_OWN_BOX: &str = "SELECT id, name, owner_user_id, state FROM managed_box \
WHERE owner_user_id = $1 AND state NOT IN ('gone', 'failed_start', 'lost') ORDER BY id FOR SHARE";
const FIND_BOX: &str =
    "SELECT id, name, owner_user_id, state FROM managed_box WHERE name = $1 FOR SHARE";
const FIND_SERVING_BOX: &str = "SELECT id FROM managed_box \
WHERE name = $1 AND owner_user_id = $2 AND state = 'ready'";
const FIND_JOB: &str = "SELECT 1 FROM jobs j JOIN users u ON u.id = $4 \
WHERE j.job_id = $1 AND j.box = $2 AND j.state = 'RUNNING' AND j.user_id = $3 \
FOR SHARE OF j, u";
const START: &str = "INSERT INTO shell_session \
(user_id, managed_box_id, target_kind, job_id, client_kind, admin_override) \
VALUES ($1, $2, $3, $4, $5, $6) RETURNING id";
const START_REFUSED: &str = "INSERT INTO shell_session \
(user_id, managed_box_id, target_kind, client_kind, admin_override, ended_at, end_reason) \
VALUES ($1, $2, 'box', $3, $4, now(), 'refused')";
const CLOSE_OPEN: &str = "UPDATE shell_session SET ended_at = now(), end_reason = 'server_stopped' \
WHERE ended_at IS NULL";
const LIST_ACTOR: &str = "SELECT username, is_admin FROM users WHERE id = $1 FOR SHARE";
const AUDIT_LIST: &str = "INSERT INTO admin_audit (action, user_id, username, operator) \
VALUES ('shell_targets_list', $1, $2, $3)";
const END: &str = "UPDATE shell_session SET ended_at = now(), end_reason = $2, \
bytes_to_box = $3, bytes_from_box = $4 WHERE id = $1 AND ended_at IS NULL";
const TARGETS: &str = "SELECT b.name, j.job_id, j.repo, j.claude_login, \
COALESCE((EXTRACT(EPOCH FROM now() - b.ready_at) * 1000)::bigint, 0), \
COALESCE((EXTRACT(EPOCH FROM now() - j.claimed_at) * 1000)::bigint, 0) \
FROM managed_box b \
LEFT JOIN jobs j ON j.box = b.name AND j.state = 'RUNNING' AND j.user_id = b.owner_user_id \
WHERE b.state = 'ready' AND ($1 OR b.owner_user_id = $2) \
ORDER BY b.id, j.claimed_at LIMIT $3";

/// The limits of one shell relay. Every value is injected so a test shrinks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellLimits {
    /// How long a client waits for the box's `ServeShell` stream, and how long a new `ServeShell`
    /// stream may take to send `ready`.
    pub pairing_expiry: Duration,
    /// A session with no frame in either direction for this long ends.
    pub idle: Duration,
    /// A session ends after this long, active or not.
    pub hard: Duration,
    /// Largest data payload of one frame, in bytes.
    pub frame_max: usize,
    /// Most client frames admitted in one `rate_window`.
    pub rate_frames: usize,
    /// The client frame rate window.
    pub rate_window: Duration,
    /// `OpenShell` calls one User may make in one `open_window`, whatever the outcome.
    pub opens_per_user: usize,
    /// The open window length.
    pub open_window: Duration,
    /// Streams of one User that may await their first frame at once.
    pub waiting_per_user: usize,
    /// Streams of all Users together that may await their first frame at once.
    pub waiting_global: usize,
    /// How often an admin override session re-reads `users.is_admin`.
    pub admin_recheck: Duration,
    /// How long the final `ended` frame may wait for a client that does not read.
    pub end_send: Duration,
}

impl Default for ShellLimits {
    fn default() -> Self {
        Self {
            pairing_expiry: DEFAULT_PAIRING_EXPIRY,
            idle: SHELL_IDLE_LIMIT,
            hard: SHELL_HARD_LIMIT,
            frame_max: SHELL_FRAME_MAX,
            rate_frames: DEFAULT_RATE_FRAMES,
            rate_window: DEFAULT_RATE_WINDOW,
            opens_per_user: DEFAULT_OPENS_PER_USER,
            open_window: DEFAULT_OPEN_WINDOW,
            waiting_per_user: DEFAULT_WAITING_PER_USER,
            waiting_global: DEFAULT_WAITING_GLOBAL,
            admin_recheck: DEFAULT_ADMIN_RECHECK,
            end_send: DEFAULT_END_SEND,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndReason {
    Exited,
    ClientClosed,
    Idle,
    HardLimit,
    BoxGone,
    PairingExpired,
    Refused,
}

impl EndReason {
    const fn db(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::ClientClosed => "client_closed",
            Self::Idle => "idle",
            Self::HardLimit => "hard_limit",
            Self::BoxGone => "box_gone",
            Self::PairingExpired => "pairing_expired",
            Self::Refused => "refused",
        }
    }

    const fn wire(self) -> ShellEndReason {
        match self {
            Self::Exited => ShellEndReason::Exited,
            Self::ClientClosed => ShellEndReason::ClientClosed,
            Self::Idle => ShellEndReason::Idle,
            Self::HardLimit => ShellEndReason::HardLimit,
            Self::BoxGone => ShellEndReason::BoxGone,
            Self::PairingExpired => ShellEndReason::PairingExpired,
            Self::Refused => ShellEndReason::Refused,
        }
    }

    fn of_box(reason: i32) -> Self {
        match ShellEndReason::try_from(reason) {
            Ok(ShellEndReason::Idle) => Self::Idle,
            Ok(ShellEndReason::HardLimit) => Self::HardLimit,
            _ => Self::Exited,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetKind {
    BoxHome,
    Job(String),
    LoginToken(LoginName),
    LoginDerive(LoginName),
    LoginInstall(LoginName),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Open {
    box_name: Option<String>,
    target: TargetKind,
    cols: u32,
    rows: u32,
    as_admin: bool,
    client_kind: String,
}

fn dimension(value: u32) -> bool {
    (1..=MAX_TERMINAL_DIM).contains(&value)
}

fn job_id_ok(raw: &str) -> bool {
    (1..=MAX_JOB_ID_BYTES).contains(&raw.len())
        && !raw.starts_with('-')
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn client_kind_ok(raw: &str) -> bool {
    let mut bytes = raw.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && raw.len() <= MAX_CLIENT_KIND_BYTES
        && bytes.all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

impl Open {
    fn parse(open: ShellOpen) -> Result<Self, Status> {
        let invalid = || Status::invalid_argument(SHELL_OPEN_INVALID);
        let box_name = if open.box_name.is_empty() {
            None
        } else {
            let name = BoxName::new(&open.box_name).map_err(|_| invalid())?;
            if !name.is_managed() {
                return Err(invalid());
            }
            Some(open.box_name)
        };
        let target = match open.target.and_then(|t| t.target) {
            None | Some(shell_target::Target::BoxHome(_)) => TargetKind::BoxHome,
            Some(shell_target::Target::Job(job)) => {
                if !job_id_ok(&job.job_id) {
                    return Err(invalid());
                }
                TargetKind::Job(job.job_id)
            }
            Some(shell_target::Target::LoginToken(token)) => {
                if open.as_admin {
                    return Err(invalid());
                }
                TargetKind::LoginToken(LoginName::new(&token.login).map_err(|_| invalid())?)
            }
            Some(shell_target::Target::LoginDerive(derive)) => {
                if open.as_admin {
                    return Err(invalid());
                }
                TargetKind::LoginDerive(LoginName::new(&derive.login).map_err(|_| invalid())?)
            }
            Some(shell_target::Target::LoginRemove(_)) => return Err(invalid()),
            Some(shell_target::Target::LoginInstall(install)) => {
                if open.as_admin {
                    return Err(invalid());
                }
                TargetKind::LoginInstall(LoginName::new(&install.login).map_err(|_| invalid())?)
            }
        };
        if !dimension(open.cols) || !dimension(open.rows) || !client_kind_ok(&open.client_kind) {
            return Err(invalid());
        }
        Ok(Self {
            box_name,
            target,
            cols: open.cols,
            rows: open.rows,
            as_admin: open.as_admin,
            client_kind: open.client_kind,
        })
    }
}

#[derive(Debug)]
struct Refused {
    box_id: i64,
    as_admin: bool,
    client_kind: String,
}

#[derive(Debug)]
struct Denied {
    status: Status,
    audit: Option<Refused>,
}

impl From<Status> for Denied {
    fn from(status: Status) -> Self {
        Self {
            status,
            audit: None,
        }
    }
}

#[derive(Debug)]
struct Plan {
    user_id: i64,
    box_id: i64,
    box_name: String,
    open: Open,
    admin_override: bool,
}

impl Plan {
    fn wire_target(&self) -> ShellTarget {
        ShellTarget {
            target: Some(match &self.open.target {
                TargetKind::BoxHome => shell_target::Target::BoxHome(ShellBoxHome {}),
                TargetKind::Job(id) => {
                    shell_target::Target::Job(ShellJobTarget { job_id: id.clone() })
                }
                TargetKind::LoginToken(login) => {
                    shell_target::Target::LoginToken(ShellLoginToken {
                        login: login.as_str().to_owned(),
                    })
                }
                TargetKind::LoginDerive(login) => {
                    shell_target::Target::LoginDerive(ShellLoginDerive {
                        login: login.as_str().to_owned(),
                    })
                }
                TargetKind::LoginInstall(login) => {
                    shell_target::Target::LoginInstall(ShellLoginInstall {
                        login: login.as_str().to_owned(),
                    })
                }
            }),
        }
    }
}

type RelayItem = Result<ShellRelayFrame, Status>;
type TargetRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
);
type ServerItem = Result<ShellServerFrame, Status>;

enum BoxEvent {
    Data(Vec<u8>),
    Ended(ShellEnded),
    Refused,
}

struct BoxSide {
    id: u64,
    to_box: mpsc::Sender<RelayItem>,
    from_box: mpsc::Receiver<BoxEvent>,
}

#[derive(Default)]
struct HubState {
    active: HashSet<String>,
    offers: HashMap<String, BoxSide>,
}

struct Hub {
    state: Mutex<HubState>,
    changed: watch::Sender<u64>,
    next_offer: AtomicU64,
}

impl Hub {
    fn new() -> Self {
        Self {
            state: Mutex::new(HubState::default()),
            changed: watch::channel(0).0,
            next_offer: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn claim(self: &Arc<Self>, box_name: &str) -> Option<SessionGuard> {
        self.lock()
            .active
            .insert(box_name.to_owned())
            .then(|| SessionGuard {
                hub: Arc::clone(self),
                box_name: box_name.to_owned(),
            })
    }

    fn offer(
        self: &Arc<Self>,
        box_name: &str,
        to_box: mpsc::Sender<RelayItem>,
        from_box: mpsc::Receiver<BoxEvent>,
    ) {
        let id = self.next_offer.fetch_add(1, Ordering::Relaxed);
        let closed = to_box.clone();
        self.lock().offers.insert(
            box_name.to_owned(),
            BoxSide {
                id,
                to_box,
                from_box,
            },
        );
        self.changed.send_modify(|version| *version += 1);
        let hub = Arc::clone(self);
        let name = box_name.to_owned();
        tokio::spawn(async move {
            closed.closed().await;
            let mut state = hub.lock();
            if state.offers.get(&name).is_some_and(|side| side.id == id) {
                state.offers.remove(&name);
            }
        });
    }

    fn take(&self, box_name: &str) -> Option<BoxSide> {
        let side = self.lock().offers.remove(box_name)?;
        (!side.to_box.is_closed()).then_some(side)
    }
}

struct SessionGuard {
    hub: Arc<Hub>,
    box_name: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.hub.lock().active.remove(&self.box_name);
    }
}

struct Waiting {
    global: usize,
    per_user: HashMap<i64, usize>,
}

struct OpenGate {
    opens_per_user: usize,
    window: Duration,
    waiting_per_user: usize,
    waiting_global: usize,
    opens: Mutex<HashMap<i64, VecDeque<Instant>>>,
    waiting: Mutex<Waiting>,
}

struct WaitSlot {
    gate: Arc<OpenGate>,
    user: i64,
}

impl Drop for WaitSlot {
    fn drop(&mut self) {
        let mut waiting = self
            .gate
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        waiting.global = waiting.global.saturating_sub(1);
        if let Some(count) = waiting.per_user.get_mut(&self.user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                waiting.per_user.remove(&self.user);
            }
        }
    }
}

impl OpenGate {
    fn new(limits: &ShellLimits) -> Arc<Self> {
        Arc::new(Self {
            opens_per_user: limits.opens_per_user,
            window: limits.open_window,
            waiting_per_user: limits.waiting_per_user,
            waiting_global: limits.waiting_global,
            opens: Mutex::new(HashMap::new()),
            waiting: Mutex::new(Waiting {
                global: 0,
                per_user: HashMap::new(),
            }),
        })
    }

    fn spend(&self, opens: &mut HashMap<i64, VecDeque<Instant>>, user: i64, now: Instant) -> bool {
        opens.retain(|_, queue| {
            while queue
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= self.window)
            {
                queue.pop_front();
            }
            !queue.is_empty()
        });
        let queue = opens.entry(user).or_default();
        if queue.len() >= self.opens_per_user {
            return false;
        }
        queue.push_back(now);
        true
    }

    fn admit(self: &Arc<Self>, user: i64) -> Result<WaitSlot, Status> {
        let limited = || Status::resource_exhausted(SHELL_RATE_LIMITED);
        let now = Instant::now();
        let spent = self.spend(
            &mut self.opens.lock().unwrap_or_else(PoisonError::into_inner),
            user,
            now,
        );
        if !spent {
            return Err(limited());
        }
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = waiting.per_user.get(&user).copied().unwrap_or(0);
        if waiting.global >= self.waiting_global || mine >= self.waiting_per_user {
            return Err(limited());
        }
        waiting.global += 1;
        waiting.per_user.insert(user, mine + 1);
        drop(waiting);
        Ok(WaitSlot {
            gate: Arc::clone(self),
            user,
        })
    }
}

struct RateWindow {
    max: usize,
    window: Duration,
    started: Instant,
    count: usize,
}

impl RateWindow {
    fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            started: Instant::now(),
            count: 0,
        }
    }

    fn admit(&mut self) -> bool {
        let now = Instant::now();
        if now.saturating_duration_since(self.started) >= self.window {
            self.started = now;
            self.count = 0;
        }
        self.count += 1;
        self.count <= self.max
    }
}

#[derive(Default)]
struct Counts {
    to_box: u64,
    from_box: u64,
}

fn count(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

fn db_count(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

async fn pump(mut inbound: Streaming<ShellBoxFrame>, events: mpsc::Sender<BoxEvent>, max: usize) {
    loop {
        let event = match inbound.message().await {
            Ok(Some(ShellBoxFrame {
                frame: Some(shell_box_frame::Frame::Data(data)),
            })) if data.len() <= max => BoxEvent::Data(data),
            Ok(Some(ShellBoxFrame {
                frame: Some(shell_box_frame::Frame::Ended(ended)),
            })) => BoxEvent::Ended(ended),
            Ok(Some(_)) => BoxEvent::Refused,
            Ok(None) | Err(_) => return,
        };
        let last = !matches!(event, BoxEvent::Data(_));
        if events.send(event).await.is_err() || last {
            return;
        }
    }
}

async fn send_final(out: &mpsc::Sender<ServerItem>, frame: ServerItem, bound: Duration) -> bool {
    timeout(bound, out.send(frame))
        .await
        .is_ok_and(|sent| sent.is_ok())
}

/// Closes every `shell_session` row still open, as `server_stopped`, and returns how many.
///
/// Run it at startup before the listeners bind: a row is open only while a relay task of this
/// process owns it, so every open row at that point belongs to a process that died.
///
/// # Errors
///
/// Returns the database error.
pub async fn close_open_sessions(pool: &PgPool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(CLOSE_OPEN).execute(pool).await?.rows_affected())
}

/// The shell backend: the pool, the injected limits and the [`Hub`] of waiting box streams.
#[derive(Clone)]
pub(super) struct ShellRelay {
    pool: PgPool,
    limits: ShellLimits,
    hub: Arc<Hub>,
    gate: Arc<OpenGate>,
}

impl fmt::Debug for ShellRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellRelay").finish_non_exhaustive()
    }
}

struct BoxRow {
    id: i64,
    name: String,
    owner: i64,
    state: String,
}

fn store_failed(_: sqlx::Error) -> Status {
    Status::internal(SHELL_STORE_FAILED)
}

impl ShellRelay {
    pub(super) fn new(pool: PgPool, limits: ShellLimits) -> Self {
        Self {
            pool,
            limits,
            hub: Arc::new(Hub::new()),
            gate: OpenGate::new(&limits),
        }
    }

    async fn read_open(&self, inbound: &mut Streaming<ShellClientFrame>) -> Result<Open, Status> {
        let first = timeout(self.limits.pairing_expiry, inbound.message())
            .await
            .map_err(|_| Status::deadline_exceeded(SHELL_FIRST_FRAME_LATE))?
            .map_err(|_| Status::invalid_argument(SHELL_OPEN_INVALID))?;
        match first {
            Some(ShellClientFrame {
                frame: Some(shell_client_frame::Frame::Open(open)),
            }) => Open::parse(open),
            _ => Err(Status::invalid_argument(SHELL_OPEN_INVALID)),
        }
    }

    async fn find_box(
        conn: &mut PgConnection,
        caller: Caller,
        open: &Open,
    ) -> Result<BoxRow, Status> {
        type Found = (i64, String, i64, String);
        let found = |(id, name, owner, state): Found| BoxRow {
            id,
            name,
            owner,
            state,
        };
        match &open.box_name {
            None => {
                let mut rows: Vec<Found> = sqlx::query_as(FIND_OWN_BOX)
                    .bind(caller.user_id)
                    .fetch_all(conn)
                    .await
                    .map_err(store_failed)?;
                match rows.len() {
                    0 => Err(Status::not_found(SHELL_NO_BOX)),
                    1 => rows
                        .pop()
                        .map(found)
                        .ok_or_else(|| Status::not_found(SHELL_NO_BOX)),
                    _ => Err(Status::invalid_argument(
                        fleet_core::box_name_required_text(rows.iter().map(|row| row.1.as_str())),
                    )),
                }
            }
            Some(name) => sqlx::query_as(FIND_BOX)
                .bind(name)
                .fetch_optional(conn)
                .await
                .map_err(store_failed)?
                .map(found)
                .ok_or_else(|| Status::permission_denied(SHELL_NOT_PERMITTED)),
        }
    }

    /// Authorises `open` for `caller` on `tx`. The caller's user row and the box row are read
    /// `FOR SHARE`, and a Job target also locks the Job row. The locks last until the caller
    /// commits or drops `tx`. The caller's `is_admin` comes from the locked row, not from the
    /// token. A denial for a box that exists carries the box id so the caller can audit it.
    async fn authorise(
        tx: &mut Transaction<'_, Postgres>,
        caller: Caller,
        open: Open,
    ) -> Result<Plan, Denied> {
        let is_admin: bool = sqlx::query_scalar(FIND_CALLER)
            .bind(caller.user_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(store_failed)?
            .ok_or_else(|| Status::permission_denied(SHELL_NEEDS_USER_TOKEN))?;
        let refused = |row: &BoxRow| Refused {
            box_id: row.id,
            as_admin: open.as_admin,
            client_kind: open.client_kind.clone(),
        };
        if open.as_admin && !is_admin {
            let audit = Self::find_box(tx, caller, &open).await.ok();
            return Err(Denied {
                audit: audit.as_ref().map(refused),
                status: Status::permission_denied(ADMIN_REQUIRED),
            });
        }
        let row = Self::find_box(tx, caller, &open).await?;
        let owner = row.owner == caller.user_id;
        if !owner && !open.as_admin {
            return Err(Denied {
                audit: Some(refused(&row)),
                status: Status::permission_denied(SHELL_NOT_PERMITTED),
            });
        }
        if row.state != "ready" {
            return Err(Status::failed_precondition(SHELL_BOX_NOT_READY).into());
        }
        if let TargetKind::Job(job_id) = &open.target {
            let running: Option<i32> = sqlx::query_scalar(FIND_JOB)
                .bind(job_id)
                .bind(&row.name)
                .bind(row.owner)
                .bind(caller.user_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(store_failed)?;
            if running.is_none() {
                return Err(Status::not_found(SHELL_NO_JOB).into());
            }
        }
        Ok(Plan {
            user_id: caller.user_id,
            box_id: row.id,
            box_name: row.name,
            admin_override: !owner,
            open,
        })
    }

    async fn record_refused(&self, user: i64, refused: &Refused) {
        let written = sqlx::query(START_REFUSED)
            .bind(user)
            .bind(refused.box_id)
            .bind(&refused.client_kind)
            .bind(refused.as_admin)
            .execute(&self.pool)
            .await;
        if written.is_err() {
            tracing::error!(user, "refused shell open not recorded");
        }
    }

    async fn still_admin(&self, user: i64) -> bool {
        let read = sqlx::query_scalar::<_, bool>(IS_ADMIN)
            .bind(user)
            .fetch_optional(&self.pool);
        matches!(
            timeout(ADMIN_RECHECK_QUERY_BOUND, read).await,
            Ok(Ok(Some(true)))
        )
    }

    async fn record_start(tx: &mut Transaction<'_, Postgres>, plan: &Plan) -> Result<i64, Status> {
        let (kind, job) = match &plan.open.target {
            TargetKind::BoxHome
            | TargetKind::LoginToken(_)
            | TargetKind::LoginDerive(_)
            | TargetKind::LoginInstall(_) => ("box", None),
            TargetKind::Job(id) => ("job", Some(id.as_str())),
        };
        let session = sqlx::query_scalar(START)
            .bind(plan.user_id)
            .bind(plan.box_id)
            .bind(kind)
            .bind(job)
            .bind(&plan.open.client_kind)
            .bind(plan.admin_override)
            .fetch_one(&mut **tx)
            .await
            .map_err(store_failed)?;
        if let TargetKind::LoginToken(login) = &plan.open.target {
            crate::cred::logins::Logins::mark_token(tx, plan.user_id, login)
                .await
                .map_err(|_| Status::internal(SHELL_STORE_FAILED))?;
        }
        Ok(session)
    }

    async fn record_end(&self, session: i64, reason: EndReason, counts: &Counts) {
        for attempt in 1..=END_ATTEMPTS {
            let closed = sqlx::query(END)
                .bind(session)
                .bind(reason.db())
                .bind(db_count(counts.to_box))
                .bind(db_count(counts.from_box))
                .execute(&self.pool)
                .await;
            if closed.is_ok() {
                return;
            }
            if attempt < END_ATTEMPTS {
                sleep(END_BACKOFF * attempt).await;
            }
        }
        tracing::error!(session, "shell session row not closed");
    }

    async fn pair(
        &self,
        box_name: &str,
        deadline: Instant,
        client: &mut Streaming<ShellClientFrame>,
    ) -> Result<BoxSide, EndReason> {
        let mut changes = self.hub.changed.subscribe();
        loop {
            if let Some(side) = self.hub.take(box_name) {
                return Ok(side);
            }
            tokio::select! {
                () = sleep_until(deadline) => return Err(EndReason::PairingExpired),
                signal = changes.changed() => {
                    if signal.is_err() {
                        return Err(EndReason::BoxGone);
                    }
                }
                frame = client.message() => {
                    return Err(match frame {
                        Ok(Some(_)) => EndReason::Refused,
                        Ok(None) | Err(_) => EndReason::ClientClosed,
                    });
                }
            }
        }
    }

    fn admit(
        &self,
        frame: ShellClientFrame,
        counts: &mut Counts,
        rate: &mut RateWindow,
    ) -> Result<ShellRelayFrame, EndReason> {
        let item = match frame.frame {
            Some(shell_client_frame::Frame::Data(data)) => {
                if data.len() > self.limits.frame_max || !rate.admit() {
                    return Err(EndReason::Refused);
                }
                counts.to_box = counts.to_box.saturating_add(count(data.len()));
                shell_relay_frame::Frame::Data(data)
            }
            Some(shell_client_frame::Frame::Resize(ShellResize { cols, rows })) => {
                if !dimension(cols) || !dimension(rows) || !rate.admit() {
                    return Err(EndReason::Refused);
                }
                shell_relay_frame::Frame::Resize(ShellResize { cols, rows })
            }
            Some(shell_client_frame::Frame::Open(_)) | None => return Err(EndReason::Refused),
        };
        Ok(ShellRelayFrame { frame: Some(item) })
    }

    async fn drive(
        &self,
        plan: &Plan,
        client: &mut Streaming<ShellClientFrame>,
        out: &mpsc::Sender<ServerItem>,
        counts: &mut Counts,
    ) -> (EndReason, Option<i32>) {
        let limits = self.limits;
        let started = Instant::now();
        let hard_at = started + limits.hard;
        let mut side = match self
            .pair(&plan.box_name, started + limits.pairing_expiry, client)
            .await
        {
            Ok(side) => side,
            Err(reason) => return (reason, None),
        };
        let start = ShellRelayFrame {
            frame: Some(shell_relay_frame::Frame::Start(ShellStart {
                target: Some(plan.wire_target()),
                cols: plan.open.cols,
                rows: plan.open.rows,
            })),
        };
        if side.to_box.send(Ok(start)).await.is_err() {
            return (EndReason::BoxGone, None);
        }
        let opened = ShellServerFrame {
            frame: Some(shell_server_frame::Frame::Opened(ShellOpened {})),
        };
        if out.send(Ok(opened)).await.is_err() {
            return (EndReason::ClientClosed, None);
        }
        let mut idle_at = Instant::now() + limits.idle;
        let mut rate = RateWindow::new(limits.rate_frames, limits.rate_window);
        let mut recheck = interval_at(Instant::now() + limits.admin_recheck, limits.admin_recheck);
        let mut to_box: Option<ShellRelayFrame> = None;
        let mut to_client: Option<ShellServerFrame> = None;
        let outcome = loop {
            let (by, lapsed) = if hard_at <= idle_at {
                (hard_at, EndReason::HardLimit)
            } else {
                (idle_at, EndReason::Idle)
            };
            tokio::select! {
                () = sleep_until(by) => break (lapsed, None),
                reserved = side.to_box.reserve(), if to_box.is_some() => match reserved {
                    Ok(permit) => {
                        if let Some(frame) = to_box.take() {
                            permit.send(Ok(frame));
                        }
                    }
                    Err(_) => break (EndReason::BoxGone, None),
                },
                reserved = out.reserve(), if to_client.is_some() => match reserved {
                    Ok(permit) => {
                        if let Some(frame) = to_client.take() {
                            permit.send(Ok(frame));
                        }
                    }
                    Err(_) => break (EndReason::ClientClosed, None),
                },
                frame = client.message(), if to_box.is_none() => match frame {
                    Ok(Some(frame)) => {
                        idle_at = Instant::now() + limits.idle;
                        match self.admit(frame, counts, &mut rate) {
                            Ok(item) => to_box = Some(item),
                            Err(reason) => break (reason, None),
                        }
                    }
                    Ok(None) | Err(_) => break (EndReason::ClientClosed, None),
                },
                event = side.from_box.recv(), if to_client.is_none() => match event {
                    Some(BoxEvent::Data(data)) => {
                        idle_at = Instant::now() + limits.idle;
                        counts.from_box = counts.from_box.saturating_add(count(data.len()));
                        to_client = Some(ShellServerFrame {
                            frame: Some(shell_server_frame::Frame::Data(data)),
                        });
                    }
                    Some(BoxEvent::Ended(ended)) => {
                        break (EndReason::of_box(ended.reason), ended.exit_code);
                    }
                    Some(BoxEvent::Refused) => break (EndReason::Refused, None),
                    None => break (EndReason::BoxGone, None),
                },
                _ = recheck.tick(), if plan.admin_override => {
                    if !self.still_admin(plan.user_id).await {
                        break (EndReason::Refused, None);
                    }
                }
            }
        };
        let close = ShellRelayFrame {
            frame: Some(shell_relay_frame::Frame::Close(ShellEnded {
                reason: outcome.0.wire().into(),
                exit_code: None,
            })),
        };
        let _ = side.to_box.try_send(Ok(close));
        outcome
    }

    async fn run(
        self,
        session: i64,
        plan: Plan,
        guard: SessionGuard,
        mut client: Streaming<ShellClientFrame>,
        out: mpsc::Sender<ServerItem>,
    ) {
        let mut counts = Counts::default();
        let opened_at = Instant::now();
        let login = match &plan.open.target {
            TargetKind::LoginToken(login) => Some(login.clone()),
            TargetKind::BoxHome
            | TargetKind::Job(_)
            | TargetKind::LoginDerive(_)
            | TargetKind::LoginInstall(_) => None,
        };
        if let Some(login) = &login {
            tracing::info!(
                session,
                login = login.as_str(),
                box_name = plan.box_name.as_str(),
                "login token session open"
            );
        }
        let (reason, exit_code) = self.drive(&plan, &mut client, &out, &mut counts).await;
        self.record_end(session, reason, &counts).await;
        if let Some(login) = &login {
            tracing::info!(
                session,
                login = login.as_str(),
                box_name = plan.box_name.as_str(),
                reason = reason.db(),
                bytes_to_box = counts.to_box,
                bytes_from_box = counts.from_box,
                duration_ms = u64::try_from(opened_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                "login token session closed"
            );
        }
        drop(guard);
        let ended = ShellServerFrame {
            frame: Some(shell_server_frame::Frame::Ended(ShellEnded {
                reason: reason.wire().into(),
                exit_code,
            })),
        };
        send_final(&out, Ok(ended), self.limits.end_send).await;
    }

    async fn serve(
        &self,
        bound: BoxCaller,
        mut inbound: Streaming<ShellBoxFrame>,
    ) -> Result<BoxStream<ShellRelayFrame>, Status> {
        let first = timeout(self.limits.pairing_expiry, inbound.message())
            .await
            .map_err(|_| Status::deadline_exceeded(SHELL_FIRST_FRAME_LATE))?
            .map_err(|_| Status::invalid_argument(SHELL_READY_INVALID))?;
        if !matches!(
            first,
            Some(ShellBoxFrame {
                frame: Some(shell_box_frame::Frame::Ready(_)),
            })
        ) {
            return Err(Status::invalid_argument(SHELL_READY_INVALID));
        }
        let serving: Option<i64> = sqlx::query_scalar(FIND_SERVING_BOX)
            .bind(&bound.box_name)
            .bind(bound.user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(store_failed)?;
        if serving.is_none() {
            return Err(Status::permission_denied(SHELL_BOX_TOKEN_REQUIRED));
        }
        let (to_box, relay) = mpsc::channel(CHANNEL_DEPTH);
        let (events, from_box) = mpsc::channel(CHANNEL_DEPTH);
        tokio::spawn(pump(inbound, events, self.limits.frame_max));
        self.hub.offer(&bound.box_name, to_box, from_box);
        Ok(Box::pin(ReceiverStream::new(relay)))
    }

    async fn audit_listing(&self, user: i64) -> Result<(), Status> {
        let mut tx = self.pool.begin().await.map_err(store_failed)?;
        let actor: Option<(String, bool)> = sqlx::query_as(LIST_ACTOR)
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(store_failed)?;
        let (username, is_admin) =
            actor.ok_or_else(|| Status::permission_denied(SHELL_NEEDS_USER_TOKEN))?;
        if !is_admin {
            return Err(Status::permission_denied(ADMIN_REQUIRED));
        }
        sqlx::query(AUDIT_LIST)
            .bind(user)
            .bind(username)
            .bind(format!("user:{user}"))
            .execute(&mut *tx)
            .await
            .map_err(store_failed)?;
        tx.commit().await.map_err(store_failed)
    }

    async fn targets(
        &self,
        caller: Caller,
        as_admin: bool,
    ) -> Result<Vec<ShellTargetInfo>, Status> {
        if as_admin {
            self.audit_listing(caller.user_id).await?;
        }
        let rows: Vec<TargetRow> = sqlx::query_as(TARGETS)
            .bind(as_admin)
            .bind(caller.user_id)
            .bind(MAX_TARGET_ROWS)
            .fetch_all(&self.pool)
            .await
            .map_err(store_failed)?;
        let age = |ms: i64| u64::try_from(ms).unwrap_or(0);
        let mut listed = Vec::new();
        let mut previous: Option<String> = None;
        for (box_name, job_id, repo, login, box_age, job_age) in rows {
            if previous.as_deref() != Some(box_name.as_str()) {
                listed.push(ShellTargetInfo {
                    box_name: box_name.clone(),
                    target: Some(ShellTarget {
                        target: Some(shell_target::Target::BoxHome(ShellBoxHome {})),
                    }),
                    repo: String::new(),
                    claude_login: String::new(),
                    age_ms: age(box_age),
                });
                previous = Some(box_name.clone());
            }
            if let Some(job_id) = job_id {
                listed.push(ShellTargetInfo {
                    box_name,
                    target: Some(ShellTarget {
                        target: Some(shell_target::Target::Job(ShellJobTarget { job_id })),
                    }),
                    repo: repo.unwrap_or_default(),
                    claude_login: login.unwrap_or_default(),
                    age_ms: age(job_age),
                });
            }
        }
        Ok(listed)
    }
}

fn user_of<T>(request: &Request<T>) -> Result<Caller, Status> {
    request
        .extensions()
        .get::<Caller>()
        .copied()
        .filter(|_| {
            request.extensions().get::<Credential>() != Some(&Credential::SharedClientToken)
        })
        .ok_or_else(|| Status::permission_denied(SHELL_NEEDS_USER_TOKEN))
}

impl FleetService {
    fn shell(&self) -> Result<&ShellRelay, Status> {
        self.shell
            .as_ref()
            .ok_or_else(|| Status::failed_precondition(SHELL_OFF))
    }

    /// Turns the Box shell on with `limits`. Without it every `FleetBoxShell` RPC answers
    /// `FAILED_PRECONDITION` with [`SHELL_OFF`].
    #[must_use]
    pub fn with_box_shell(mut self, limits: Option<ShellLimits>) -> Self {
        let pool = self.store.pool().clone();
        self.shell = limits.map(|limits| ShellRelay::new(pool, limits));
        self
    }
}

/// The largest message the shell service decodes: a frame payload and the protobuf framing.
pub const SHELL_MESSAGE_MAX: usize = SHELL_FRAME_MAX + MESSAGE_OVERHEAD;

#[tonic::async_trait]
impl FleetBoxShell for FleetService {
    type OpenShellStream = BoxStream<ShellServerFrame>;
    type ServeShellStream = BoxStream<ShellRelayFrame>;

    async fn open_shell(
        &self,
        request: Request<Streaming<ShellClientFrame>>,
    ) -> Result<Response<Self::OpenShellStream>, Status> {
        let relay = self.shell()?.clone();
        let caller = user_of(&request)?;
        let waiting = relay.gate.admit(caller.user_id)?;
        let mut inbound = request.into_inner();
        let open = relay.read_open(&mut inbound).await?;
        drop(waiting);
        let mut tx = relay.pool.begin().await.map_err(store_failed)?;
        let plan = match ShellRelay::authorise(&mut tx, caller, open).await {
            Ok(plan) => plan,
            Err(denied) => {
                drop(tx);
                if let Some(refused) = &denied.audit {
                    relay.record_refused(caller.user_id, refused).await;
                }
                return Err(denied.status);
            }
        };
        let guard = relay
            .hub
            .claim(&plan.box_name)
            .ok_or_else(|| Status::already_exists(SHELL_BUSY))?;
        let session = ShellRelay::record_start(&mut tx, &plan).await?;
        tx.commit().await.map_err(store_failed)?;
        let (out, replies) = mpsc::channel(CHANNEL_DEPTH);
        tokio::spawn(relay.run(session, plan, guard, inbound, out));
        Ok(Response::new(Box::pin(ReceiverStream::new(replies))))
    }

    async fn serve_shell(
        &self,
        request: Request<Streaming<ShellBoxFrame>>,
    ) -> Result<Response<Self::ServeShellStream>, Status> {
        let relay = self.shell()?;
        let bound = request
            .extensions()
            .get::<BoxCaller>()
            .cloned()
            .ok_or_else(|| Status::permission_denied(SHELL_BOX_TOKEN_REQUIRED))?;
        relay
            .serve(bound, request.into_inner())
            .await
            .map(Response::new)
    }

    async fn list_shell_targets(
        &self,
        request: Request<ListShellTargetsRequest>,
    ) -> Result<Response<ListShellTargetsReply>, Status> {
        let relay = self.shell()?;
        let caller = user_of(&request)?;
        let targets = relay.targets(caller, request.get_ref().as_admin).await?;
        Ok(Response::new(ListShellTargetsReply { targets }))
    }
}

#[cfg(test)]
mod tests {
    use fleet_proto::v1::ShellLoginRemove;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);
    const NOT_YET: Duration = Duration::from_millis(500);

    fn open(box_name: &str, job_id: Option<&str>, client_kind: &str, cols: u32) -> ShellOpen {
        ShellOpen {
            box_name: box_name.to_owned(),
            target: job_id.map(|id| ShellTarget {
                target: Some(shell_target::Target::Job(ShellJobTarget {
                    job_id: id.to_owned(),
                })),
            }),
            cols,
            rows: 24,
            as_admin: false,
            client_kind: client_kind.to_owned(),
        }
    }

    #[test]
    fn hostile_open_fields_are_refused_with_the_fixed_text() {
        let long_kind = "a".repeat(MAX_CLIENT_KIND_BYTES + 1);
        let long_box = format!("sbx-{}", "1".repeat(21));
        let long_job = "j".repeat(65);
        let hostile: Vec<ShellOpen> = vec![
            open("sbx-1\r\n", None, "fleet-cli", 80),
            open("sbx-1\n", None, "fleet-cli", 80),
            open("sbx-1\u{85}", None, "fleet-cli", 80),
            open("sbx-1\u{2028}", None, "fleet-cli", 80),
            open("sbx-1@evil", None, "fleet-cli", 80),
            open("sbx-1\\x", None, "fleet-cli", 80),
            open("[::1]", None, "fleet-cli", 80),
            open("sbx-", None, "fleet-cli", 80),
            open(" sbx-1", None, "fleet-cli", 80),
            open("sbx-1 ", None, "fleet-cli", 80),
            open("SBX-1", None, "fleet-cli", 80),
            open("sbx-\u{661}", None, "fleet-cli", 80),
            open("sbx-1/../sbx-2", None, "fleet-cli", 80),
            open("box-one", None, "fleet-cli", 80),
            open(&long_box, None, "fleet-cli", 80),
            open("", Some("job\r\nx"), "fleet-cli", 80),
            open("", Some("job id"), "fleet-cli", 80),
            open("", Some("job/../x"), "fleet-cli", 80),
            open("", Some("-job"), "fleet-cli", 80),
            open("", Some("job.id"), "fleet-cli", 80),
            open("", Some(""), "fleet-cli", 80),
            open("", Some(&long_job), "fleet-cli", 80),
            open("", Some("j\u{2028}"), "fleet-cli", 80),
            open("", None, "", 80),
            open("", None, "Fleet-Cli", 80),
            open("", None, "fleet cli", 80),
            open("", None, "fleet-cli\r\n", 80),
            open("", None, "-fleet", 80),
            open("", None, "f\u{e9}", 80),
            open("", None, &long_kind, 80),
            open("", None, "fleet-cli", 0),
            open("", None, "fleet-cli", MAX_TERMINAL_DIM + 1),
        ];
        for message in hostile {
            let refused = Open::parse(message.clone()).unwrap_err();
            assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{message:?}");
            assert_eq!(refused.message(), SHELL_OPEN_INVALID);
        }
        let accepted = Open::parse(open(
            "sbx-12",
            Some("01J0000000000000000000000A"),
            "fleet-cli",
            80,
        ));
        assert!(accepted.is_ok_and(|parsed| parsed.box_name.as_deref() == Some("sbx-12")));
    }

    fn login_open(target: shell_target::Target, as_admin: bool) -> ShellOpen {
        ShellOpen {
            box_name: String::new(),
            target: Some(ShellTarget {
                target: Some(target),
            }),
            cols: 80,
            rows: 24,
            as_admin,
            client_kind: "fleet-cli".to_owned(),
        }
    }

    fn fanout_targets(login: &str) -> [shell_target::Target; 2] {
        [
            shell_target::Target::LoginDerive(ShellLoginDerive {
                login: login.to_owned(),
            }),
            shell_target::Target::LoginInstall(ShellLoginInstall {
                login: login.to_owned(),
            }),
        ]
    }

    #[test]
    fn fanout_targets_round_trip_through_parse_and_wire() {
        for target in fanout_targets("work") {
            let open = Open::parse(login_open(target.clone(), false)).unwrap();
            let plan = Plan {
                user_id: 1,
                box_id: 1,
                box_name: "sbx-1".to_owned(),
                open,
                admin_override: false,
            };
            assert_eq!(plan.wire_target().target, Some(target));
        }
    }

    #[test]
    fn fanout_targets_refuse_a_bad_login_and_the_admin_override() {
        for target in fanout_targets("Work") {
            let refused = Open::parse(login_open(target, false)).unwrap_err();
            assert_eq!(refused.message(), SHELL_OPEN_INVALID);
        }
        for target in fanout_targets("work") {
            let refused = Open::parse(login_open(target, true)).unwrap_err();
            assert_eq!(refused.message(), SHELL_OPEN_INVALID);
        }
    }

    #[test]
    fn a_client_cannot_open_a_login_remove_session() {
        for as_admin in [false, true] {
            let target = shell_target::Target::LoginRemove(ShellLoginRemove {
                login: "work".to_owned(),
            });
            let refused = Open::parse(login_open(target, as_admin)).unwrap_err();
            assert_eq!(refused.message(), SHELL_OPEN_INVALID);
        }
    }

    #[sqlx::test]
    async fn job_open_holds_the_job_row_until_the_audit_row_commits(pool: PgPool) {
        let owner: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, is_admin) VALUES ('alice', false) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let box_name: String = sqlx::query_scalar(
            "INSERT INTO managed_box (owner_user_id, name, state, ready_at) \
             VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), 'ready', now()) RETURNING name",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, box, user_id) \
             VALUES ('held-job', 'p', 'r', 'main', 'b', false, 'RUNNING', $1, $2)",
        )
        .bind(&box_name)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let caller = Caller {
            user_id: owner,
            is_admin: false,
        };
        let parsed = Open::parse(open("", Some("held-job"), "fleet-cli", 80)).unwrap();
        let mut tx = pool.begin().await.unwrap();
        let plan = ShellRelay::authorise(&mut tx, caller, parsed)
            .await
            .unwrap();
        ShellRelay::record_start(&mut tx, &plan).await.unwrap();
        let other = pool.clone();
        let mut finish = tokio::spawn(async move {
            sqlx::query("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id = 'held-job'")
                .execute(&other)
                .await
        });
        assert!(
            timeout(NOT_YET, &mut finish).await.is_err(),
            "the job left running while the open transaction held its row"
        );
        tx.commit().await.unwrap();
        let done = timeout(WAIT, finish).await.unwrap().unwrap().unwrap();
        assert_eq!(done.rows_affected(), 1);
    }

    #[sqlx::test]
    async fn box_open_holds_the_caller_and_box_rows_until_the_audit_row_commits(pool: PgPool) {
        let owner: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, is_admin) VALUES ('alice', false) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_box (owner_user_id, name, state, ready_at) \
             VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), 'ready', now())",
        )
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let caller = Caller {
            user_id: owner,
            is_admin: false,
        };
        let parsed = Open::parse(open("", None, "fleet-cli", 80)).unwrap();
        let mut tx = pool.begin().await.unwrap();
        let plan = ShellRelay::authorise(&mut tx, caller, parsed)
            .await
            .unwrap();
        ShellRelay::record_start(&mut tx, &plan).await.unwrap();
        let writes = [
            "UPDATE users SET username = 'alice' WHERE username = 'alice'",
            "UPDATE managed_box SET state = 'ready'",
        ];
        let mut pending = Vec::new();
        for write in writes {
            let other = pool.clone();
            pending.push(tokio::spawn(async move {
                sqlx::query(write).execute(&other).await
            }));
        }
        for write in &mut pending {
            assert!(
                timeout(NOT_YET, write).await.is_err(),
                "a row changed while the open transaction held it"
            );
        }
        tx.commit().await.unwrap();
        for write in pending {
            timeout(WAIT, write).await.unwrap().unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn record_end_retries_with_backoff_before_giving_up() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        pool.close().await;
        let relay = ShellRelay::new(pool, ShellLimits::default());
        let started = Instant::now();
        relay
            .record_end(1, EndReason::Idle, &Counts::default())
            .await;
        assert!(started.elapsed() >= END_BACKOFF * 3);
    }

    #[tokio::test]
    async fn an_offer_leaves_the_hub_when_its_relay_stream_closes() {
        let hub = Arc::new(Hub::new());
        let (to_box, relay_end) = mpsc::channel(1);
        let (_events, from_box) = mpsc::channel(1);
        hub.offer("sbx-1", to_box, from_box);
        assert_eq!(hub.lock().offers.len(), 1);
        drop(relay_end);
        timeout(WAIT, async {
            while !hub.lock().offers.is_empty() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_final_frame_send_gives_up_at_its_bound() {
        let (out, _unread) = mpsc::channel::<ServerItem>(1);
        let frame = || Ok(ShellServerFrame { frame: None });
        assert!(send_final(&out, frame(), WAIT).await);
        let started = std::time::Instant::now();
        assert!(!send_final(&out, frame(), Duration::from_millis(100)).await);
        assert!(started.elapsed() < WAIT);
    }
}
