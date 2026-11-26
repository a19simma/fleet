//! Managed Box state (ADR-0088): the `managed_box` table and the validated pod identity a
//! box enrols with (ADR-0089).
//!
//! [`ManagedBoxes`] creates a row for an owner, records the pod the server created, moves the
//! state and reads rows. A user has at most [`MAX_BOXES_PER_USER`] live rows (ADR-0119): the
//! trigger `managed_box_cap` of migration `0077` refuses another under a per-owner advisory
//! lock, so concurrent inserts never pass the cap. The row name is `sbx-<six hex digits>`
//! from [`mint_name`], or a name the owner chose, and `managed_box_name_key` keeps it unique.
//! The integer id stays the key; nothing derives it from the name. The move to `ready` belongs
//! to [`crate::cred::users::Users::enrol_box`] and [`ManagedBoxes::set_state`] refuses it.
//!
//! A `paused` row (ADR-0111) has no pod. It stays live for the cap, so it keeps one of its
//! owner's places, and it holds no slot: [`ManagedBoxes::count_live`] skips it.
//! [`ManagedBoxes::pause`] and [`ManagedBoxes::resume`] own the two moves that change the
//! box's volume clocks, and [`ManagedBoxes::set_state`] refuses both.

use std::fmt;
use std::sync::Arc;

use fleet_core::BoxName;
pub use fleet_core::MAX_BOXES_PER_USER;
use sqlx::PgPool;
use uuid::Uuid;

/// Longest pod name, in bytes: a DNS-1123 subdomain.
pub const MAX_POD_NAME_BYTES: usize = 253;

/// Longest pod UID, in bytes. Kubernetes UIDs are 36-character UUIDs.
pub const MAX_POD_UID_BYTES: usize = 64;

/// Longest retire reason, in bytes.
pub const MAX_RETIRE_REASON_BYTES: usize = 64;

/// Most rows [`ManagedBoxes::live_with_age`] returns. The slot cap keeps the real count far
/// below it.
pub const MAX_LIVE_ROWS: i64 = 1000;

/// Most rows [`ManagedBoxes::list_recent`] returns.
pub const MAX_LISTED_ROWS: i64 = 200;

macro_rules! columns {
    () => {
        "id, owner_user_id, name, pod_name, pod_uid, state, created_at::text, \
         ready_at::text, last_activity_at::text, retire_reason"
    };
}

const INSERT: &str = concat!(
    "INSERT INTO managed_box (owner_user_id, name) VALUES ($1, $2) RETURNING ",
    columns!()
);
const RECORD_POD: &str = concat!(
    "UPDATE managed_box SET pod_name = $2, pod_uid = $3, state = 'starting', \
     starting_at = now(), roll_started_at = NULL, roll_from_uid = NULL, roll_attempts = 0 \
     WHERE id = $1 AND state IN ('requested', 'creating') RETURNING ",
    columns!()
);
const SET_STATE: &str = concat!(
    "UPDATE managed_box SET state = $2, retire_reason = coalesce($3, retire_reason), \
     roll_started_at = NULL, roll_from_uid = NULL, roll_attempts = 0 \
     WHERE id = $1 AND state = ANY($4) RETURNING ",
    columns!()
);
const PAUSE: &str = concat!(
    "UPDATE managed_box SET state = 'paused', pause_deadline_at = NULL \
     WHERE id = $1 AND state = 'ready' AND pause_deadline_at <= now() RETURNING ",
    columns!()
);
const RESUME: &str = concat!(
    "UPDATE managed_box SET state = 'creating' WHERE id = $1 AND state = 'paused' RETURNING ",
    columns!()
);
const ROLL_LOCK: &str = "SELECT id FROM managed_box WHERE id = $1 AND state = 'ready' FOR UPDATE";
const ROLL: &str = concat!(
    "UPDATE managed_box SET state = 'creating', roll_from_uid = pod_uid, pod_name = NULL, \
     pod_uid = NULL, pause_deadline_at = NULL, roll_started_at = now(), roll_attempts = 0 \
     WHERE id = $1 AND state = 'ready' RETURNING ",
    columns!()
);
const ROLLS: &str = "SELECT id, roll_from_uid, roll_attempts, \
     extract(epoch FROM now() - roll_started_at)::bigint FROM managed_box \
     WHERE state = 'creating' AND roll_started_at IS NOT NULL";
