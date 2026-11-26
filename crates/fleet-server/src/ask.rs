//! The Ask store (ADR-0101, ADR-0102): one row per Ask in `ask`, one per version in
//! `ask_version`.
//!
//! Every client-scope query binds the owner and answers [`AskStoreError::NotFound`] for another
//! user's Ask. Every worker-scope query binds the Job's user, box and attempt
//! ([`JobLease`]). A statement that checks a cap or a state first takes `FOR UPDATE` on the Job
//! row (submit) or the Ask row (answer, revoke, expiry), so two requests never both pass a check.
//! No error carries a caller-supplied value.

use std::fmt;
use std::time::Duration;

use chacha20poly1305::aead::OsRng;
use chacha20poly1305::aead::rand_core::RngCore;
use fleet_core::Redactor;
use fleet_core::ask::{
    AskKind, AskSpec, AskState, MAX_ASKS_PER_JOB, MAX_OPEN_ASKS_PER_JOB, MAX_OPEN_ASKS_PER_USER,
    MIN_SUBMIT_INTERVAL_S, Outcome, PlanSpec, reroll_allowed,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::time::{Instant, sleep};

/// Seconds an answer stays revocable before the Job can read it.
pub const UNDO_WINDOW_S: u32 = 6;

/// Longest title in a summary, in characters.
const MAX_TITLE_CHARS: usize = 200;

/// Gap between two reads of a long poll.
const POLL_STEP: Duration = Duration::from_millis(500);

/// Most Asks one sweep expires.
const SWEEP_BATCH: i64 = 200;

const LOCK_LEASE: &str = "\
SELECT 1 FROM jobs WHERE job_id = $1 AND user_id = $2 AND box = $3 AND attempt = $4 \
AND state = 'RUNNING' AND lease_expires_at > now() FOR UPDATE";

const REPLAY: &str = "\
SELECT v.ask_id, v.version, EXTRACT(EPOCH FROM a.expires_at)::bigint \
FROM ask_version v JOIN ask a ON a.ask_id = v.ask_id \
WHERE v.job_id = $1 AND v.idempotency_key = $2 AND a.user_id = $3 AND a.attempt = $4";

const RECENT_SUBMIT: &str = "\
SELECT EXISTS (SELECT 1 FROM ask_version WHERE job_id = $1 \
AND created_at > now() - make_interval(secs => $2))";

const JOB_COUNTS: &str = "\
SELECT count(*) FILTER (WHERE state IN ('open', 'rerolling')), count(*) \
FROM ask WHERE job_id = $1 AND parent_ask_id IS NULL";

const LOCK_USER: &str = "SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE";

const USER_OPEN: &str = "\
SELECT count(*) FROM ask WHERE user_id = $1 AND parent_ask_id IS NULL \
AND state IN ('open', 'rerolling')";

const INSERT_ASK: &str = "\
INSERT INTO ask (ask_id, job_id, attempt, user_id, kind, title, expires_at) \
VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7)) \
RETURNING EXTRACT(EPOCH FROM expires_at)::bigint";

const INSERT_VERSION: &str = "\
INSERT INTO ask_version (ask_id, version, job_id, idempotency_key, spec_json) \
VALUES ($1, $2, $3, $4, $5)";

const LOCK_REROLLING: &str = "\
SELECT version, kind, EXTRACT(EPOCH FROM expires_at)::bigint FROM ask \
WHERE ask_id = $1 AND job_id = $2 AND attempt = $3 AND user_id = $4 \
AND parent_ask_id IS NULL AND state = 'rerolling' AND expires_at > now() \
AND (held_until IS NULL OR held_until <= now()) FOR UPDATE";

const NEXT_VERSION: &str = "\
UPDATE ask SET state = 'open', version = $2, title = $3, held_until = NULL, answered_at = NULL, \
decided_by = NULL WHERE ask_id = $1";

const INSERT_CHILD: &str = "\
INSERT INTO ask (ask_id, job_id, attempt, user_id, kind, version, parent_ask_id, decision_key, \
title, expires_at) \
SELECT $1, job_id, attempt, user_id, 'decision', version, ask_id, $2, $3, expires_at \
FROM ask WHERE ask_id = $4";

const PREVIOUS_CHILD_ANSWERS: &str = "\
SELECT c.decision_key, v.outcome_json FROM ask c \
JOIN ask_version v ON v.ask_id = c.ask_id AND v.version = c.version \
WHERE c.parent_ask_id = $1 AND c.version = $2 AND c.state = 'answered' \
AND c.decision_key IS NOT NULL AND v.outcome_json IS NOT NULL";

const CANCEL_CHILDREN: &str = "\
UPDATE ask SET state = 'cancelled' WHERE parent_ask_id = $1 AND state IN ('open', 'rerolling')";

const MARK_CHILD_ANSWERED: &str = "\
UPDATE ask SET state = 'answered', answered_at = now(), decided_by = 'user' WHERE ask_id = $1";

const SET_OUTCOME: &str = "\
UPDATE ask_version SET outcome_json = $3 WHERE ask_id = $1 AND version = $2";

macro_rules! ask_columns {
    () => {
        "seq, ask_id, job_id, kind, state, version, reroll_count, parent_ask_id, decision_key, \
         title, decided_by, EXTRACT(EPOCH FROM created_at)::bigint AS created_at_unix, \
         EXTRACT(EPOCH FROM expires_at)::bigint AS expires_at_unix, \
         COALESCE(held_until > now(), false) AS held"
    };
}

const LIST: &str = concat!(
    "SELECT ",
    ask_columns!(),
    " FROM ask WHERE user_id = $1 AND parent_ask_id IS NULL \
     AND (cardinality($2::text[]) = 0 OR state = ANY($2)) \
     AND ($3::text IS NULL OR job_id = $3) AND ($4::bigint IS NULL OR seq < $4) \
     ORDER BY seq DESC LIMIT $5"
);

const CHILDREN: &str = concat!(
    "SELECT ",
    ask_columns!(),
    " FROM ask WHERE parent_ask_id = $1 AND version = $2 AND user_id = $3 ORDER BY seq"
);

const ROW: &str = concat!(
    "SELECT ",
    ask_columns!(),
    " FROM ask WHERE ask_id = $1 AND user_id = $2 AND parent_ask_id IS NULL"
);

const LOCK_ANSWERABLE: &str = "\
SELECT state, version, reroll_count, parent_ask_id, expires_at > now() \
FROM ask WHERE ask_id = $1 AND user_id = $2 FOR UPDATE";

const PARENT_OF: &str = "SELECT parent_ask_id FROM ask WHERE ask_id = $1 AND user_id = $2";

const PARENT_STATE: &str = "\
SELECT state, expires_at > now() FROM ask WHERE ask_id = $1 FOR SHARE";

const CHILD_ANSWERS: &str = "\
SELECT c.decision_key, v.outcome_json FROM ask c \
JOIN ask_version v ON v.ask_id = c.ask_id AND v.version = c.version \
WHERE c.parent_ask_id = $1 AND c.version = $2 AND c.state = 'answered' \
AND c.decision_key IS NOT NULL AND v.outcome_json IS NOT NULL";

const APPLY_ANSWER: &str = "\
UPDATE ask SET state = $2, reroll_count = $3, answered_at = now(), decided_by = 'user', \
held_until = CASE WHEN $4 THEN now() + make_interval(secs => $5) END WHERE ask_id = $1";

const LOCK_HELD: &str = "\
SELECT state, reroll_count FROM ask WHERE ask_id = $1 AND user_id = $2 AND version = $3 \
AND state IN ('answered', 'dismissed', 'rerolling') AND held_until > now() \
AND parent_ask_id IS NULL FOR UPDATE";

const UNDO_ANSWER: &str = "\
UPDATE ask SET state = 'open', reroll_count = $2, answered_at = NULL, held_until = NULL, \
decided_by = NULL WHERE ask_id = $1";

const POLL_VIEW: &str = "\
SELECT a.state, a.version, a.expires_at <= now(), COALESCE(a.held_until > now(), false), \
v.outcome_json, COALESCE(EXTRACT(EPOCH FROM (a.held_until - now())), 0)::float8 \
FROM ask a JOIN jobs j ON j.job_id = a.job_id \
JOIN ask_version v ON v.ask_id = a.ask_id AND v.version = a.version \
WHERE a.ask_id = $1 AND a.job_id = $2 AND a.attempt = $3 AND a.user_id = $4 \
AND j.user_id = $4 AND j.box = $5 AND j.attempt = $3 AND j.state = 'RUNNING' \
AND j.lease_expires_at > now() AND a.parent_ask_id IS NULL";

const LOCK_DUE: &str = "\
SELECT v.spec_json FROM ask a JOIN ask_version v ON v.ask_id = a.ask_id AND v.version = a.version \
WHERE a.ask_id = $1 AND a.state IN ('open', 'rerolling') AND a.expires_at <= now() \
AND (a.held_until IS NULL OR a.held_until <= now()) FOR UPDATE OF a";

const MARK_EXPIRED: &str = "\
UPDATE ask SET state = 'expired', answered_at = now(), held_until = NULL, decided_by = $2 \
WHERE ask_id = $1";

const DUE: &str = "\
SELECT ask_id FROM ask WHERE state IN ('open', 'rerolling') AND expires_at <= now() \
AND (held_until IS NULL OR held_until <= now()) ORDER BY expires_at LIMIT $1";

const CANCEL_DEAD_JOBS: &str = "\
UPDATE ask a SET state = 'cancelled', held_until = NULL FROM jobs j \
WHERE a.job_id = j.job_id AND a.state IN ('open', 'rerolling') \
AND (j.state <> 'RUNNING' OR j.attempt <> a.attempt)";

const CANCEL_ORPHANS: &str = "\
UPDATE ask c SET state = 'cancelled' FROM ask p \
WHERE c.parent_ask_id = p.ask_id AND c.state = 'open' AND p.state <> 'open' \
AND (p.held_until IS NULL OR p.held_until <= now())";

/// The Job a worker-scope call acts for, from its per-Box token and request.
#[derive(Debug, Clone, Copy)]
pub struct JobLease<'a> {
    /// The Job.
    pub job_id: &'a str,
    /// The attempt the box holds.
    pub attempt: i32,
    /// The box the token is bound to.
    pub box_name: &'a str,
    /// The user the token was issued to.
    pub user_id: i64,
}

