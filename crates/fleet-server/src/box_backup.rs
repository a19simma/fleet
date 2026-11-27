//! Managed Box login backup (ADR-0131): an encrypted copy of the Claude login files of a box
//! that the owner restores into a box later.
//!
//! The server never dials fleetd. A client RPC queues one task per box in the [`Broker`] and
//! waits; fleetd polls, then uploads the archive or downloads it. The server encrypts on receipt
//! with the backup certificate and decrypts only to serve a restore. Every error here maps to a
//! fixed status text, so no archive byte, path or client value reaches a client.

mod broker;
mod key;
mod store;
mod upload;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub use broker::{Broker, Offer, Task};
pub use key::{BackupKey, CERT_FILE, CryptoError, KEY_FILE, KeyError};
pub use store::{BackupStore, BoxRow, StoredBackup};
pub use upload::Upload;

/// Variable that names the directory holding `tls.crt` and `tls.key` of the backup certificate.
/// Unset or empty turns the backup RPCs off.
pub const BACKUP_KEY_DIR_VAR: &str = "FLEET_BACKUP_KEY_DIR";

/// Why a backup call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackupError {
    /// No backup key is configured.
    Off,
    /// The box is unknown, deleted for this use, or another user's.
    NoSuchBox,
    /// No backup of the caller matches.
    NoSuchBackup,
    /// The box is not `ready`.
    NotReady,
    /// The box has a non-terminal Job or an open shell.
    Busy,
    /// The box already has a backup task pending.
    TaskPending,
    /// The archive is empty or over the cap.
    TooLarge,
    /// fleetd did not finish in time.
    TimedOut,
    /// fleetd reported a failure.
    Failed,
    /// The task id is unknown, belongs to another box, or has the wrong kind or state.
    BadTask,
    /// A later upload chunk carried no bytes.
    BadChunk,
    /// The server already holds the most transfers it allows.
    TooManyTransfers,
    /// The cipher refused.
    Crypto,
    /// The store failed.
    Storage,
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => "box backups are off: the server has no backup key",
            Self::NoSuchBox => "no such box",
            Self::NoSuchBackup => "no such backup",
            Self::NotReady => "the box is not ready",
            Self::Busy => "the box has a running job or an open shell",
            Self::TaskPending => "a backup task is already pending for this box",
            Self::TooLarge => "the archive is empty or over the size cap",
            Self::TimedOut => "the box did not answer in time",
            Self::Failed => "the box could not finish the task",
            Self::BadTask => "no such task for this box",
            Self::BadChunk => "an upload chunk after the first carried no bytes",
            Self::TooManyTransfers => "too many backups are in flight, try again later",
            Self::Crypto => "the archive cannot be encrypted or decrypted",
            Self::Storage => "box backup store error",
        })
    }
}

impl std::error::Error for BackupError {}

impl From<sqlx::Error> for BackupError {
    fn from(_: sqlx::Error) -> Self {
        Self::Storage
    }
}

impl From<CryptoError> for BackupError {
    fn from(_: CryptoError) -> Self {
        Self::Crypto
    }
}

/// Everything the backup RPCs share: the key, the store and the task broker.
#[derive(Debug, Clone)]
pub struct BoxBackups {
    key: Arc<BackupKey>,
    store: BackupStore,
    broker: Arc<Broker>,
    wait: Duration,
}

impl BoxBackups {
    /// Builds the service over `pool` and `key`. A client RPC waits
    /// [`fleet_core::box_backup::BOX_BACKUP_TASK_TTL`] for fleetd.
    #[must_use]
    pub fn new(pool: sqlx::PgPool, key: BackupKey) -> Self {
        Self {
            key: Arc::new(key),
            store: BackupStore::new(pool),
            broker: Arc::new(Broker::default()),
            wait: fleet_core::box_backup::BOX_BACKUP_TASK_TTL,
        }
    }

    /// Replaces the wait, for tests.
    #[must_use]
    pub fn with_wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// The key pair.
    #[must_use]
    pub fn key(&self) -> &BackupKey {
        &self.key
    }

    /// The store.
    #[must_use]
    pub fn store(&self) -> &BackupStore {
        &self.store
    }

    /// The task broker.
    #[must_use]
    pub fn broker(&self) -> &Broker {
        &self.broker
    }

    /// How long a client RPC waits for fleetd.
    #[must_use]
    pub fn wait(&self) -> Duration {
        self.wait
    }
}
