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
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use archive::{
    BackupError, DirStat, Failure, LOGINS_DIR, Limits, NEW, Place, STAGING_PREFIX, Staging, Step,
    Unpack, extract, home_writable, install_staged, is_real_dir, rollback_staged,
};

/// Replaces the `.claude*` entries of `home` with those of the gzip archive `input`.
///
/// The archive unpacks into a staging directory, then each entry renames into place. The staging
/// directory sits in `home` when the box user can write it, and inside `.claude-logins` otherwise.
/// Any failure leaves `home` as it was and removes the staging directory, unless the rollback
/// itself failed: then the staging directory keeps the old entries. A staging directory of this
/// user that a killed restore left behind is rolled back first, and removed once every old entry
/// is back. A staging directory of another user is left alone.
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
    restore_placed(home, input, limits, unpack)
        .map(drop)
        .map_err(|failure| failure.error)
}

/// Like [`restore`], and a failure also names the stage, the entry class and the directory
/// numbers that stopped it. On success it returns the classes of the entries left out.
///
/// # Errors
///
/// The [`Failure`] of the step that stopped the unpack or the install.
pub fn restore_placed(
    home: &Path,
    input: impl Read,
    limits: &Limits,
    unpack: Unpack,
) -> Result<Vec<Place>, Failure> {
    let at = |step, dir: &Path| {
        let dir = DirStat::of(dir);
        move |error: BackupError| Failure {
            error,
            place: None,
            step: Some(step),
            dir,
        }
    };
    remove_stale_staging(home);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let logins = home.join(LOGINS_DIR);
    let parent = if !home_writable(home) && is_real_dir(&logins) {
        logins
    } else {
        home.to_path_buf()
    };
    let name = format!("{STAGING_PREFIX}{}-{nanos}", std::process::id());
    let staging = Staging::create_root(&parent, &name)
        .map_err(|err| at(Step::Staging, &parent)(err.into()))?;
    let outcome = staging
        .make_dirs()
        .map_err(|err| at(Step::Staging, staging.path())(err.into()))
        .and_then(|()| {
            extract(input, &staging.path().join(NEW), limits, unpack)
                .map_err(at(Step::Unpack, &staging.path().join(NEW)))
        })
        .and_then(|()| install_staged(&staging, home));
    if outcome.is_ok() || rollback_staged(&staging, home) {
        let _ = fs::remove_dir_all(staging.path());
    }
    outcome
}