/// Why an Ask operation failed. No variant carries caller text.
#[derive(Debug)]
#[non_exhaustive]
pub enum AskStoreError {
    /// The Job is not running on that box and attempt for that user, or its lease ran out.
    Lease,
    /// No such Ask for the caller.
    NotFound,
    /// The Ask is not open at that version.
    Stale,
    /// A per-Job, per-User or rate cap is reached.
    Limit,
    /// The Ask used all its rerolls.
    RerollCap,
    /// An embedded decision of a plan has no answer.
    NeedsAnswers,
    /// An embedded decision took an outcome other than a pick.
    ChildOutcome,
    /// A stored row does not parse. The row is never shown.
    Corrupt,
    /// The database failed.
    Db(sqlx::Error),
}

impl fmt::Display for AskStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lease => f.write_str("lease does not match"),
            Self::NotFound => f.write_str("ask not found"),
            Self::Stale => f.write_str("ask is not open at that version"),
            Self::Limit => f.write_str("too many asks"),
            Self::RerollCap => f.write_str("ask reached its reroll cap"),
            Self::NeedsAnswers => f.write_str("plan has unanswered decisions"),
            Self::ChildOutcome => f.write_str("an embedded decision takes a pick only"),
            Self::Corrupt => f.write_str("stored ask is malformed"),
            Self::Db(err) => write!(f, "ask storage failed: {err}"),
        }
    }
}

