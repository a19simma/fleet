//! The advisory single-writer lock: an exclusive `flock` on the store's `lock` file.
//!
//! The kernel drops the lock when the holding descriptor closes, so a killed holder leaves
//! nothing to recover. The file itself stays in place between runs.

use std::fs::{File, OpenOptions};
use std::path::Path;

use super::StoreError;

/// Proof that this process holds the store lock. Dropping it closes the descriptor, which
/// releases the lock.
#[derive(Debug)]
pub struct StoreLock {
    _file: File,
}

#[cfg(unix)]
fn try_exclusive(file: &File) -> Result<(), StoreError> {
    use rustix::fs::{FlockOperation, flock};
    match flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::WOULDBLOCK) => Err(StoreError::LockHeld),
        Err(e) => Err(StoreError::Io(std::io::Error::from(e).kind())),
    }
}

#[cfg(unix)]
fn open_lock(path: &Path) -> Result<File, StoreError> {
    let file = options().open(path).map_err(|e| StoreError::Io(e.kind()))?;
    try_exclusive(&file)?;
    Ok(file)
}

#[cfg(windows)]
fn open_lock(path: &Path) -> Result<File, StoreError> {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARING_VIOLATION: i32 = 32;
    match options().share_mode(0).open(path) {
        Ok(file) => Ok(file),
        Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => Err(StoreError::LockHeld),
        Err(e) => Err(StoreError::Io(e.kind())),
    }
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    options
}

/// Opens or creates the lock file at `path` and takes an exclusive lock without waiting.
///
/// On Windows an open that denies sharing stands in for `flock`.
pub(super) fn acquire(path: &Path) -> Result<StoreLock, StoreError> {
    Ok(StoreLock {
        _file: open_lock(path)?,
    })
}