const ROLL_ATTEMPT: &str = "UPDATE managed_box SET roll_attempts = roll_attempts + 1 \
     WHERE id = $1 AND state = 'creating' AND roll_started_at IS NOT NULL \
     RETURNING roll_attempts";

/// The statement behind [`ManagedBoxes::begin_roll`] and the roll check of the reconciler: a
/// queued or running Job on the box, or an open shell, keeps the box on its image.
pub(crate) const ROLL_BLOCKED: &str = "\
SELECT EXISTS (SELECT 1 FROM managed_box b JOIN jobs j ON j.box = b.name \
AND j.user_id = b.owner_user_id AND j.state IN ('QUEUED', 'RUNNING') WHERE b.id = $1) \
OR EXISTS (SELECT 1 FROM shell_session s WHERE s.managed_box_id = $1 AND s.ended_at IS NULL)";

/// A box in the middle of an image roll (ADR-0130), read from the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollState {
    /// Row id.
    pub id: i64,
    /// The UID of the pod the roll replaces.
    pub from_uid: Option<String>,
    /// Failed or deferred attempts to create the new pod.
    pub attempts: i32,
    /// Seconds since the roll began.
    pub age_secs: i64,
}
const GET: &str = concat!("SELECT ", columns!(), " FROM managed_box WHERE id = $1");
const LIST_FOR_OWNER: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM managed_box WHERE owner_user_id = $1 ORDER BY id"
);
const LIVE_FOR_OWNER: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM managed_box WHERE owner_user_id = $1 \
     AND state NOT IN ('gone', 'failed_start', 'lost') ORDER BY id"
);

const COUNT_LIVE: &str = "SELECT count(*) FROM managed_box \
     WHERE state NOT IN ('paused', 'gone', 'failed_start', 'lost')";
const LIVE_WITH_AGE: &str = concat!(
    "SELECT ",
    columns!(),
    ", extract(epoch FROM now() - coalesce(starting_at, created_at))::bigint FROM managed_box \
     WHERE state NOT IN ('gone', 'failed_start', 'lost') ORDER BY id LIMIT $1"
);
const LIST_RECENT: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM managed_box ORDER BY id DESC LIMIT $1"
);
const CLOSE_NAME_TOKENS: &str = "\
UPDATE box_tokens SET revoked_at = least(now(), expires_at) \
WHERE box_name = $1 AND revoked_at IS NULL RETURNING id, user_id, expires_at <= now()";
const AUDIT_TOKEN_CLOSE: &str =
    "INSERT INTO box_token_audit (token_id, user_id, box_name, action) VALUES ($1, $2, $3, $4)";

/// The outcome of [`ManagedBoxes::pick_live`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LivePick {
    /// The box the request means.
    One(ManagedBox),
    /// No name was given and the owner has no live box.
    NoBox,
    /// No name was given and the owner has several live boxes, listed oldest first.
    Several(Vec<String>),
    /// A name was given and the owner has no live box of that name.
    Unknown,
}

/// Why a pod name, pod UID or retire reason was refused. It carries none of the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedBoxValueError {
    /// The pod name is empty, longer than [`MAX_POD_NAME_BYTES`], holds a byte outside
    /// lowercase letters, digits, `-` and `.`, or starts or ends with `-` or `.`.
    PodName,
    /// The pod UID is empty, longer than [`MAX_POD_UID_BYTES`] or holds a byte outside ASCII
    /// letters, digits and `-`.
    PodUid,
    /// The retire reason is empty, longer than [`MAX_RETIRE_REASON_BYTES`] or holds a byte
    /// outside lowercase letters and `_`.
    RetireReason,
}

impl ManagedBoxValueError {
    /// A fixed reason for logs and tests.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::PodName => "invalid pod name",
            Self::PodUid => "invalid pod uid",
            Self::RetireReason => "invalid retire reason",
        }
    }
}

impl fmt::Display for ManagedBoxValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for ManagedBoxValueError {}

/// A validated pod name: a DNS-1123 subdomain of at most [`MAX_POD_NAME_BYTES`] bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodName(String);

impl PodName {
    /// Validates a pod name.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxValueError::PodName`].
    pub fn new(raw: &str) -> Result<Self, ManagedBoxValueError> {
        let edge = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        let bytes = raw.as_bytes();
        if bytes.len() > MAX_POD_NAME_BYTES
            || !edge(bytes.first())
            || !edge(bytes.last())
            || !bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        {
            return Err(ManagedBoxValueError::PodName);
        }
        Ok(Self(raw.to_owned()))
    }

