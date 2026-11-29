//! Runs `fleetd login-check` the way the status unit does. Own test binary because it spawns
//! children.

use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::process::{Command, Output};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn login_check(dir: &std::path::Path) -> Result<Output, std::io::Error> {
    Command::new(env!("CARGO_BIN_EXE_fleetd"))
        .arg("login-check")
        .arg("--dir")
        .arg(dir)
        .args(["--", "/bin/sh", "-c", "echo ran"])
        .env_clear()
        .output()
}

#[test]
fn a_private_credentials_file_is_repaired_and_the_command_runs() -> TestResult {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join(".credentials.json");
    std::fs::write(&file, "{}")?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    let out = login_check(dir.path())?;
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8(out.stdout)?, "ran\n");
    assert_eq!(std::fs::metadata(&file)?.mode() & 0o777, 0o640);
    Ok(())
}

#[test]
fn a_linked_credentials_file_exits_78_and_the_command_never_runs() -> TestResult {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("target");
    std::fs::write(&target, "{}")?;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))?;
    symlink(&target, dir.path().join(".credentials.json"))?;
    let out = login_check(dir.path())?;
    assert_eq!(out.status.code(), Some(78));
    assert_eq!(out.stdout, Vec::<u8>::new());
    assert_eq!(std::fs::metadata(&target)?.mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn a_login_without_credentials_runs_the_command() -> TestResult {
    let dir = tempfile::tempdir()?;
    let out = login_check(dir.path())?;
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8(out.stdout)?, "ran\n");
    Ok(())
}
