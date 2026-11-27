//! The collect and restore children of the box backup, started the way the daemon starts them.

use std::path::PathBuf;

use fleetd::box_backup::archive::BackupError;
use fleetd::box_backup::exec::{Exec, Sandbox};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn exec(home: &std::path::Path) -> Exec {
    Exec::new(
        PathBuf::from(env!("CARGO_BIN_EXE_fleetd")),
        home.to_path_buf(),
        Sandbox::Local,
    )
}

#[tokio::test]
async fn a_collect_child_and_a_restore_child_round_trip_the_login_files() -> TestResult {
    let source = tempfile::tempdir()?;
    std::fs::create_dir_all(source.path().join(".claude-logins/work"))?;
    std::fs::write(source.path().join(".claude-logins/work/token"), b"secret")?;
    std::fs::write(source.path().join("other"), b"skipped")?;
    let archive = exec(source.path()).collect().await?.archive;
    let target = tempfile::tempdir()?;
    exec(target.path()).restore(archive).await?;
    assert_eq!(
        std::fs::read(target.path().join(".claude-logins/work/token"))?,
        b"secret"
    );
    assert!(!target.path().join("other").exists());
    Ok(())
}

#[tokio::test]
async fn a_child_that_cannot_start_reports_the_real_error_kind() {
    let exec = Exec::new(
        PathBuf::from("/nonexistent/fleetd"),
        PathBuf::from("/nonexistent"),
        Sandbox::Local,
    );
    let kind = std::io::ErrorKind::NotFound;
    assert!(matches!(exec.collect().await, Err(BackupError::Io(found)) if found == kind));
    assert!(matches!(exec.restore(Vec::new()).await, Err(BackupError::Io(found)) if found == kind));
}

#[tokio::test]
async fn a_collect_child_returns_the_skipped_count_unless_root() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let source = tempfile::tempdir()?;
    let nested = source.path().join(".claude/cache");
    std::fs::create_dir_all(&nested)?;
    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o000))?;
    if std::fs::read_dir(&nested).is_ok() {
        eprintln!("skipped: mode 000 is not enforced for this user (running as root)");
        return Ok(());
    }
    let collected = exec(source.path()).collect().await;
    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o700))?;
    assert_eq!(collected?.skipped, 1);
    Ok(())
}

#[tokio::test]
async fn a_restore_child_reports_the_classes_it_left_out_of_an_unwritable_home() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let source = tempfile::tempdir()?;
    std::fs::create_dir_all(source.path().join(".claude-logins/work"))?;
    std::fs::write(source.path().join(".claude-logins/work/token"), b"new")?;
    std::fs::write(source.path().join(".claude.json"), b"skipped")?;
    let archive = exec(source.path()).collect().await?.archive;
    let target = tempfile::tempdir()?;
    std::fs::create_dir_all(target.path().join(".claude-logins"))?;
    std::fs::set_permissions(target.path(), std::fs::Permissions::from_mode(0o555))?;
    if std::fs::create_dir(target.path().join(".probe")).is_ok() {
        eprintln!("skipped: mode 555 is not enforced for this user (running as root)");
        return Ok(());
    }
    let restored = exec(target.path()).restore(archive).await;
    std::fs::set_permissions(target.path(), std::fs::Permissions::from_mode(0o700))?;
    assert_eq!(
        restored?.skipped,
        [fleetd::box_backup::archive::Place::ClaudeJson]
    );
    assert_eq!(
        std::fs::read(target.path().join(".claude-logins/work/token"))?,
        b"new"
    );
    Ok(())
}
