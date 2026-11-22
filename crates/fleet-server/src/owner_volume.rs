//! Per-owner volume clocks (ADR-0111): the `owner_volume` table.
//!
//! An owner's scratch claim and home volume outlive the pod. When the pod goes away
//! [`OwnerVolumes::pod_gone`] starts a scratch clock and a home clock on the database clock;
//! when a pod is created again [`OwnerVolumes::pod_created`] clears both. An expiry pass lists
//! the owners that are due and clears one clock with [`OwnerVolumes::expire_scratch`] or
//! [`OwnerVolumes::expire_home`]. Each of those rechecks `expires < now()` in the statement
//! that clears the clock, so an expiry that races a resume deletes nothing: the resume clears
//! the clock first and the expiry matches no row. The pass holds the create advisory lock.

use sqlx::{PgPool, Postgres, Transaction};

use crate::managed_box::ManagedBoxError;

/// Scratch claim lifetime after the pod goes away: 24 hours.
pub const DEFAULT_SCRATCH_TTL_SECS: i64 = 24 * 60 * 60;

/// Home volume lifetime after the pod goes away: 30 days.
pub const DEFAULT_HOME_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// Most owners an expiry list returns.
pub const MAX_DUE_OWNERS: i64 = 1000;

const START_CLOCKS: &str = "\
INSERT INTO owner_volume (owner_user_id, scratch_expires_at, home_expires_at, paused_at) \
VALUES ($1, now() + $2 * interval '1 second', now() + $3 * interval '1 second', \
CASE WHEN $4 THEN now() END) \
ON CONFLICT (owner_user_id) DO UPDATE SET \
scratch_expires_at = excluded.scratch_expires_at, home_expires_at = excluded.home_expires_at, \
paused_at = excluded.paused_at";

const CLEAR_CLOCKS: &str = "\
UPDATE owner_volume SET scratch_expires_at = NULL, home_expires_at = NULL, paused_at = NULL \
WHERE owner_user_id = $1";

const EXPIRE_SCRATCH: &str = "\
UPDATE owner_volume SET scratch_expires_at = NULL \
WHERE owner_user_id = $1 AND scratch_expires_at < now()";

const EXPIRE_HOME: &str = "\
UPDATE owner_volume SET home_expires_at = NULL, paused_at = NULL \
WHERE owner_user_id = $1 AND home_expires_at < now()";

const GONE_PAUSED_BOX: &str = "\
UPDATE managed_box SET state = 'gone', retire_reason = 'home_expired' \
WHERE owner_user_id = $1 AND state = 'paused'";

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

/// One `owner_volume` row. Times are as Postgres renders them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerVolume {
    /// The owner.
    pub owner_user_id: i64,
    /// When the scratch claim expires, while its clock runs.
    pub scratch_expires_at: Option<String>,
    /// When the home volume expires, while its clock runs.
    pub home_expires_at: Option<String>,
    /// When the owner's box paused, while it is paused.
    pub paused_at: Option<String>,
}

type VolumeRow = (i64, Option<String>, Option<String>, Option<String>);

pub(crate) async fn start_clocks(
    tx: &mut Transaction<'_, Postgres>,
    owner_user_id: i64,
    ttls: VolumeTtls,
    paused: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(START_CLOCKS)
        .bind(owner_user_id)
        .bind(ttls.scratch_secs)
        .bind(ttls.home_secs)
        .bind(paused)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn clear_clocks(
    tx: &mut Transaction<'_, Postgres>,
    owner_user_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(CLEAR_CLOCKS)
        .bind(owner_user_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Reads and writes `owner_volume` rows.
#[derive(Clone)]
pub struct OwnerVolumes {
    pool: PgPool,
}

impl OwnerVolumes {
    /// A store over `pool`.
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Starts the scratch and home clocks of an owner whose pod went away without a pause
    /// (a lost or retired box), replacing clocks already running.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`], and [`ManagedBoxError::NoSuchOwner`] for an unknown
    /// owner.
    pub async fn pod_gone(
        &self,
        owner_user_id: i64,
        ttls: VolumeTtls,
    ) -> Result<(), ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        start_clocks(&mut tx, owner_user_id, ttls, false)
            .await
            .map_err(|e| match &e {
                sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                    ManagedBoxError::NoSuchOwner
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
    pub async fn pod_created(&self, owner_user_id: i64) -> Result<(), ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        clear_clocks(&mut tx, owner_user_id).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The row of `owner_user_id`, or `None`.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn get(&self, owner_user_id: i64) -> Result<Option<OwnerVolume>, ManagedBoxError> {
        let found: Option<VolumeRow> = sqlx::query_as(
            "SELECT owner_user_id, scratch_expires_at::text, home_expires_at::text, \
             paused_at::text FROM owner_volume WHERE owner_user_id = $1",
        )
        .bind(owner_user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(
            found.map(|(owner_user_id, scratch, home, paused)| OwnerVolume {
                owner_user_id,
                scratch_expires_at: scratch,
                home_expires_at: home,
                paused_at: paused,
            }),
        )
    }

    /// The owners whose scratch clock has run out on the database clock, at most
    /// [`MAX_DUE_OWNERS`].
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn scratch_due(&self) -> Result<Vec<i64>, ManagedBoxError> {
        Ok(sqlx::query_scalar(
            "SELECT owner_user_id FROM owner_volume WHERE scratch_expires_at < now() \
             ORDER BY scratch_expires_at LIMIT $1",
        )
        .bind(MAX_DUE_OWNERS)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The owners whose home clock has run out on the database clock, at most
    /// [`MAX_DUE_OWNERS`].
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn home_due(&self) -> Result<Vec<i64>, ManagedBoxError> {
        Ok(sqlx::query_scalar(
            "SELECT owner_user_id FROM owner_volume WHERE home_expires_at < now() \
             ORDER BY home_expires_at LIMIT $1",
        )
        .bind(MAX_DUE_OWNERS)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Clears the scratch clock when it has run out and returns whether it did. Delete the
    /// claim only on `true`.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn expire_scratch(&self, owner_user_id: i64) -> Result<bool, ManagedBoxError> {
        let done = sqlx::query(EXPIRE_SCRATCH)
            .bind(owner_user_id)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 1)
    }

    /// Clears the home clock when it has run out, moves the owner's `paused` box to `gone`
    /// with the retire reason `home_expired` in the same transaction, and returns whether the
    /// clock expired. Delete the home volume only on `true`. A box that is not `paused` is
    /// left as it is.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedBoxError::Db`].
    pub async fn expire_home(&self, owner_user_id: i64) -> Result<bool, ManagedBoxError> {
        let mut tx = self.pool.begin().await?;
        let cleared = sqlx::query(EXPIRE_HOME)
            .bind(owner_user_id)
            .execute(&mut *tx)
            .await?;
        if cleared.rows_affected() != 1 {
            return Ok(false);
        }
        sqlx::query(GONE_PAUSED_BOX)
            .bind(owner_user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }
}