impl std::error::Error for AskStoreError {}

impl From<sqlx::Error> for AskStoreError {
    fn from(err: sqlx::Error) -> Self {
        Self::Db(err)
    }
}

/// What a submit created or replayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    /// The Ask.
    pub ask_id: String,
    /// The version the submit made current.
    pub version: u32,
    /// When the Ask expires, in Unix seconds.
    pub expires_at_unix: i64,
    /// Whether this call replayed the reply of an earlier submit and created nothing.
    pub replayed: bool,
}

/// One Ask as the owner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskRow {
    /// Insertion order, newest highest. The page token of a list.
    pub seq: i64,
    /// The Ask.
    pub ask_id: String,
    /// The Job that asked.
    pub job_id: String,
    /// Decision or plan.
    pub kind: AskKind,
    /// Current state.
    pub state: AskState,
    /// Newest version.
    pub version: u32,
    /// Rerolls taken.
    pub reroll_count: u32,
    /// The plan this decision belongs to.
    pub parent_ask_id: Option<String>,
    /// The key of an embedded decision.
    pub decision_key: Option<String>,
    /// Question or plan summary.
    pub title: String,
    /// `user` or `agent`.
    pub decided_by: Option<String>,
    /// Creation time, Unix seconds.
    pub created_at_unix: i64,
    /// Expiry time, Unix seconds.
    pub expires_at_unix: i64,
    /// Whether the answer is still revocable.
    pub held: bool,
}

#[derive(sqlx::FromRow)]
struct RawAsk {
    seq: i64,
    ask_id: String,
    job_id: String,
    kind: String,
    state: String,
    version: i32,
    reroll_count: i32,
    parent_ask_id: Option<String>,
    decision_key: Option<String>,
    title: String,
    decided_by: Option<String>,
    created_at_unix: i64,
    expires_at_unix: i64,
    held: bool,
}

impl TryFrom<RawAsk> for AskRow {
    type Error = AskStoreError;

    fn try_from(raw: RawAsk) -> Result<Self, AskStoreError> {
        Ok(Self {
            seq: raw.seq,
            ask_id: raw.ask_id,
            job_id: raw.job_id,
            kind: AskKind::parse(&raw.kind).ok_or(AskStoreError::Corrupt)?,
            state: AskState::parse(&raw.state).ok_or(AskStoreError::Corrupt)?,
            version: u32::try_from(raw.version).map_err(|_| AskStoreError::Corrupt)?,
            reroll_count: u32::try_from(raw.reroll_count).map_err(|_| AskStoreError::Corrupt)?,
            parent_ask_id: raw.parent_ask_id,
            decision_key: raw.decision_key,
            title: raw.title,
            decided_by: raw.decided_by,
            created_at_unix: raw.created_at_unix,
            expires_at_unix: raw.expires_at_unix,
            held: raw.held,
        })
    }
}

