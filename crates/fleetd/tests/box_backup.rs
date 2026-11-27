//! The collect and restore children of the box backup, started the way the daemon starts them.

use std::path::PathBuf;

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
    let archive = exec(source.path()).collect().await?;
    let target = tempfile::tempdir()?;
    exec(target.path()).restore(archive).await?;
    assert_eq!(
        std::fs::read(target.path().join(".claude-logins/work/token"))?,
        b"secret"
    );
    assert!(!target.path().join("other").exists());
    Ok(())
}
