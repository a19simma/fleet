//! The advisory single-writer lock: a file holding the owner's pid.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use super::StoreError;

const PID_CAP: u64 = 32;

/// Proof that this process holds the store lock. Dropping it releases the lock.
#[derive(Debug)]
pub struct StoreLock {
    path: PathBuf,
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        if read_pid(&self.path) == Ok(Some(std::process::id())) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn read_pid(path: &Path) -> Result<Option<u32>, StoreError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(StoreError::Io(e.kind())),
    };
    let mut text = String::new();
    file.take(PID_CAP)
        .read_to_string(&mut text)
        .map_err(|_| StoreError::LockHeld)?;
    text.trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0)
        .map(Some)
        .ok_or(StoreError::LockHeld)
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return true;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

#[cfg(not(unix))]
fn alive(_: u32) -> bool {
    true
}

fn try_create(path: &Path) -> Result<bool, StoreError> {
    let me = std::process::id();
    let tmp = path.with_file_name(format!("lock.tmp.{me}"));
    std::fs::write(&tmp, format!("{me}\n")).map_err(|e| StoreError::Io(e.kind()))?;
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(StoreError::Io(e.kind())),
    }
}

/// Takes the lock at `path`, recovering it from a holder whose pid no longer runs.
pub(super) fn acquire(path: &Path) -> Result<StoreLock, StoreError> {
    for _ in 0..2 {
        if try_create(path)? {
            return Ok(StoreLock {
                path: path.to_path_buf(),
            });
        }
        let Some(holder) = read_pid(path)? else {
            continue;
        };
        if alive(holder) {
            return Err(StoreError::LockHeld);
        }
        let aside = path.with_file_name(format!("lock.stale.{}", std::process::id()));
        match std::fs::rename(path, &aside) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(StoreError::Io(e.kind())),
        }
        if read_pid(&aside).ok().flatten() != Some(holder) {
            let _ = std::fs::hard_link(&aside, path);
        }
        std::fs::remove_file(&aside).map_err(|e| StoreError::Io(e.kind()))?;
    }
    Err(StoreError::LockHeld)
}