    /// The pod name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A validated pod UID: 1 to [`MAX_POD_UID_BYTES`] ASCII letters, digits and `-`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodUid(String);

impl PodUid {
    /// Validates a pod UID.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxValueError::PodUid`].
    pub fn new(raw: &str) -> Result<Self, ManagedBoxValueError> {
        if raw.is_empty()
            || raw.len() > MAX_POD_UID_BYTES
            || !raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(ManagedBoxValueError::PodUid);
        }
        Ok(Self(raw.to_owned()))
    }

    /// The pod UID.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A validated retire reason: 1 to [`MAX_RETIRE_REASON_BYTES`] lowercase letters and `_`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetireReason(String);

impl RetireReason {
    /// Validates a retire reason.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxValueError::RetireReason`].
    pub fn new(raw: &str) -> Result<Self, ManagedBoxValueError> {
        if raw.is_empty()
            || raw.len() > MAX_RETIRE_REASON_BYTES
            || !raw.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        {
            return Err(ManagedBoxValueError::RetireReason);
        }
        Ok(Self(raw.to_owned()))
    }

    /// The retire reason.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where a Managed Box is in its life (ADR-0088).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedBoxState {
    /// The row exists and no pod does.
    Requested,
    /// The server is creating the pod.
    Creating,
    /// The pod exists and has not enrolled.
    Starting,
    /// The pod enrolled and serves its owner's queue.
    Ready,
    /// The box is retiring.
    Draining,
    /// The pod is deleted and the row waits for its owner's next job or answer (ADR-0111). The
    /// row stays live for the unique index and holds no slot.
    Paused,
    /// The pod is deleted.
    Gone,
    /// The pod never enrolled.
    FailedStart,
    /// The pod vanished without a retire.
    Lost,
}

impl ManagedBoxState {
    /// Every state.
    pub const ALL: [Self; 9] = [
        Self::Requested,
        Self::Creating,
        Self::Starting,
        Self::Ready,
        Self::Draining,
        Self::Paused,
        Self::Gone,
        Self::FailedStart,
        Self::Lost,
    ];

    /// The text the `state` column holds.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Creating => "creating",
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Draining => "draining",
            Self::Paused => "paused",
            Self::Gone => "gone",
            Self::FailedStart => "failed_start",
            Self::Lost => "lost",
        }
    }

    /// Parses the `state` column text.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == raw)
    }

    /// Whether the box is over: `gone`, `failed_start` or `lost`. A terminal row frees one of
    /// its owner's places.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Gone | Self::FailedStart | Self::Lost)
    }

    /// Whether the state machine has an edge from `self` to `to`.
    ///
    /// [`ManagedBoxes::set_state`] allows every edge except three: `ready` to `paused`,
    /// `paused` to `creating` and `ready` to `creating`, which [`ManagedBoxes::pause`],
    /// [`ManagedBoxes::resume`] and [`ManagedBoxes::begin_roll`] own because they change the
    /// box's volume clocks or its tokens. `ready` and `requested` are never
    /// `set_state` targets: enrolment owns the first and creation the second.
    pub const fn can_move_to(self, to: Self) -> bool {
        use ManagedBoxState::{
            Creating, Draining, FailedStart, Gone, Lost, Paused, Ready, Requested, Starting,
        };
        matches!(
            (self, to),
            (Requested, Creating | FailedStart | Gone)
                | (Creating, Starting | FailedStart | Gone | Lost)
                | (Starting, FailedStart | Draining | Gone | Lost)
                | (Ready, Draining | Paused | Creating | Gone | Lost)
                | (Paused, Creating | Gone)
                | (Draining, Gone | Lost)
        )
    }
}

/// Why a Managed Box operation failed. Messages are fixed text.
#[derive(Debug)]
pub enum ManagedBoxError {
    /// No user has the owner id.
    NoSuchOwner,
    /// The owner already has [`MAX_BOXES_PER_USER`] live Managed Boxes.
    OwnerHasLiveBox,
    /// Another box already has the chosen name, or every generated name clashed.
    NameTaken,
    /// No Managed Box has the id.
    NoSuchBox,
    /// The row is not in a state the operation moves from, or the target is not allowed.
    BadTransition,
    /// Another row already records this pod UID.
    PodUidTaken,
    /// The database failed.
    Db(sqlx::Error),
}

