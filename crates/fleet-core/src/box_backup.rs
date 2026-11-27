//! Limits of the managed box login backup (ADR-0131). The server, fleetd and the CLI share them.

use std::time::Duration;

/// Backups kept per box. A new backup prunes the oldest past this count.
pub const BOX_BACKUPS_KEPT: usize = 3;

/// The largest archive fleetd uploads, 31 MiB of gzip-compressed tar. The server counts the bytes
/// it receives against this cap.
pub const MAX_BOX_BACKUP_ARCHIVE_BYTES: usize = 31 * 1024 * 1024;

/// The largest stored ciphertext, 32 MiB. The cipher envelope adds less than the 1 MiB between
/// this cap and [`MAX_BOX_BACKUP_ARCHIVE_BYTES`].
pub const MAX_BOX_BACKUP_CIPHERTEXT_BYTES: usize = 32 * 1024 * 1024;

/// The largest data payload of one upload or download chunk.
pub const BOX_BACKUP_CHUNK_BYTES: usize = 256 * 1024;

/// How long a queued task waits for fleetd and how long a client RPC waits for the result.
pub const BOX_BACKUP_TASK_TTL: Duration = Duration::from_secs(120);

/// How many backup or restore tasks the server holds at once, across all boxes. A task holds up to
/// one archive in memory.
pub const MAX_BOX_BACKUPS_IN_FLIGHT: usize = 8;

/// The `FAILED_PRECONDITION` text of every backup RPC while the server has no backup key. The
/// server sends it and the CLI matches it, so the CLI can tell this refusal from a busy box.
pub const BOX_BACKUP_KEY_OFF_TEXT: &str = "box backups are off: the server has no backup key";