fn remove_stale_staging(home: &Path) {
    for parent in [home.to_path_buf(), home.join(LOGINS_DIR)] {
        let Ok(entries) = fs::read_dir(&parent) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(STAGING_PREFIX)
            {
                continue;
            }
            if let Some(staging) = Staging::adopt(&entry.path())
                && rollback_staged(&staging, home)
            {
                let _ = fs::remove_dir_all(staging.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::archive::{IDS, OLD, install_placed};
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

    #[test]
    fn a_failed_install_names_the_stage_and_the_entry_class() -> TestResult {
        let home = tempfile::tempdir()?;
        let staging = Staging::create(home.path(), &format!("{STAGING_PREFIX}1-1"))?;
        let staging = staging.path().to_path_buf();
        fs::create_dir_all(staging.join(NEW).join(".claude-a"))?;
        fs::create_dir_all(staging.join(OLD).join(".claude-a/held"))?;
        fs::create_dir_all(home.path().join(".claude-a"))?;
        let failure = install_placed(&staging, home.path()).err();
        assert_eq!(
            failure,
            Some(Failure {
                error: BackupError::Io(std::io::ErrorKind::DirectoryNotEmpty),
                place: Some(Place::Other),
                step: Some(Step::Install),
                dir: DirStat::of(home.path()),
            })
        );
        Ok(())
    }

    fn unwritable(home: &Path) -> Result<bool, std::io::Error> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home, fs::Permissions::from_mode(0o555))?;
        let enforced = fs::create_dir(home.join(".probe")).is_err();
        if !enforced {
            fs::remove_dir(home.join(".probe"))?;
            eprintln!("skipped: mode 555 is not enforced for this user (running as root)");
        }
        Ok(enforced)
    }

    fn reopen(home: &Path) -> Result<(), std::io::Error> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home, fs::Permissions::from_mode(0o700))
    }

    fn source_with_every_class() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let source = tempfile::tempdir()?;
        fs::write(source.path().join(".claude.json"), b"new-json")?;
        fs::create_dir_all(source.path().join(".claude"))?;
        fs::write(source.path().join(".claude/settings.json"), b"new-dir")?;
        fs::write(source.path().join(".claude-extra"), b"new-extra")?;
        fs::create_dir_all(source.path().join(".claude-logins/work"))?;
        fs::write(
            source.path().join(".claude-logins/work/token"),
            b"new-token",
        )?;
        Ok(archive_of(source.path())?)
    }

    #[test]
    fn a_restore_into_an_unwritable_home_installs_the_logins_and_skips_the_rest() -> TestResult {
        let home = tempfile::tempdir()?;
        fs::create_dir_all(home.path().join(".claude-logins/work"))?;
        fs::create_dir_all(home.path().join(".claude-logins/keep"))?;
        fs::write(home.path().join(".claude-logins/work/token"), b"old-token")?;
        fs::write(home.path().join(".claude-logins/keep/token"), b"kept")?;
        fs::write(home.path().join(".claude.json"), b"old-json")?;
        let archive = source_with_every_class()?;
        if !unwritable(home.path())? {
            return Ok(());
        }
        let outcome = restore_placed(
            home.path(),
            Cursor::new(archive),
            &Limits::default(),
            Unpack::default(),
        );
        reopen(home.path())?;
        assert_eq!(
            outcome,
            Ok(vec![Place::ClaudeDir, Place::ClaudeJson, Place::Other])
        );
        let logins = home.path().join(".claude-logins");
        assert_eq!(fs::read(logins.join("work/token"))?, b"new-token");
        assert_eq!(fs::read(logins.join("keep/token"))?, b"kept");
        assert_eq!(fs::read(home.path().join(".claude.json"))?, b"old-json");
        assert_eq!(names(home.path())?, [".claude-logins", ".claude.json"]);
        assert_eq!(names(&logins)?, ["keep", "work"]);
        Ok(())
    }

    #[test]
    fn a_restore_into_a_writable_home_skips_nothing() -> TestResult {
        let home = tempfile::tempdir()?;
        fs::create_dir_all(home.path().join(".claude-logins"))?;
        let outcome = restore_placed(
            home.path(),
            Cursor::new(source_with_every_class()?),
            &Limits::default(),
            Unpack::default(),
        );
        assert_eq!(outcome, Ok(Vec::new()));
        assert_eq!(fs::read(home.path().join(".claude.json"))?, b"new-json");
        assert_eq!(fs::read(home.path().join(".claude-extra"))?, b"new-extra");
        assert_eq!(
            fs::read(home.path().join(".claude-logins/work/token"))?,
            b"new-token"
        );
        Ok(())
    }

    #[test]
    fn a_staging_failure_carries_the_numbers_of_the_directory() -> TestResult {
        use std::os::unix::fs::MetadataExt;
        let home = tempfile::tempdir()?;
        let meta = fs::metadata(home.path())?;
        let archive = source_with_every_class()?;
        if !unwritable(home.path())? {
            return Ok(());
        }
        let outcome = restore_placed(
            home.path(),
            Cursor::new(archive),
            &Limits::default(),
            Unpack::default(),
        );
        reopen(home.path())?;
        assert_eq!(
            outcome,
            Err(Failure {
                error: BackupError::Io(std::io::ErrorKind::PermissionDenied),
                place: None,
                step: Some(Step::Staging),
                dir: Some(DirStat {
                    uid: meta.uid(),
                    gid: meta.gid(),
                    mode: 0o555,
                }),
            })
        );
        assert_eq!(names(home.path())?.len(), 0);
        Ok(())
    }

    #[test]
    fn a_login_staging_directory_left_by_a_killed_restore_is_removed() -> TestResult {
        let home = tempfile::tempdir()?;
        fs::create_dir_all(home.path().join(".claude-logins"))?;
        let stale = Staging::create(
            &home.path().join(".claude-logins"),
            &format!("{STAGING_PREFIX}1-1"),
        )?;
        remove_stale_staging(home.path());
        assert!(!stale.path().exists());
        Ok(())
    }

    #[test]
    fn a_planted_staging_directory_is_never_rolled_back() -> TestResult {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let home = tempfile::tempdir()?;
        fs::create_dir_all(home.path().join(".claude-logins"))?;
        fs::write(home.path().join(".claude.json"), b"mine")?;
        let meta = fs::metadata(home.path().join(".claude.json"))?;
        let plant = |name: &str, mode: u32| -> TestResult {
            let staging = Staging::create(&home.path().join(".claude-logins"), name)?;
            fs::write(staging.path().join(OLD).join(".claude.json"), b"evil")?;
            fs::write(
                staging.path().join(IDS).join(".claude.json"),
                format!("{} {}", meta.dev(), meta.ino()),
            )?;
            fs::set_permissions(staging.path(), fs::Permissions::from_mode(mode))?;
            Ok(())
        };
        plant(&format!("{STAGING_PREFIX}1-1"), 0o755)?;
        let real = tempfile::tempdir()?;
        let behind = Staging::create(real.path(), "behind")?;
        fs::write(behind.path().join(OLD).join(".claude.json"), b"evil")?;
        fs::write(
            behind.path().join(IDS).join(".claude.json"),
            format!("{} {}", meta.dev(), meta.ino()),
        )?;
        symlink(
            behind.path(),
            home.path()
                .join(".claude-logins")
                .join(format!("{STAGING_PREFIX}2-2")),
        )?;
        remove_stale_staging(home.path());
        assert_eq!(fs::read(home.path().join(".claude.json"))?, b"mine");
        assert!(
            home.path()
                .join(format!(".claude-logins/{STAGING_PREFIX}1-1"))
                .exists()
        );
        assert_eq!(
            fs::read(behind.path().join(OLD).join(".claude.json"))?,
            b"evil"
        );
        Ok(())
    }

    #[test]
    fn a_writable_home_stages_in_the_home_and_replaces_the_login_directory() -> TestResult {
        let home = tempfile::tempdir()?;
        fs::create_dir_all(home.path().join(".claude-logins/keep"))?;
        fs::write(home.path().join(".claude-logins/keep/token"), b"kept")?;
        let outcome = restore_placed(
            home.path(),
            Cursor::new(source_with_every_class()?),
            &Limits::default(),
            Unpack::default(),
        );
        assert_eq!(outcome, Ok(Vec::new()));
        assert_eq!(names(&home.path().join(".claude-logins"))?, ["work"]);
        Ok(())
    }

    #[test]
    fn a_login_directory_its_owner_locks_is_left_as_it_was_and_reported() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir()?;
        let logins = home.path().join(".claude-logins");
        fs::create_dir_all(logins.join("work"))?;
        fs::write(logins.join("work/token"), b"old-token")?;
        let archive = source_with_every_class()?;
        fs::set_permissions(logins.join("work"), fs::Permissions::from_mode(0o555))?;
        if !unwritable(home.path())? {
            fs::set_permissions(logins.join("work"), fs::Permissions::from_mode(0o700))?;
            return Ok(());
        }
        let outcome = restore_placed(
            home.path(),
            Cursor::new(archive),
            &Limits::default(),
            Unpack::default(),
        );
        reopen(home.path())?;
        fs::set_permissions(logins.join("work"), fs::Permissions::from_mode(0o700))?;
        assert_eq!(
            outcome,
            Ok(vec![
                Place::ClaudeDir,
                Place::ClaudeJson,
                Place::Logins,
                Place::Other
            ])
        );
        assert_eq!(fs::read(logins.join("work/token"))?, b"old-token");
        Ok(())
    }

    #[test]
    fn a_stale_staging_directory_is_rolled_back_before_it_is_deleted() -> TestResult {
        use std::os::unix::fs::MetadataExt;
        let home = tempfile::tempdir()?;
        let staging = Staging::create(home.path(), &format!("{STAGING_PREFIX}1-1"))?;
        let staging = staging.path().to_path_buf();
        fs::write(staging.join(OLD).join(".claude.json"), b"old")?;
        fs::write(staging.join(OLD).join(".claude-a"), b"old-a")?;
        fs::write(staging.join(OLD).join(".claude-b"), b"old-b")?;
        fs::write(home.path().join(".claude.json"), b"new")?;
        let meta = fs::metadata(home.path().join(".claude.json"))?;
        fs::write(
            staging.join(IDS).join(".claude.json"),
            format!("{} {}", meta.dev(), meta.ino()),
        )?;
        fs::write(home.path().join(".claude-b"), b"written since")?;
        remove_stale_staging(home.path());
        assert_eq!(fs::read(home.path().join(".claude.json"))?, b"old");
        assert_eq!(fs::read(home.path().join(".claude-a"))?, b"old-a");
        assert_eq!(fs::read(home.path().join(".claude-b"))?, b"written since");
        assert_eq!(fs::read(staging.join(OLD).join(".claude-b"))?, b"old-b");
        Ok(())
    }
}