impl fmt::Display for ManagedBoxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoSuchOwner => "no such user",
            Self::OwnerHasLiveBox => "the user has the most managed boxes allowed",
            Self::NameTaken => "the box name is taken",
            Self::NoSuchBox => "no such managed box",
            Self::BadTransition => "managed box state change refused",
            Self::PodUidTaken => "pod uid already recorded",
            Self::Db(_) => "managed box database error",
        })
    }
}

impl std::error::Error for ManagedBoxError {}

impl From<sqlx::Error> for ManagedBoxError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// One `managed_box` row. Times are as Postgres renders them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedBox {
    /// Row id.
    pub id: i64,
    /// The user the box serves.
    pub owner_user_id: i64,
    /// The box name: generated `sbx-<hex>`, chosen by the owner, or an older `sbx-<id>`.
    pub name: BoxName,
    /// The pod the server created, once recorded.
    pub pod_name: Option<String>,
    /// The UID of that pod, once recorded.
    pub pod_uid: Option<String>,
    /// The state.
    pub state: ManagedBoxState,
    /// Creation time.
    pub created_at: String,
    /// When the box first enrolled.
    pub ready_at: Option<String>,
    /// The last activity time.
    pub last_activity_at: String,
    /// Why the box retired, once it did.
    pub retire_reason: Option<String>,
}

type Row = (
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
);

type AgedRow = (
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    i64,
);

async fn close_tokens(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &BoxName,
) -> Result<u64, ManagedBoxError> {
    let closed: Vec<(i64, i64, bool)> = sqlx::query_as(CLOSE_NAME_TOKENS)
        .bind(name.as_str())
        .fetch_all(&mut **tx)
        .await?;
    for (id, user_id, expired) in &closed {
        sqlx::query(AUDIT_TOKEN_CLOSE)
            .bind(id)
            .bind(user_id)
            .bind(name.as_str())
            .bind(if *expired { "expired" } else { "revoke" })
            .execute(&mut **tx)
            .await?;
    }
    Ok(u64::try_from(closed.len()).unwrap_or(u64::MAX))
}

fn set_state_sources(to: ManagedBoxState) -> Vec<&'static str> {
    if to == ManagedBoxState::Paused {
        return Vec::new();
    }
    ManagedBoxState::ALL
        .into_iter()
        .filter(|s| s.can_move_to(to))
        .filter(|s| {
            !(matches!(*s, ManagedBoxState::Paused | ManagedBoxState::Ready)
                && to == ManagedBoxState::Creating)
        })
        .map(ManagedBoxState::as_str)
        .collect()
}

fn row(r: Row) -> Result<ManagedBox, ManagedBoxError> {
    let (
        id,
        owner_user_id,
        name,
        pod_name,
        pod_uid,
        state,
        created_at,
        ready_at,
        last_activity_at,
        retire_reason,
    ) = r;
    let corrupt = || ManagedBoxError::Db(sqlx::Error::Decode("managed_box row".into()));
    Ok(ManagedBox {
        id,
        owner_user_id,
        name: BoxName::new(&name).map_err(|_| corrupt())?,
        pod_name,
        pod_uid,
        state: ManagedBoxState::parse(&state).ok_or_else(corrupt)?,
        created_at,
        ready_at,
        last_activity_at,
        retire_reason,
    })
}

/// Where generated box names get their randomness: one UUID per call.
pub type UuidSource = Arc<dyn Fn() -> Uuid + Send + Sync>;

/// Most generated names tried for one insert before the insert gives up.
pub const NAME_ATTEMPTS: usize = 8;

const NAME_KEY: &str = "managed_box_name_key";

/// Mints the generated box name `sbx-<six hex digits>` from the last three bytes of a UUID.
///
/// The UUID comes from `next`, a `UUIDv7` in the server, so the leading timestamp digits are
/// dropped and only the random tail names the box.
pub fn mint_name(next: &(dyn Fn() -> Uuid + Send + Sync)) -> BoxName {
    BoxName::generated(*next().as_bytes())
}

/// Reads and writes `managed_box` rows.
#[derive(Clone)]
pub struct ManagedBoxes {
    pool: PgPool,
    uuids: UuidSource,
}

