//! Per-box volume clocks (ADR-0111): the `box_volume` table.
//!
//! A box's scratch claim and home volume outlive its pod. When the pod goes away
//! [`BoxVolumes::pod_gone`] starts a scratch clock and a home clock on the database clock;
//! when a pod is created again [`BoxVolumes::pod_created`] clears both. An expiry pass lists
//! the boxes that are due and clears one clock with [`BoxVolumes::expire_scratch`] or
//! [`BoxVolumes::expire_home`]. Each of those rechecks `expires < now()` in the statement
//! that clears the clock, so an expiry that races a resume deletes nothing: the resume clears
//! the clock first and the expiry matches no row. The pass holds the create advisory lock.

use sqlx::{PgPool, Postgres, Transaction};

use crate::managed_box::ManagedBoxError;

/// Scratch claim lifetime after the pod goes away: 24 hours.
pub const DEFAULT_SCRATCH_TTL_SECS: i64 = 24 * 60 * 60;

/// Home volume lifetime after the pod goes away: 30 days.
pub const DEFAULT_HOME_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// Most boxes an expiry list returns.
pub const MAX_DUE_BOXES: i64 = 1000;

const START_CLOCKS: &str = "\
INSERT INTO box_volume (box_id, scratch_expires_at, home_expires_at, paused_at) \
VALUES ($1, now() + $2 * interval '1 second', now() + $3 * interval '1 second', \
CASE WHEN $4 THEN now() END) \
ON CONFLICT (box_id) DO UPDATE SET \
scratch_expires_at = excluded.scratch_expires_at, home_expires_at = excluded.home_expires_at, \
paused_at = excluded.paused_at";

const CLEAR_CLOCKS: &str = "\
UPDATE box_volume SET scratch_expires_at = NULL, home_expires_at = NULL, paused_at = NULL \
WHERE box_id = $1";

const EXPIRE_SCRATCH: &str = "\
UPDATE box_volume SET scratch_expires_at = NULL \
WHERE box_id = $1 AND scratch_expires_at < now()";

const EXPIRE_HOME: &str = "\
UPDATE box_volume SET home_expires_at = NULL, paused_at = NULL \
WHERE box_id = $1 AND home_expires_at < now()";

const GONE_PAUSED_BOX: &str = "\
UPDATE managed_box SET state = 'gone', retire_reason = 'home_expired' \
WHERE id = $1 AND state = 'paused'";

/// How long the scratch claim and the home volume live after the pod goes away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeTtls {
    /// Seconds until the scratch claim expires.
    pub scratch_secs: i64,
    /// Seconds until the home volume expires.
    pub home_secs: i64,
}

impl Default for VolumeTtls {
    fn default() -> Self {
        Self {
            scratch_secs: DEFAULT_SCRATCH_TTL_SECS,
            home_secs: DEFAULT_HOME_TTL_SECS,
        }
    }
}

/// One `box_volume` row. Times are as Postgres renders them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxVolume {
    /// The box.
    pub box_id: i64,
    /// When the scratch claim expires, while its clock runs.
    pub scratch_expires_at: Option<String>,
    /// When the home volume expires, while its clock runs.
    pub home_expires_at: Option<String>,
    /// When the box paused, while it is paused.
    pub paused_at: Option<String>,
}

type VolumeRow = (i64, Option<String>, Option<String>, Option<String>);

pub(crate) async fn start_clocks(
    tx: &mut Transaction<'_, Postgres>,
    box_id: i64,
    ttls: VolumeTtls,
    paused: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(START_CLOCKS)
        .bind(box_id)
        .bind(ttls.scratch_secs)
        .bind(ttls.home_secs)
        .bind(paused)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn clear_clocks(
    tx: &mut Transaction<'_, Postgres>,
    box_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(CLEAR_CLOCKS)
        .bind(box_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Reads and writes `box_volume` rows.
#[derive(Clone)]
pub struct BoxVolumes {
    pool: PgPool,
}

impl BoxVolumes {
    /// A store over `pool`.
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Starts the scratch and home clocks of a box whose pod went away without a pause
    /// (a lost, failed or retired box), replacing clocks already running.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`], and [`ManagedBoxError::NoSuchBox`] for an unknown
    /// box.
    pub async fn pod_gone(&self, box_id: i64, ttls: VolumeTtls) -> Result<(), ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        start_clocks(&mut tx, box_id, ttls, false)
            .await
            .map_err(|e| match &e {
                sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                    ManagedBoxError::NoSuchBox
                }
                _ => ManagedBoxError::Db(e),
            })?;
        tx.commit().await?;
        Ok(())
    }

    /// Clears both clocks and `paused_at`: a pod exists again.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn pod_created(&self, box_id: i64) -> Result<(), ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        clear_clocks(&mut tx, box_id).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The row of `box_id`, or `None`.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn get(&self, box_id: i64) -> Result<Option<BoxVolume>, ManagedBoxError> {
        let found: Option<VolumeRow> = sqlx::query_as(
            "SELECT box_id, scratch_expires_at::text, home_expires_at::text, \
             paused_at::text FROM box_volume WHERE box_id = $1",
        )
        .bind(box_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.map(|(box_id, scratch, home, paused)| BoxVolume {
            box_id,
            scratch_expires_at: scratch,
            home_expires_at: home,
            paused_at: paused,
        }))
    }

    /// The boxes whose scratch clock has run out on the database clock, at most
    /// [`MAX_DUE_BOXES`].
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn scratch_due(&self) -> Result<Vec<i64>, ManagedBoxError> {
        Ok(sqlx::query_scalar(
            "SELECT box_id FROM box_volume WHERE scratch_expires_at < now() \
             ORDER BY scratch_expires_at LIMIT $1",
        )
        .bind(MAX_DUE_BOXES)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The boxes whose home clock has run out on the database clock, at most
    /// [`MAX_DUE_BOXES`].
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn home_due(&self) -> Result<Vec<i64>, ManagedBoxError> {
        Ok(sqlx::query_scalar(
            "SELECT box_id FROM box_volume WHERE home_expires_at < now() \
             ORDER BY home_expires_at LIMIT $1",
        )
        .bind(MAX_DUE_BOXES)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Clears the scratch clock when it has run out and returns whether it did. Delete the
    /// claim only on `true`.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn expire_scratch(&self, box_id: i64) -> Result<bool, ManagedBoxError> {
        let done = sqlx::query(EXPIRE_SCRATCH)
            .bind(box_id)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 1)
    }

    /// Clears the home clock when it has run out, moves the `paused` box to `gone`
    /// with the retire reason `home_expired` in the same transaction, and returns whether the
    /// clock expired. Delete the home volume only on `true`. A box that is not `paused` is
    /// left as it is.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn expire_home(&self, box_id: i64) -> Result<bool, ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        let cleared = sqlx::query(EXPIRE_HOME)
            .bind(box_id)
            .execute(&mut *tx)
            .await?;
        if cleared.rows_affected() != 1 {
            return Ok(false);
        }
        sqlx::query(GONE_PAUSED_BOX)
            .bind(box_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }
}
