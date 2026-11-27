//! Receiving one backup upload (ADR-0131).

use fleet_core::box_backup::MAX_BOX_BACKUP_ARCHIVE_BYTES;
use fleet_proto::v1::BoxBackupInfo;

use super::{BackupError, BoxBackups, BoxRow};

/// The bytes of one upload stream. The size cap counts the bytes received here, never a size the
/// client claims. Any failure ends the task, so the waiting client gets its answer at once.
#[derive(Debug)]
pub struct Upload {
    backups: BoxBackups,
    owner: i64,
    row: BoxRow,
    task_id: Option<String>,
    data: Vec<u8>,
    cap: usize,
}

impl Upload {
    /// Starts an upload for the box of `row`, owned by `owner`.
    #[must_use]
    pub fn new(backups: BoxBackups, owner: i64, row: BoxRow) -> Self {
        Self {
            backups,
            owner,
            row,
            task_id: None,
            data: Vec::new(),
            cap: MAX_BOX_BACKUP_ARCHIVE_BYTES,
        }
    }

    /// Replaces the byte cap, for tests.
    #[must_use]
    pub fn with_cap(mut self, cap: usize) -> Self {
        self.cap = cap;
        self
    }

    /// Takes one chunk. The first chunk names the task; a later chunk leaves `task_id` empty.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] for a task the box was not offered or one that is gone,
    /// [`BackupError::BadChunk`] for an empty chunk after the first and [`BackupError::TooLarge`]
    /// when the total passes the cap. The task ends with the same error.
    pub fn push(&mut self, task_id: &str, data: &[u8]) -> Result<(), BackupError> {
        let result = self.take(task_id, data);
        if let Err(err) = result {
            self.abort(err)?;
        }
        result
    }

    fn take(&mut self, task_id: &str, data: &[u8]) -> Result<(), BackupError> {
        match &self.task_id {
            None => {
                self.backups
                    .broker()
                    .begin_upload(self.row.id, task_id)
                    .map_err(|_| BackupError::BadTask)?;
                self.task_id = Some(task_id.to_owned());
            }
            Some(first) if !task_id.is_empty() && task_id != first => {
                return Err(BackupError::BadTask);
            }
            Some(_) if data.is_empty() => return Err(BackupError::BadChunk),
            Some(_) => {}
        }
        if self.data.len().saturating_add(data.len()) > self.cap {
            return Err(BackupError::TooLarge);
        }
        self.data.extend_from_slice(data);
        Ok(())
    }

    /// Ends the task with `err` once it is known.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] when the task is already gone or its client has left.
    pub fn abort(&self, err: BackupError) -> Result<(), BackupError> {
        self.task_id.as_ref().map_or(Ok(()), |id| {
            self.backups.broker().finish(self.row.id, id, Err(err))
        })
    }

    /// Takes the task out of the broker, checks the box is still idle, encrypts, stores and then
    /// wakes the client. A task that timed out or whose client left stores nothing.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] when no chunk arrived or the task is gone,
    /// [`BackupError::TooLarge`] for an empty archive, [`BackupError::NotReady`] or
    /// [`BackupError::Busy`] when the box changed, and the store and cipher errors. The client
    /// hears the same error.
    pub async fn finish(mut self) -> Result<BoxBackupInfo, BackupError> {
        let Some(task_id) = self.task_id.take() else {
            return Err(BackupError::BadTask);
        };
        let claim = self.backups.broker().claim(self.row.id, &task_id)?;
        let data = std::mem::take(&mut self.data);
        let stored = seal_and_store(&self.backups, self.owner, &self.row, data).await;
        claim.reply(stored.clone())?;
        stored
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if let Some(id) = &self.task_id {
            self.backups.broker().release(self.row.id, id);
        }
    }
}

async fn seal_and_store(
    backups: &BoxBackups,
    owner: i64,
    row: &BoxRow,
    data: Vec<u8>,
) -> Result<BoxBackupInfo, BackupError> {
    if data.is_empty() {
        return Err(BackupError::TooLarge);
    }
    backups.store().ensure_idle(row.id).await?;
    let key = backups.key().clone();
    let sealed = tokio::task::spawn_blocking(move || key.seal(&data))
        .await
        .map_err(|_| BackupError::Crypto)??;
    backups.store().insert(owner, row, &sealed).await
}
