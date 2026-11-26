//! The SQL behind the box lifecycle passes of [`super::manager::BoxManager`] (ADR-0111).
//!
//! A parked Job is a `RUNNING` Job whose box row is `paused`. Pausing extends its lease, so the
//! lease reaper does not mark it `LOST`, and its open Ask stays open because the Job state and
//! attempt do not change. Resuming puts it back to `QUEUED` once the Ask is no longer open, and
//! the next claim carries its [`fleet_proto::ResumeInfo`]. Every timestamp comes from the
//! Postgres clock. Every statement binds server-side ids and fixed text only.

use sqlx::PgPool;

use crate::managed_box::ManagedBoxError;

/// The reason a Job fails when its box's home volume expires.
pub const HOME_EXPIRED_REASON: &str = "home volume expired";

macro_rules! open_ask {
    () => {
        "EXISTS (SELECT 1 FROM ask a WHERE a.job_id = j.job_id AND a.attempt = j.attempt \
         AND a.parent_ask_id IS NULL AND a.state IN ('open', 'rerolling'))"
    };
}

const PAUSE_PLAN: &str = concat!(
    "WITH b AS (SELECT * FROM managed_box WHERE id = $1 AND state = 'ready'), \
ask_jobs AS (SELECT j.job_id, j.checkpoint_acked_at, \
(SELECT max(v.created_at) FROM ask_version v JOIN ask a ON a.ask_id = v.ask_id \
WHERE a.job_id = j.job_id AND a.attempt = j.attempt AND a.parent_ask_id IS NULL \
AND a.state IN ('open', 'rerolling')) AS asked_at \
FROM b JOIN jobs j ON j.box = b.name AND j.user_id = b.owner_user_id AND j.state = 'RUNNING' \
WHERE ",
    open_ask!(),
    ") \
SELECT \
(EXISTS (SELECT 1 FROM b JOIN jobs j ON j.box = b.name AND j.user_id = b.owner_user_id \
AND j.state = 'RUNNING' WHERE NOT ",
    open_ask!(),
    ") \
OR EXISTS (SELECT 1 FROM b JOIN jobs j ON j.user_id = b.owner_user_id AND j.state = 'QUEUED') \
OR EXISTS (SELECT 1 FROM b JOIN shell_session s ON s.managed_box_id = b.id AND s.ended_at IS NULL) \
OR EXISTS (SELECT 1 FROM ask_jobs WHERE checkpoint_acked_at IS NULL OR checkpoint_acked_at < asked_at)), \
(SELECT EXTRACT(EPOCH FROM (greatest(\
greatest(coalesce(b.ready_at, b.created_at), \
(SELECT max(j.finished_at) FROM jobs j WHERE j.box = b.name AND j.user_id = b.owner_user_id)) \
+ $2 * interval '1 second', \
(SELECT max(checkpoint_acked_at) FROM ask_jobs) + $3 * interval '1 second') - now()))::bigint FROM b) \
WHERE EXISTS (SELECT 1 FROM b)"
);

const PARK: &str = concat!(
    "UPDATE jobs j SET lease_expires_at = now() + $3 * interval '1 second' \
WHERE j.box = $1 AND j.user_id = $2 AND j.state = 'RUNNING' AND ",
    open_ask!()
);

const RESUME_PENDING: &str = concat!(
    "SELECT EXISTS (SELECT 1 FROM jobs j WHERE j.user_id = $1 AND j.box = $2 \
AND j.state = 'RUNNING' AND NOT ",
    open_ask!(),
    ") OR EXISTS (SELECT 1 FROM jobs j WHERE j.user_id = $1 AND j.state = 'QUEUED' \
AND (j.not_before IS NULL OR j.not_before <= now()))"
);

const REQUEUE_PARKED: &str = concat!(
    "UPDATE jobs j SET state = 'QUEUED', box = '', lease_expires_at = NULL \
WHERE j.user_id = $1 AND j.box = $2 AND j.state = 'RUNNING' AND NOT ",
    open_ask!()
);

const FAIL_PARKED: &str = "\
UPDATE jobs j SET state = 'FAILED', error = $2, finished_at = now(), lease_expires_at = NULL \
FROM managed_box b WHERE b.id = $1 AND b.state = 'paused' AND j.user_id = b.owner_user_id \
AND j.box = b.name AND j.state = 'RUNNING'";

