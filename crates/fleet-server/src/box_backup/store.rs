//! The `box_backup` table (ADR-0131). Every statement is scoped by the owner, so a box or a
//! backup of another user answers like an unknown one.

use fleet_core::box_backup::{BOX_BACKUPS_KEPT, MAX_BOX_BACKUP_CIPHERTEXT_BYTES};
use fleet_proto::v1::BoxBackupInfo;
use sqlx::PgPool;

use super::BackupError;
use crate::managed_box::ROLL_BLOCKED;

const BOX_OF_OWNER: &str = "SELECT id, name, state FROM managed_box \
     WHERE owner_user_id = $1 AND name = $2 ORDER BY id DESC LIMIT 1";
const STATE: &str = "SELECT state FROM managed_box WHERE id = $1";
const INSERT: &str = "INSERT INTO box_backup (owner, box_id, size, blob) \
     VALUES ($1, $2, octet_length($3), $3) \
     RETURNING id, (extract(epoch FROM created_at) * 1000)::bigint";
const PRUNE: &str = "DELETE FROM box_backup WHERE box_id = $1 AND id NOT IN \
     (SELECT id FROM box_backup WHERE box_id = $1 ORDER BY id DESC LIMIT $2)";
const LIST: &str = "SELECT b.id, m.name, (extract(epoch FROM b.created_at) * 1000)::bigint, b.size \
     FROM box_backup b JOIN managed_box m ON m.id = b.box_id \
     WHERE b.owner = $1 AND b.box_id = $2 ORDER BY b.id DESC LIMIT $3";
const NEWEST: &str = "SELECT b.id FROM box_backup b WHERE b.owner = $1 ORDER BY b.id DESC LIMIT 1";
const GET: &str = "SELECT b.id, m.name, (extract(epoch FROM b.created_at) * 1000)::bigint, b.size, b.blob \
     FROM box_backup b JOIN managed_box m ON m.id = b.box_id WHERE b.owner = $1 AND b.id = $2";
const PURGE: &str = "DELETE FROM box_backup WHERE owner = $1 AND box_id = $2";

/// A managed box row of the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxRow {
    /// `managed_box.id`.
    pub id: i64,
    /// The box name.
    pub name: String,
    /// The lifecycle state.
    pub state: String,
}

/// One stored backup with its ciphertext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBackup {
    /// The listing fields.
    pub info: BoxBackupInfo,
    /// The sealed envelope.
    pub sealed: Vec<u8>,
}

/// The table access.
#[derive(Debug, Clone)]
pub struct BackupStore {
    pool: PgPool,
}

fn info(
    id: i64,
    box_name: String,
    created_ms: i64,
    size: i64,
) -> Result<BoxBackupInfo, BackupError> {
    Ok(BoxBackupInfo {
        id: u64::try_from(id).map_err(|_| BackupError::Storage)?,
        box_name,
        created_at_ms: u64::try_from(created_ms).map_err(|_| BackupError::Storage)?,
        size_bytes: u64::try_from(size).map_err(|_| BackupError::Storage)?,
        skipped: Vec::new(),
    })
}

impl BackupStore {
    /// Builds the store over `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The newest managed box row of `owner` named `name`, in any state.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::NoSuchBox`] for an unknown name and for another user's box.
    pub async fn box_of(&self, owner: i64, name: &str) -> Result<BoxRow, BackupError> {
        sqlx::query_as::<_, (i64, String, String)>(BOX_OF_OWNER)
            .bind(owner)
            .bind(name)
            .fetch_optional(&self.pool)
            .await?
            .map(|(id, name, state)| BoxRow { id, name, state })
            .ok_or(BackupError::NoSuchBox)
    }

    /// Checks that the box is `ready` with no queued or running Job and no open shell.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::NotReady`] or [`BackupError::Busy`].
    pub async fn ensure_idle(&self, box_id: i64) -> Result<(), BackupError> {
        let state: Option<String> = sqlx::query_scalar(STATE)
            .bind(box_id)
            .fetch_optional(&self.pool)
            .await?;
        if state.as_deref() != Some("ready") {
            return Err(BackupError::NotReady);
        }
        let blocked: bool = sqlx::query_scalar(ROLL_BLOCKED)
            .bind(box_id)
            .fetch_one(&self.pool)
            .await?;
        if blocked {
            return Err(BackupError::Busy);
        }
        Ok(())
    }

    /// Stores `sealed` for the box and prunes the box to the newest [`BOX_BACKUPS_KEPT`], in one
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::TooLarge`] for an empty or oversize blob.
    pub async fn insert(
        &self,
        owner: i64,
        target: &BoxRow,
        sealed: &[u8],
    ) -> Result<BoxBackupInfo, BackupError> {
        if sealed.is_empty() || sealed.len() > MAX_BOX_BACKUP_CIPHERTEXT_BYTES {
            return Err(BackupError::TooLarge);
        }
        let mut tx = self.pool.begin().await?;
        let (id, created): (i64, i64) = sqlx::query_as(INSERT)
            .bind(owner)
            .bind(target.id)
            .bind(sealed)
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query(PRUNE)
            .bind(target.id)
            .bind(i64::try_from(BOX_BACKUPS_KEPT).unwrap_or(i64::MAX))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        info(
            id,
            target.name.clone(),
            created,
            i64::try_from(sealed.len()).map_err(|_| BackupError::Storage)?,
        )
    }

    /// The backups of `box_id`, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::Storage`].
    pub async fn list(&self, owner: i64, box_id: i64) -> Result<Vec<BoxBackupInfo>, BackupError> {
        let rows: Vec<(i64, String, i64, i64)> = sqlx::query_as(LIST)
            .bind(owner)
            .bind(box_id)
            .bind(i64::try_from(BOX_BACKUPS_KEPT).unwrap_or(i64::MAX))
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|(id, name, created, size)| info(id, name, created, size))
            .collect()
    }

    /// The id of the newest backup of `owner` across all their boxes.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::NoSuchBackup`] when the owner has none.
    pub async fn newest(&self, owner: i64) -> Result<u64, BackupError> {
        let id: Option<i64> = sqlx::query_scalar(NEWEST)
            .bind(owner)
            .fetch_optional(&self.pool)
            .await?;
        id.and_then(|id| u64::try_from(id).ok())
            .ok_or(BackupError::NoSuchBackup)
    }

    /// One backup of `owner` with its ciphertext.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::NoSuchBackup`] for an unknown id and for another user's.
    pub async fn get(&self, owner: i64, id: u64) -> Result<StoredBackup, BackupError> {
        let id = i64::try_from(id).map_err(|_| BackupError::NoSuchBackup)?;
        let row: Option<(i64, String, i64, i64, Vec<u8>)> = sqlx::query_as(GET)
            .bind(owner)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        let (id, name, created, size, sealed) = row.ok_or(BackupError::NoSuchBackup)?;
        Ok(StoredBackup {
            info: info(id, name, created, size)?,
            sealed,
        })
    }

    /// Deletes every backup of `owner` for the box and returns the count.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::Storage`].
    pub async fn purge(&self, owner: i64, box_id: i64) -> Result<u64, BackupError> {
        Ok(sqlx::query(PURGE)
            .bind(owner)
            .bind(box_id)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }
}