/// One stored version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionRow {
    /// The version number.
    pub version: u32,
    /// Canonical JSON of the spec.
    pub spec_json: String,
    /// Canonical JSON of the outcome, once there is one.
    pub outcome_json: Option<String>,
    /// Creation time, Unix seconds.
    pub created_at_unix: i64,
}

/// An Ask with its versions and embedded decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskDetail {
    /// The Ask.
    pub ask: AskRow,
    /// Every version, oldest first.
    pub versions: Vec<VersionRow>,
    /// The embedded decisions of the newest version.
    pub children: Vec<AskRow>,
}

/// One page of a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskPage {
    /// The Asks, newest first.
    pub asks: Vec<AskRow>,
    /// The `seq` to pass as `before_seq` for the next page, if there is one.
    pub next_before_seq: Option<i64>,
}

/// What a poll saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Polled {
    /// The state the Job may act on. A held answer reads as `Open`.
    pub state: AskState,
    /// The newest version.
    pub version: u32,
    /// Canonical JSON of the outcome once the Ask left `Open`.
    pub outcome_json: Option<String>,
}

/// The current version of an Ask for an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerTarget {
    /// The newest version.
    pub version: u32,
    /// Canonical JSON of its spec.
    pub spec_json: String,
}

/// The Ask store over a pool.
#[derive(Debug, Clone)]
pub struct Asks {
    pool: PgPool,
}