const FAIL_LOGINS: &str = "\
UPDATE credentials c SET login_state = 'auth_failed', login_checked_at = now() \
FROM managed_box b WHERE b.id = $1 AND c.user_id = b.owner_user_id AND c.login_box = b.name \
AND c.kind = 'claude_login' AND c.tombstoned_at IS NULL AND c.login_state IS DISTINCT FROM 'auth_failed'";

const ROLL_BLOCKED: &str = "\
SELECT EXISTS (SELECT 1 FROM managed_box b JOIN jobs j ON j.box = b.name \
AND j.user_id = b.owner_user_id AND j.state IN ('QUEUED', 'RUNNING') WHERE b.id = $1) \
OR EXISTS (SELECT 1 FROM shell_session s WHERE s.managed_box_id = $1 AND s.ended_at IS NULL)";

const ACTIVE_POD: &str = "\
SELECT EXISTS (SELECT 1 FROM managed_box WHERE id = $1 \
AND state IN ('requested', 'creating', 'starting', 'ready', 'draining'))";

/// Whether a ready box may pause now, from its Jobs, shells and timers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PausePlan {
    /// A running Job, a queued Job, an open shell or an Ask without a fresh checkpoint ack
    /// keeps the pod.
    pub blocked: bool,
    /// Seconds until the pause deadline. Zero or less means it has passed.
    pub secs_left: i64,
}

/// The lifecycle statements over one pool.
#[derive(Clone)]
pub struct Lifecycle {
    pool: PgPool,
}

impl Lifecycle {
    /// A store over `pool`.
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The pause plan of a `ready` box: `None` when the row is not `ready`. A box with an open
    /// Ask and no checkpoint ack newer than the Ask is blocked, so the server never pauses
    /// without an ack. The deadline is the later of the Ask timer (after the newest ack of an
    /// open Ask) and the idle timer (after the last Job finished, or the box became ready).
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn pause_plan(
        &self,
        box_id: i64,
        ask_secs: i64,
        idle_secs: i64,
    ) -> Result<Option<PausePlan>, ManagedBoxError> {
        let found: Option<(bool, Option<i64>)> = sqlx::query_as(PAUSE_PLAN)
            .bind(box_id)
            .bind(idle_secs)
            .bind(ask_secs)
            .fetch_optional(&self.pool)
            .await?;
        Ok(found.map(|(blocked, secs)| PausePlan {
            blocked,
            secs_left: secs.unwrap_or(i64::MAX),
        }))
    }

    /// Extends the lease of the box's Jobs that wait on an open Ask, so the lease reaper keeps
    /// them while no pod runs.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn park(
        &self,
        box_name: &str,
        owner: i64,
        lease_secs: i64,
    ) -> Result<u64, ManagedBoxError> {
        Ok(sqlx::query(PARK)
            .bind(box_name)
            .bind(owner)
            .bind(lease_secs)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    /// Whether a paused box has work: a parked Job whose Ask closed, or a queued Job.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn resume_pending(
        &self,
        owner: i64,
        box_name: &str,
    ) -> Result<bool, ManagedBoxError> {
        Ok(sqlx::query_scalar(RESUME_PENDING)
            .bind(owner)
            .bind(box_name)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Puts parked Jobs whose Ask closed back to `QUEUED` for the next claim.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn requeue_parked(&self, owner: i64, box_name: &str) -> Result<u64, ManagedBoxError> {
        Ok(sqlx::query(REQUEUE_PARKED)
            .bind(owner)
            .bind(box_name)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    /// Fails the parked Jobs of a `paused` box with [`HOME_EXPIRED_REASON`] and marks the Claude
    /// logins made on that box's home `auth_failed`. Other boxes of the owner are left alone.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn expire_home_effects(&self, box_id: i64) -> Result<(), ManagedBoxError> {
        sqlx::query(FAIL_PARKED)
            .bind(box_id)
            .bind(HOME_EXPIRED_REASON)
            .execute(&self.pool)
            .await?;
        sqlx::query(FAIL_LOGINS)
            .bind(box_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Whether an image roll must wait for the box: a Job that is `QUEUED` or `RUNNING` on it,
    /// which includes one parked on an open Ask, or an open shell. Idle timers do not count.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn roll_blocked(&self, box_id: i64) -> Result<bool, ManagedBoxError> {
        Ok(sqlx::query_scalar(ROLL_BLOCKED)
            .bind(box_id)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Whether the box row holds or is making a pod.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn has_active_pod(&self, box_id: i64) -> Result<bool, ManagedBoxError> {
        Ok(sqlx::query_scalar(ACTIVE_POD)
            .bind(box_id)
            .fetch_one(&self.pool)
            .await?)
    }
}
