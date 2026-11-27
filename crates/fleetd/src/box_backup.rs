//! The managed box login backup (ADR-0131).
//!
//! The server queues a task and fleetd takes it by polling ([`worker`]), so the server never dials
//! the box (ADR-0016). A backup task runs `fleetd box-backup collect` and uploads what it prints;
//! a restore task downloads the archive and feeds it to `fleetd box-backup restore`. Both children
//! run as the box user ([`exec`]), and the file work lives in [`archive`].

pub mod archive;
pub mod exec;
pub mod worker;

use std::fs;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use archive::{BackupError, Limits, Unpack, extract, install};

/// Prefix of the staging directory a restore makes in the home.
pub const STAGING_PREFIX: &str = ".fleet-restore-";

/// Replaces the `.claude*` entries of `home` with those of the gzip archive `input`.
///
/// The archive unpacks into a staging directory inside `home`, then each entry renames into place.
/// Any failure leaves `home` as it was and removes the staging directory. A staging directory a
/// killed restore left behind is removed first.
///
/// # Errors
///
/// The [`BackupError`] that stopped the unpack or the install.
pub fn restore(
    home: &Path,
    input: impl Read,
    limits: &Limits,
    unpack: Unpack,
) -> Result<(), BackupError> {
    remove_stale_staging(home);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let staging = home.join(format!("{STAGING_PREFIX}{}-{nanos}", std::process::id()));
    let (new, old) = (staging.join("new"), staging.join("old"));
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700).create(&staging)?;
    let outcome = builder
        .create(&new)
        .and_then(|()| builder.create(&old))
        .map_err(BackupError::from)
        .and_then(|()| extract(input, &new, limits, unpack))
        .and_then(|()| install(&new, &old, home));
    let _ = fs::remove_dir_all(&staging);
    outcome
}

fn remove_stale_staging(home: &Path) {
    let Ok(entries) = fs::read_dir(home) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(STAGING_PREFIX)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn archive_of(home: &Path) -> Result<Vec<u8>, BackupError> {
        let mut out = Vec::new();
        archive::collect(home, &Limits::default(), &mut out)?;
        Ok(out)
    }

    fn names(home: &Path) -> Result<Vec<String>, std::io::Error> {
        let mut names: Vec<String> = fs::read_dir(home)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_, _>>()?;
        names.sort();
        Ok(names)
    }

    #[test]
    fn a_restore_replaces_the_login_files_and_leaves_no_staging() -> TestResult {
        let source = tempfile::tempdir()?;
        fs::write(source.path().join(".claude.json"), b"new")?;
        let home = tempfile::tempdir()?;
        fs::write(home.path().join(".claude.json"), b"old")?;
        fs::write(home.path().join("work.txt"), b"mine")?;
        let archive = archive_of(source.path())?;
        restore(
            home.path(),
            Cursor::new(archive),
            &Limits::default(),
            Unpack::default(),
        )?;
        assert_eq!(fs::read(home.path().join(".claude.json"))?, b"new");
        assert_eq!(names(home.path())?, [".claude.json", "work.txt"]);
        Ok(())
    }

    #[test]
    fn a_restore_that_fails_midway_leaves_the_home_unchanged() -> TestResult {
        let source = tempfile::tempdir()?;
        fs::write(source.path().join(".claude.json"), b"new")?;
        fs::write(source.path().join(".claude-big"), vec![1_u8; 64])?;
        let home = tempfile::tempdir()?;
        fs::write(home.path().join(".claude.json"), b"old")?;
        let archive = archive_of(source.path())?;
        let limits = Limits {
            file_bytes: 32,
            ..Limits::default()
        };
        let err = restore(
            home.path(),
            Cursor::new(archive),
            &limits,
            Unpack::default(),
        );
        assert_eq!(err, Err(BackupError::TooLarge));
        assert_eq!(fs::read(home.path().join(".claude.json"))?, b"old");
        assert_eq!(names(home.path())?, [".claude.json"]);
        Ok(())
    }
}