fn new_ask_id() -> String {
    use fmt::Write as _;

    let mut bytes = [0_u8; 12];
    OsRng.fill_bytes(&mut bytes);
    let mut out = String::from("ask-");
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn title_of(spec: &AskSpec) -> String {
    let text = match spec {
        AskSpec::Decision(decision) => &decision.question,
        AskSpec::Plan(plan) => &plan.summary,
        _ => return String::new(),
    };
    text.chars().take(MAX_TITLE_CHARS).collect()
}

fn version_i32(version: u32) -> Result<i32, AskStoreError> {
    i32::try_from(version).map_err(|_| AskStoreError::Corrupt)
}

fn version_u32(version: i32) -> Result<u32, AskStoreError> {
    u32::try_from(version).map_err(|_| AskStoreError::Corrupt)
}

fn pick_of(outcome_json: &str) -> Option<(String, Option<String>)> {
    let value: Value = serde_json::from_str(outcome_json).ok()?;
    if value.get("outcome")?.as_str()? != "pick" {
        return None;
    }
    let key = value.get("key")?.as_str()?.to_owned();
    let note = value.get("note").and_then(Value::as_str).map(str::to_owned);
    Some((key, note))
}

impl Asks {
    /// Builds the store over `pool`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Creates an Ask for the leased Job, or replays the reply of an earlier submit with the
    /// same `idempotency_key`.
    ///
    /// # Errors
    ///
    /// [`AskStoreError::Lease`] when the Job does not hold the lease, [`AskStoreError::Limit`]
    /// past a cap or inside the submit interval, [`AskStoreError::Db`] on a database failure.
    pub async fn submit(
        &self,
        lease: JobLease<'_>,
        idempotency_key: &str,
        spec: &AskSpec,
        spec_json: &str,
    ) -> Result<Submitted, AskStoreError> {
        let mut tx = self.pool.begin().await?;
        lock_lease(&mut tx, lease).await?;
        if let Some(replayed) = replay(&mut tx, lease, idempotency_key).await? {
            return Ok(replayed);
        }
        self.guard_rate(&mut tx, lease).await?;
        let (open, total): (i64, i64) = sqlx::query_as(JOB_COUNTS)
            .bind(lease.job_id)
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query(LOCK_USER)
            .bind(lease.user_id)
            .fetch_one(&mut *tx)
            .await?;
        let user_open: i64 = sqlx::query_scalar(USER_OPEN)
            .bind(lease.user_id)
            .fetch_one(&mut *tx)
            .await?;
        if open >= as_i64(MAX_OPEN_ASKS_PER_JOB)
            || total >= as_i64(MAX_ASKS_PER_JOB)
            || user_open >= as_i64(MAX_OPEN_ASKS_PER_USER)
        {
            return Err(AskStoreError::Limit);
        }
        let ask_id = new_ask_id();
        let expires_at_unix: i64 = sqlx::query_scalar(INSERT_ASK)
            .bind(&ask_id)
            .bind(lease.job_id)
            .bind(lease.attempt)
            .bind(lease.user_id)
            .bind(spec.kind().as_str())
            .bind(title_of(spec))
            .bind(f64::from(spec.ttl_s()))
            .fetch_one(&mut *tx)
            .await?;
        insert_version(
            &mut tx,
            &ask_id,
            1,
            lease.job_id,
            Some(idempotency_key),
            spec_json,
        )
        .await?;
        if let AskSpec::Plan(plan) = spec {
            create_children(&mut tx, &ask_id, 1, plan, &[]).await?;
        }
        tx.commit().await?;
        Ok(Submitted {
            ask_id,
            version: 1,
            expires_at_unix,
            replayed: false,
        })
    }

    /// Submits the next version of a rerolling Ask, or replays an earlier submit.
    ///
    /// # Errors
    ///
    /// As [`Self::submit`], and [`AskStoreError::Stale`] when the Ask is not rerolling for this
    /// Job, has expired or has another kind.
    pub async fn submit_next(
        &self,
        lease: JobLease<'_>,
        idempotency_key: &str,
        ask_id: &str,
        spec: &AskSpec,
        spec_json: &str,
    ) -> Result<Submitted, AskStoreError> {
        let mut tx = self.pool.begin().await?;
        lock_lease(&mut tx, lease).await?;
        if let Some(replayed) = replay(&mut tx, lease, idempotency_key).await? {
            return Ok(replayed);
        }
        let (version, kind, expires_at_unix): (i32, String, i64) = sqlx::query_as(LOCK_REROLLING)
            .bind(ask_id)
            .bind(lease.job_id)
            .bind(lease.attempt)
            .bind(lease.user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(AskStoreError::Stale)?;
        if AskKind::parse(&kind) != Some(spec.kind()) {
            return Err(AskStoreError::Stale);
        }
        let next = version.checked_add(1).ok_or(AskStoreError::Corrupt)?;
        sqlx::query(NEXT_VERSION)
            .bind(ask_id)
            .bind(next)
            .bind(title_of(spec))
            .execute(&mut *tx)
            .await?;
        insert_version(
            &mut tx,
            ask_id,
            next,
            lease.job_id,
            Some(idempotency_key),
            spec_json,
        )
        .await?;
        if let AskSpec::Plan(plan) = spec {
            let carried: Vec<(String, String)> = sqlx::query_as(PREVIOUS_CHILD_ANSWERS)
                .bind(ask_id)
                .bind(version)
                .fetch_all(&mut *tx)
                .await?;
            sqlx::query(CANCEL_CHILDREN)
                .bind(ask_id)
                .execute(&mut *tx)
                .await?;
            create_children(&mut tx, ask_id, version_u32(next)?, plan, &carried).await?;
        }
        tx.commit().await?;
        Ok(Submitted {
            ask_id: ask_id.to_owned(),
            version: version_u32(next)?,
            expires_at_unix,
            replayed: false,
        })
    }

    async fn guard_rate(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        lease: JobLease<'_>,
    ) -> Result<(), AskStoreError> {
        let recent: bool = sqlx::query_scalar(RECENT_SUBMIT)
            .bind(lease.job_id)
            .bind(f64::from(MIN_SUBMIT_INTERVAL_S))
            .fetch_one(&mut **tx)
            .await?;
        if recent {
            Err(AskStoreError::Limit)
        } else {
            Ok(())
        }
    }

    /// Lists the user's Asks, newest first, without embedded decisions.
    ///
    /// # Errors
    ///
    /// [`AskStoreError::Db`] or [`AskStoreError::Corrupt`].
    pub async fn list(
        &self,
        user_id: i64,
        states: &[AskState],
        job_id: Option<&str>,
        limit: u32,
        before_seq: Option<i64>,
    ) -> Result<AskPage, AskStoreError> {
        let names: Vec<&str> = states.iter().map(|state| state.as_str()).collect();
        let fetch = i64::from(limit).saturating_add(1);
        let raws: Vec<RawAsk> = sqlx::query_as(LIST)
            .bind(user_id)
            .bind(&names)
            .bind(job_id)
            .bind(before_seq)
            .bind(fetch)
            .fetch_all(&self.pool)
            .await?;
        let mut asks = raws
            .into_iter()
            .map(AskRow::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        let more = asks.len() > usize::try_from(limit).unwrap_or(usize::MAX);
        if more {
            asks.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        let next_before_seq = if more {
            asks.last().map(|ask| ask.seq)
        } else {
            None
        };
        Ok(AskPage {
            asks,
            next_before_seq,
        })
    }

    /// Returns one Ask with every version and the embedded decisions of the newest.
    ///
    /// # Errors
    ///
    /// [`AskStoreError::NotFound`] for an Ask the user does not own, a child included.
    pub async fn get(&self, user_id: i64, ask_id: &str) -> Result<AskDetail, AskStoreError> {
        let ask = self.row(user_id, ask_id).await?;
        let versions: Vec<(i32, String, Option<String>, i64)> = sqlx::query_as(
            "SELECT version, spec_json, outcome_json, EXTRACT(EPOCH FROM created_at)::bigint \
             FROM ask_version WHERE ask_id = $1 ORDER BY version",
        )
        .bind(ask_id)
        .fetch_all(&self.pool)
        .await?;
        let children: Vec<RawAsk> = sqlx::query_as(CHILDREN)
            .bind(ask_id)
            .bind(version_i32(ask.version)?)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(AskDetail {
            versions: versions
                .into_iter()
                .map(|(version, spec_json, outcome_json, created_at_unix)| {
                    Ok(VersionRow {
                        version: version_u32(version)?,
                        spec_json,
                        outcome_json,
                        created_at_unix,
                    })
                })
                .collect::<Result<_, AskStoreError>>()?,
            children: children
                .into_iter()
                .map(AskRow::try_from)
                .collect::<Result<_, _>>()?,
            ask,
        })
    }

    async fn row(&self, user_id: i64, ask_id: &str) -> Result<AskRow, AskStoreError> {
        sqlx::query_as::<_, RawAsk>(ROW)
            .bind(ask_id)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(AskStoreError::NotFound)
            .and_then(AskRow::try_from)
    }

    /// The newest version of an Ask, plain or embedded, for the user to answer.
    ///
    /// # Errors
    ///
    /// [`AskStoreError::NotFound`] for an Ask the user does not own.
    pub async fn answer_target(
        &self,
        user_id: i64,
        ask_id: &str,
    ) -> Result<AnswerTarget, AskStoreError> {
        let (version, spec_json): (i32, String) = sqlx::query_as(
            "SELECT a.version, v.spec_json FROM ask a \
             JOIN ask_version v ON v.ask_id = a.ask_id AND v.version = a.version \
             WHERE a.ask_id = $1 AND a.user_id = $2",
        )
        .bind(ask_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(AskStoreError::NotFound)?;
        Ok(AnswerTarget {
            version: version_u32(version)?,
            spec_json,
        })
    }

    /// Records the user's outcome. The Job reads it after [`UNDO_WINDOW_S`] seconds. An embedded
    /// decision takes a pick at once and is read only through its plan.
    ///
    /// # Errors
    ///
    /// [`AskStoreError::NotFound`], [`AskStoreError::Stale`] when the Ask is not open at
    /// `version` or has expired, [`AskStoreError::RerollCap`], and
    /// [`AskStoreError::NeedsAnswers`] when a plan approval lacks an embedded decision's answer.
    pub async fn answer(
        &self,
        user_id: i64,
        ask_id: &str,
        version: u32,
        spec: &AskSpec,
        outcome: Outcome,
        redactor: &Redactor,
    ) -> Result<AskState, AskStoreError> {
        let mut tx = self.pool.begin().await?;
        let declared: Option<String> = sqlx::query_scalar(PARENT_OF)
            .bind(ask_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(AskStoreError::NotFound)?;
        if let Some(parent) = &declared {
            let (parent_state, parent_live): (String, bool) = sqlx::query_as(PARENT_STATE)
                .bind(parent)
                .fetch_one(&mut *tx)
                .await?;
            if parent_state != AskState::Open.as_str() || !parent_live {
                return Err(AskStoreError::Stale);
            }
        }
        let (state, current, rerolls, parent, live): (String, i32, i32, Option<String>, bool) =
            sqlx::query_as(LOCK_ANSWERABLE)
                .bind(ask_id)
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(AskStoreError::NotFound)?;
        if state != AskState::Open.as_str() || version_i32(version)? != current || !live {
            return Err(AskStoreError::Stale);
        }
        if parent.is_some() && !matches!(outcome, Outcome::Pick { .. }) {
            return Err(AskStoreError::ChildOutcome);
        }
        let outcome = if parent.is_none() {
            merge_children(&mut tx, ask_id, current, spec, outcome, redactor).await?
        } else {
            outcome
        };
        let rerolls = version_u32(rerolls)?;
        let next_rerolls = if matches!(outcome, Outcome::Reroll { .. }) {
            if !reroll_allowed(rerolls) {
                return Err(AskStoreError::RerollCap);
            }
            rerolls + 1
        } else {
            rerolls
        };
        let next = outcome.resulting_state();
        let json = outcome
            .to_canonical_json()
            .map_err(|_| AskStoreError::Corrupt)?;
        let json = String::from_utf8(json).map_err(|_| AskStoreError::Corrupt)?;
        sqlx::query(APPLY_ANSWER)
            .bind(ask_id)
            .bind(next.as_str())
            .bind(version_i32(next_rerolls)?)
            .bind(parent.is_none())
            .bind(f64::from(UNDO_WINDOW_S))
            .execute(&mut *tx)
            .await?;
        sqlx::query(SET_OUTCOME)
            .bind(ask_id)
            .bind(current)
            .bind(&json)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(next)
    }

    /// Takes back an answer that the Job has not read yet. The Ask is open again.
    ///
    /// # Errors
    ///
    /// [`AskStoreError::Stale`] when nothing is held at `version`.
    pub async fn revoke(
        &self,
        user_id: i64,
        ask_id: &str,
        version: u32,
    ) -> Result<(), AskStoreError> {
        let mut tx = self.pool.begin().await?;
        let (state, rerolls): (String, i32) = sqlx::query_as(LOCK_HELD)
            .bind(ask_id)
            .bind(user_id)
            .bind(version_i32(version)?)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(AskStoreError::Stale)?;
        let restored = if state == AskState::Rerolling.as_str() {
            rerolls.saturating_sub(1)
        } else {
            rerolls
        };
        sqlx::query(UNDO_ANSWER)
            .bind(ask_id)
            .bind(restored)
            .execute(&mut *tx)
            .await?;
        sqlx::query(SET_OUTCOME)
            .bind(ask_id)
            .bind(version_i32(version)?)
            .bind(None::<String>)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Long poll: waits up to `wait` for the Ask to leave `Open`, then reports what the Job may
    /// act on. A held answer reads as `Open`. A due Ask expires here, without the sweep.
    ///
    /// # Errors
    ///
    /// [`AskStoreError::Lease`] when the Ask is not this Job's.
    pub async fn poll(
        &self,
        lease: JobLease<'_>,
        ask_id: &str,
        version: u32,
        wait: Duration,
    ) -> Result<Polled, AskStoreError> {
        let deadline = Instant::now() + wait;
        loop {
            let (state, current, due, held, outcome, _): PollView = sqlx::query_as(POLL_VIEW)
                .bind(ask_id)
                .bind(lease.job_id)
                .bind(lease.attempt)
                .bind(lease.user_id)
                .bind(lease.box_name)
                .fetch_optional(&self.pool)
                .await?
                .ok_or(AskStoreError::Lease)?;
            let state = AskState::parse(&state).ok_or(AskStoreError::Corrupt)?;
            let current = version_u32(current)?;
            if !state.is_terminal() && due && !held {
                self.expire(ask_id).await?;
                continue;
            }
            let waiting = held || (state == AskState::Open && current == version);
            if !waiting || Instant::now() >= deadline {
                return Ok(if waiting {
                    Polled {
                        state: AskState::Open,
                        version: current,
                        outcome_json: None,
                    }
                } else {
                    Polled {
                        state,
                        version: current,
                        outcome_json: if state == AskState::Open {
                            None
                        } else {
                            outcome
                        },
                    }
                });
            }
            sleep(POLL_STEP.min(deadline.saturating_duration_since(Instant::now()))).await;
        }
    }

    async fn expire(&self, ask_id: &str) -> Result<(), AskStoreError> {
        let mut tx = self.pool.begin().await?;
        let Some(spec_json): Option<String> = sqlx::query_scalar(LOCK_DUE)
            .bind(ask_id)
            .fetch_optional(&mut *tx)
            .await?
        else {
            return Ok(());
        };
        let spec = AskSpec::from_json(spec_json.as_bytes(), &Redactor::default()).ok();
        let (outcome, decided_by) =
            spec.as_ref()
                .map_or((Outcome::Expired { default_key: None }, None), |spec| {
                    let outcome = Outcome::expired(spec);
                    let by = matches!(
                        &outcome,
                        Outcome::Expired {
                            default_key: Some(_)
                        }
                    )
                    .then_some("agent");
                    (outcome, by)
                });
        let json = String::from_utf8(
            outcome
                .to_canonical_json()
                .map_err(|_| AskStoreError::Corrupt)?,
        )
        .map_err(|_| AskStoreError::Corrupt)?;
        sqlx::query(MARK_EXPIRED)
            .bind(ask_id)
            .bind(decided_by)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE ask_version v SET outcome_json = $2 FROM ask a \
             WHERE a.ask_id = $1 AND v.ask_id = a.ask_id AND v.version = a.version",
        )
        .bind(ask_id)
        .bind(&json)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// One reaper pass: cancels Asks of a Job that left `RUNNING` or changed attempt, then
    /// expires due Asks, then cancels embedded decisions whose plan is settled. Returns the
    /// number of Asks that changed state.
    ///
    /// # Errors
    ///
    /// The first failing statement.
    pub async fn sweep(&self) -> Result<u64, AskStoreError> {
        let mut changed = sqlx::query(CANCEL_DEAD_JOBS)
            .execute(&self.pool)
            .await?
            .rows_affected();
        let due: Vec<String> = sqlx::query_scalar(DUE)
            .bind(SWEEP_BATCH)
            .fetch_all(&self.pool)
            .await?;
        for ask_id in &due {
            self.expire(ask_id).await?;
            changed = changed.saturating_add(1);
        }
        changed = changed.saturating_add(
            sqlx::query(CANCEL_ORPHANS)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        );
        Ok(changed)
    }
}

type PollView = (String, i32, bool, bool, Option<String>, f64);

fn as_i64(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

async fn lock_lease(
    tx: &mut Transaction<'_, Postgres>,
    lease: JobLease<'_>,
) -> Result<(), AskStoreError> {
    sqlx::query(LOCK_LEASE)
        .bind(lease.job_id)
        .bind(lease.user_id)
        .bind(lease.box_name)
        .bind(lease.attempt)
        .fetch_optional(&mut **tx)
        .await?
        .map(|_| ())
        .ok_or(AskStoreError::Lease)
}

async fn replay(
    tx: &mut Transaction<'_, Postgres>,
    lease: JobLease<'_>,
    key: &str,
) -> Result<Option<Submitted>, AskStoreError> {
    let found: Option<(String, i32, i64)> = sqlx::query_as(REPLAY)
        .bind(lease.job_id)
        .bind(key)
        .bind(lease.user_id)
        .bind(lease.attempt)
        .fetch_optional(&mut **tx)
        .await?;
    found
        .map(|(ask_id, version, expires_at_unix)| {
            Ok(Submitted {
                ask_id,
                version: version_u32(version)?,
                expires_at_unix,
                replayed: true,
            })
        })
        .transpose()
}

async fn insert_version(
    tx: &mut Transaction<'_, Postgres>,
    ask_id: &str,
    version: i32,
    job_id: &str,
    key: Option<&str>,
    spec_json: &str,
) -> Result<(), AskStoreError> {
    sqlx::query(INSERT_VERSION)
        .bind(ask_id)
        .bind(version)
        .bind(job_id)
        .bind(key)
        .bind(spec_json)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn create_children(
    tx: &mut Transaction<'_, Postgres>,
    parent: &str,
    version: u32,
    plan: &PlanSpec,
    carried: &[(String, String)],
) -> Result<(), AskStoreError> {
    let version = version_i32(version)?;
    for embedded in &plan.open_decisions {
        let decision = &embedded.decision;
        let child_id = new_ask_id();
        let child_spec = AskSpec::Decision(decision.clone());
        let spec_json = String::from_utf8(
            child_spec
                .to_canonical_json()
                .map_err(|_| AskStoreError::Corrupt)?,
        )
        .map_err(|_| AskStoreError::Corrupt)?;
        sqlx::query(INSERT_CHILD)
            .bind(&child_id)
            .bind(decision.key.as_str())
            .bind(title_of(&child_spec))
            .bind(parent)
            .execute(&mut **tx)
            .await?;
        let job_id: String = sqlx::query_scalar("SELECT job_id FROM ask WHERE ask_id = $1")
            .bind(&child_id)
            .fetch_one(&mut **tx)
            .await?;
        insert_version(tx, &child_id, version, &job_id, None, &spec_json).await?;
        let earlier = carried
            .iter()
            .find(|(key, _)| key == decision.key.as_str())
            .filter(|(_, json)| {
                pick_of(json).is_some_and(|(pick, _)| {
                    decision
                        .options
                        .iter()
                        .any(|option| option.key.as_str() == pick)
                })
            });
        if let Some((_, json)) = earlier {
            sqlx::query(MARK_CHILD_ANSWERED)
                .bind(&child_id)
                .execute(&mut **tx)
                .await?;
            sqlx::query(SET_OUTCOME)
                .bind(&child_id)
                .bind(version)
                .bind(json)
                .execute(&mut **tx)
                .await?;
        }
    }
    Ok(())
}

async fn merge_children(
    tx: &mut Transaction<'_, Postgres>,
    ask_id: &str,
    version: i32,
    spec: &AskSpec,
    outcome: Outcome,
    redactor: &Redactor,
) -> Result<Outcome, AskStoreError> {
    let AskSpec::Plan(plan) = spec else {
        return Ok(outcome);
    };
    if plan.open_decisions.is_empty()
        || !matches!(outcome, Outcome::Approve | Outcome::Steer { .. })
    {
        return Ok(outcome);
    }
    let rows: Vec<(String, String)> = sqlx::query_as(CHILD_ANSWERS)
        .bind(ask_id)
        .bind(version)
        .fetch_all(&mut **tx)
        .await?;
    let mut value = match &outcome {
        Outcome::Steer { .. } => {
            serde_json::to_value(&outcome).map_err(|_| AskStoreError::Corrupt)?
        }
        _ => json!({"outcome": "steer", "step_edits": [], "decision_answers": []}),
    };
    let given: Vec<Value> = value
        .get("decision_answers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut merged = Vec::with_capacity(plan.open_decisions.len());
    for embedded in &plan.open_decisions {
        let key = embedded.decision.key.as_str();
        let supplied = given
            .iter()
            .find(|answer| answer.get("decision_key").and_then(Value::as_str) == Some(key))
            .cloned();
        let answer = supplied
            .or_else(|| {
                rows.iter()
                    .find(|(child_key, _)| child_key == key)
                    .and_then(|(_, json)| pick_of(json))
                    .map(|(pick, note)| {
                        let mut answer = json!({"decision_key": key, "key": pick});
                        if let (Some(note), Some(fields)) = (note, answer.as_object_mut()) {
                            fields.insert("note".to_owned(), Value::String(note));
                        }
                        answer
                    })
            })
            .ok_or(AskStoreError::NeedsAnswers)?;
        merged.push(answer);
    }
    if let Some(fields) = value.as_object_mut() {
        fields.insert("decision_answers".to_owned(), Value::Array(merged));
    }
    let bytes = serde_json::to_vec(&value).map_err(|_| AskStoreError::Corrupt)?;
    Outcome::from_json(&bytes, spec, redactor).map_err(|_| AskStoreError::Corrupt)
}