impl ManagedBoxes {
    /// A store over `pool` that names boxes from fresh `UUIDv7` values.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            uuids: Arc::new(Uuid::now_v7),
        }
    }

    /// Replaces the source of generated names.
    #[must_use]
    pub fn with_uuid_source(mut self, uuids: UuidSource) -> Self {
        self.uuids = uuids;
        self
    }

    /// Inserts a `requested` row for `owner_user_id` named `chosen`, or named by
    /// [`mint_name`] when `chosen` is `None`. A generated name that clashes is replaced and the
    /// insert retried, up to [`NAME_ATTEMPTS`] times.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::OwnerHasLiveBox`] when the owner has [`MAX_BOXES_PER_USER`]
    /// non-terminal rows,
    /// [`ManagedBoxError::NameTaken`] when `chosen` is in use or every generated name clashed,
    /// [`ManagedBoxError::NoSuchOwner`] and [`ManagedBoxError::Db`].
    pub async fn create(
        &self,
        owner_user_id: i64,
        chosen: Option<&BoxName>,
    ) -> Result<ManagedBox, ManagedBoxError> {
        let attempts = if chosen.is_some() { 1 } else { NAME_ATTEMPTS };
        for _ in 0..attempts {
            let name = chosen.cloned().unwrap_or_else(|| mint_name(&*self.uuids));
            match self.insert(owner_user_id, &name).await {
                Err(ManagedBoxError::NameTaken) => {}
                other => return other,
            }
        }
        Err(ManagedBoxError::NameTaken)
    }

    async fn insert(
        &self,
        owner_user_id: i64,
        name: &BoxName,
    ) -> Result<ManagedBox, ManagedBoxError> {
        let inserted: Row = sqlx::query_as(INSERT)
            .bind(owner_user_id)
            .bind(name.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(|e| match &e {
                sqlx::Error::Database(db) if db.is_unique_violation() => {
                    if db.constraint() == Some(NAME_KEY) {
                        ManagedBoxError::NameTaken
                    } else {
                        ManagedBoxError::OwnerHasLiveBox
                    }
                }
                sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                    ManagedBoxError::NoSuchOwner
                }
                _ => ManagedBoxError::Db(e),
            })?;
        row(inserted)
    }

    /// Records the pod the server created and moves `requested` or `creating` to `starting`.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::NoSuchBox`], [`ManagedBoxError::BadTransition`] from any
    /// other state, [`ManagedBoxError::PodUidTaken`] and [`ManagedBoxError::Db`].
    pub async fn record_pod(
        &self,
        id: i64,
        pod_name: &PodName,
        pod_uid: &PodUid,
    ) -> Result<ManagedBox, ManagedBoxError> {
        let updated: Option<Row> = sqlx::query_as(RECORD_POD)
            .bind(id)
            .bind(pod_name.as_str())
            .bind(pod_uid.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| match &e {
                sqlx::Error::Database(db) if db.is_unique_violation() => {
                    ManagedBoxError::PodUidTaken
                }
                _ => ManagedBoxError::Db(e),
            })?;
        match updated {
            Some(r) => row(r),
            None => Err(self.missing_or_stuck(id).await),
        }
    }

    /// Moves a row to `to` when [`ManagedBoxState::can_move_to`] allows it from the row's
    /// current state, and records `reason` when given. The move is one conditional update, so
    /// two callers cannot both move the same row.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::BadTransition`] when `to` is `ready` or `requested` or the
    /// row is in a state that cannot move there, [`ManagedBoxError::NoSuchBox`] and
    /// [`ManagedBoxError::Db`].
    pub async fn set_state(
        &self,
        id: i64,
        to: ManagedBoxState,
        reason: Option<&RetireReason>,
    ) -> Result<ManagedBox, ManagedBoxError> {
        let from = set_state_sources(to);
        if from.is_empty() {
            return Err(ManagedBoxError::BadTransition);
        }
        let updated: Option<Row> = sqlx::query_as(SET_STATE)
            .bind(id)
            .bind(to.as_str())
            .bind(reason.map(RetireReason::as_str))
            .bind(&from)
            .fetch_optional(&self.pool)
            .await?;
        match updated {
            Some(r) => row(r),
            None => Err(self.missing_or_stuck(id).await),
        }
    }

    /// Moves a row like [`ManagedBoxes::set_state`] and closes every active box token of its
    /// name in the same transaction. The conditional update takes the row lock first, so a
    /// renewal that commits before it is revoked here and one that starts after it finds the
    /// row over. A failure of either step leaves both unchanged.
    ///
    /// # Errors
    ///
    /// The errors of [`ManagedBoxes::set_state`], and [`ManagedBoxError::Db`] when the tokens
    /// cannot close.
    pub async fn retire_revoking(
        &self,
        id: i64,
        to: ManagedBoxState,
        reason: Option<&RetireReason>,
    ) -> Result<ManagedBox, ManagedBoxError> {
        let from = set_state_sources(to);
        if from.is_empty() {
            return Err(ManagedBoxError::BadTransition);
        }
        let mut tx = self.pool.begin().await?;
        let updated: Option<Row> = sqlx::query_as(SET_STATE)
            .bind(id)
            .bind(to.as_str())
            .bind(reason.map(RetireReason::as_str))
            .bind(&from)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(updated) = updated else {
            drop(tx);
            return Err(self.missing_or_stuck(id).await);
        };
        let moved = row(updated)?;
        close_tokens(&mut tx, &moved.name).await?;
        tx.commit().await?;
        Ok(moved)
    }

    /// Sets or clears the pause deadline of a `ready` row: `in_secs` from now on the database
    /// clock, or none when `None`. Returns whether a row changed (ADR-0111).
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn set_pause_deadline(
        &self,
        id: i64,
        in_secs: Option<i64>,
    ) -> Result<bool, ManagedBoxError> {
        let done = sqlx::query(
            "UPDATE managed_box SET pause_deadline_at = now() + $2 * interval '1 second' \
             WHERE id = $1 AND state = 'ready'",
        )
        .bind(id)
        .bind(in_secs)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// The ids of `ready` rows whose pause deadline has passed on the database clock, oldest
    /// first, at most [`MAX_LIVE_ROWS`].
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn past_pause_deadline(&self) -> Result<Vec<i64>, ManagedBoxError> {
        Ok(sqlx::query_scalar(
            "SELECT id FROM managed_box WHERE state = 'ready' AND pause_deadline_at <= now() \
             ORDER BY id LIMIT $1",
        )
        .bind(MAX_LIVE_ROWS)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Moves a `ready` row whose pause deadline has passed to `paused`, clears the deadline,
    /// closes the box's tokens and starts the box's volume clocks in one transaction. The conditional update takes the
    /// row lock, so a retire that commits first leaves nothing to pause.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::NoSuchBox`], [`ManagedBoxError::BadTransition`] when the row
    /// is not `ready` or its deadline is unset or ahead, and [`ManagedBoxError::Db`].
    pub async fn pause(
        &self,
        id: i64,
        clocks: crate::box_volume::VolumeTtls,
    ) -> Result<ManagedBox, ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        let updated: Option<Row> = sqlx::query_as(PAUSE)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(updated) = updated else {
            drop(tx);
            return Err(self.missing_or_stuck(id).await);
        };
        let paused = row(updated)?;
        close_tokens(&mut tx, &paused.name).await?;
        crate::box_volume::start_clocks(&mut tx, paused.id, clocks, true).await?;
        tx.commit().await?;
        Ok(paused)
    }

    /// Moves a `paused` row to `creating` and clears the box's volume clocks in one
    /// transaction, so an expiry that starts later finds nothing to delete. The caller holds
    /// the create advisory lock and has checked a slot is free.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::NoSuchBox`], [`ManagedBoxError::BadTransition`] when the row
    /// is not `paused`, and [`ManagedBoxError::Db`].
    pub async fn resume(&self, id: i64) -> Result<ManagedBox, ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        let updated: Option<Row> = sqlx::query_as(RESUME)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(updated) = updated else {
            drop(tx);
            return Err(self.missing_or_stuck(id).await);
        };
        let resumed = row(updated)?;
        crate::box_volume::clear_clocks(&mut tx, resumed.id).await?;
        tx.commit().await?;
        Ok(resumed)
    }

    /// Moves a `ready` row to `creating` for an image roll (ADR-0130): remembers the old pod's
    /// UID, forgets its name and UID, clears the pause deadline, stamps the roll on the row and
    /// closes the box's tokens, in one transaction. The transaction takes the row `FOR UPDATE`
    /// first and checks for Jobs and shells afterwards. A Job claim and a shell open take the
    /// same row `FOR SHARE`, so one that committed before is seen here and one that starts
    /// later waits for the roll. Returns `None` when a Job or shell holds the box.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::NoSuchBox`], [`ManagedBoxError::BadTransition`] when the row is
    /// not `ready`, and [`ManagedBoxError::Db`].
    pub async fn begin_roll(&self, id: i64) -> Result<Option<ManagedBox>, ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        let locked: Option<i64> = sqlx::query_scalar(ROLL_LOCK)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        if locked.is_none() {
            drop(tx);
            return Err(self.missing_or_stuck(id).await);
        }
        let blocked: bool = sqlx::query_scalar(ROLL_BLOCKED)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if blocked {
            return Ok(None);
        }
        let updated: Row = sqlx::query_as(ROLL).bind(id).fetch_one(&mut *tx).await?;
        let rolled = row(updated)?;
        close_tokens(&mut tx, &rolled.name).await?;
        tx.commit().await?;
        Ok(Some(rolled))
    }

    /// Every row that is mid-roll: `creating` with the roll stamp.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn rolls(&self) -> Result<Vec<RollState>, ManagedBoxError> {
        let rows: Vec<(i64, Option<String>, i32, i64)> =
            sqlx::query_as(ROLLS).fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|(id, from_uid, attempts, age_secs)| RollState {
                id,
                from_uid,
                attempts,
                age_secs,
            })
            .collect())
    }

    /// Counts one failed attempt to start the new pod of a roll and returns the count, or
    /// `None` when the row is no longer mid-roll.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn note_roll_attempt(&self, id: i64) -> Result<Option<i32>, ManagedBoxError> {
        Ok(sqlx::query_scalar(ROLL_ATTEMPT)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Sets `last_activity_at` to now on a `ready` row. Returns whether a row changed.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn touch_activity(&self, id: i64) -> Result<bool, ManagedBoxError> {
        let done = sqlx::query(
            "UPDATE managed_box SET last_activity_at = now() WHERE id = $1 AND state = 'ready'",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// The row with `id`, or `None`.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn get(&self, id: i64) -> Result<Option<ManagedBox>, ManagedBoxError> {
        sqlx::query_as(GET)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .map(row)
            .transpose()
    }

    /// Every row of `owner_user_id`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn list_for_owner(
        &self,
        owner_user_id: i64,
    ) -> Result<Vec<ManagedBox>, ManagedBoxError> {
        sqlx::query_as(LIST_FOR_OWNER)
            .bind(owner_user_id)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(row)
            .collect()
    }

    /// The owner's non-terminal rows, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn live_for_owner(
        &self,
        owner_user_id: i64,
    ) -> Result<Vec<ManagedBox>, ManagedBoxError> {
        sqlx::query_as(LIVE_FOR_OWNER)
            .bind(owner_user_id)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(row)
            .collect()
    }

    /// The one live box a request means: the box called `name` when it is given, else the
    /// owner's only live box. Another owner's box is [`LivePick::Unknown`], like a name no box has.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn pick_live(
        &self,
        owner_user_id: i64,
        name: Option<&str>,
    ) -> Result<LivePick, ManagedBoxError> {
        let mut live = self.live_for_owner(owner_user_id).await?;
        Ok(match name {
            Some(name) => live
                .into_iter()
                .find(|found| found.name.as_str() == name)
                .map_or(LivePick::Unknown, LivePick::One),
            None => match live.len() {
                0 => LivePick::NoBox,
                1 => live.pop().map_or(LivePick::NoBox, LivePick::One),
                _ => LivePick::Several(live.iter().map(|b| b.name.as_str().to_owned()).collect()),
            },
        })
    }

    /// How many rows are neither terminal nor `paused`. This is the number of box slots in
    /// use: a paused row has no pod.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn count_live(&self) -> Result<i64, ManagedBoxError> {
        Ok(sqlx::query_scalar(COUNT_LIVE).fetch_one(&self.pool).await?)
    }

    /// Every non-terminal row with its age in whole seconds on the database clock, oldest
    /// first, at most [`MAX_LIVE_ROWS`].
    ///
    /// The age counts from the last [`ManagedBoxes::record_pod`], so a rolled or resumed box
    /// measures its start from the new pod. A row with no such stamp counts from creation.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn live_with_age(&self) -> Result<Vec<(ManagedBox, i64)>, ManagedBoxError> {
        let rows: Vec<AgedRow> = sqlx::query_as(LIVE_WITH_AGE)
            .bind(MAX_LIVE_ROWS)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|(a, b, c, d, e, f, g, h, i, j, age)| {
                row((a, b, c, d, e, f, g, h, i, j)).map(|found| (found, age))
            })
            .collect()
    }

    /// The newest rows, newest first, at most [`MAX_LISTED_ROWS`].
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn list_recent(&self) -> Result<Vec<ManagedBox>, ManagedBoxError> {
        sqlx::query_as(LIST_RECENT)
            .bind(MAX_LISTED_ROWS)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(row)
            .collect()
    }

    /// Closes every active box token bound to `name` and writes one `box_token_audit` row per
    /// token in the same transaction. Returns how many tokens closed. A box that is over must
    /// not keep a credential that still works.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn revoke_box_tokens(&self, name: &BoxName) -> Result<u64, ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        let closed = close_tokens(&mut tx, name).await?;
        tx.commit().await?;
        Ok(closed)
    }

    async fn missing_or_stuck(&self, id: i64) -> ManagedBoxError {
        match sqlx::query_scalar::<_, i64>("SELECT id FROM managed_box WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
        {
            Ok(Some(_)) => ManagedBoxError::BadTransition,
            Ok(None) => ManagedBoxError::NoSuchBox,
            Err(e) => ManagedBoxError::Db(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_names_follow_dns_1123() {
        for ok in ["a", "sbx-1-pod", "a.b-c", &"a".repeat(MAX_POD_NAME_BYTES)] {
            assert!(PodName::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-a",
            "a-",
            ".a",
            "a.",
            "A",
            "a b",
            "a\n",
            "a\r\n",
            "a\u{85}",
            "a\u{2028}",
            "a\0",
            "a_b",
            "a/b",
            "a:b",
            "caf\u{e9}",
            &"a".repeat(MAX_POD_NAME_BYTES + 1),
        ] {
            assert_eq!(
                PodName::new(bad),
                Err(ManagedBoxValueError::PodName),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn pod_uids_are_bounded_ascii() {
        let uuid = "3f2b8c1e-9d4a-4e6f-8a1b-0c2d3e4f5a6b";
        assert!(PodUid::new(uuid).is_ok());
        assert!(PodUid::new(&"a".repeat(MAX_POD_UID_BYTES)).is_ok());
        for bad in [
            "",
            " ",
            "a b",
            "a\n",
            "a\0",
            "a\u{2028}",
            "a_b",
            "a:b",
            "\u{ff11}",
            &"a".repeat(MAX_POD_UID_BYTES + 1),
        ] {
            assert_eq!(
                PodUid::new(bad),
                Err(ManagedBoxValueError::PodUid),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn retire_reasons_are_lowercase_words() {
        assert!(RetireReason::new("idle_timeout").is_ok());
        for bad in [
            "",
            "Idle",
            "a-b",
            "a b",
            "a1",
            &"a".repeat(MAX_RETIRE_REASON_BYTES + 1),
        ] {
            assert_eq!(
                RetireReason::new(bad),
                Err(ManagedBoxValueError::RetireReason),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn state_text_round_trips_and_terminal_states_are_marked() {
        for s in ManagedBoxState::ALL {
            assert_eq!(ManagedBoxState::parse(s.as_str()), Some(s));
        }
        assert_eq!(ManagedBoxState::parse("Ready"), None);
        let terminal: Vec<_> = ManagedBoxState::ALL
            .into_iter()
            .filter(|s| s.is_terminal())
            .map(ManagedBoxState::as_str)
            .collect();
        assert_eq!(terminal, ["gone", "failed_start", "lost"]);
    }

    #[test]
    fn transitions_never_leave_a_terminal_state_or_target_ready() {
        for from in ManagedBoxState::ALL {
            for to in ManagedBoxState::ALL {
                if from.is_terminal() {
                    assert!(!from.can_move_to(to));
                }
                if matches!(to, ManagedBoxState::Ready | ManagedBoxState::Requested) {
                    assert!(!from.can_move_to(to));
                }
            }
        }
        assert!(ManagedBoxState::Ready.can_move_to(ManagedBoxState::Draining));
        assert!(!ManagedBoxState::Draining.can_move_to(ManagedBoxState::Starting));
    }
}
