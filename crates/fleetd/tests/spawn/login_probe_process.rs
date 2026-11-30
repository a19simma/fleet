//! Runs `fleetd login-probe` the way the job-account probe unit does. Own test binary because it
//! spawns children.

use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::process::{Command, Output};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SENTINEL: &str = "sentinel-token-value";

fn login_probe(dir: &std::path::Path) -> Result<Output, std::io::Error> {
    Command::new(env!("CARGO_BIN_EXE_fleetd"))
        .arg("login-probe")
        .arg("--dir")
        .arg(dir)
        .env_clear()
        .output()
}

fn write_credentials(
    dir: &std::path::Path,
    body: &str,
    mode: u32,
) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    let file = dir.join(".credentials.json");
    std::fs::write(&file, body)?;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode))?;
    Ok(file)
}

fn silent(out: &Output) -> bool {
    out.stdout.is_empty() && out.stderr.is_empty()
}

#[test]
fn a_readable_login_exits_0_and_prints_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let body = format!("{{\"claudeAiOauth\":{{\"accessToken\":\"{SENTINEL}\"}}}}");
    write_credentials(dir.path(), &body, 0o640)?;
    let out = login_probe(dir.path())?;
    assert_eq!(out.status.code(), Some(0));
    assert!(silent(&out));
    Ok(())
}

#[test]
fn a_login_without_credentials_exits_0() -> TestResult {
    let dir = tempfile::tempdir()?;
    assert_eq!(login_probe(dir.path())?.status.code(), Some(0));
    Ok(())
}

#[test]
fn a_file_this_account_cannot_read_exits_78_and_keeps_its_mode() -> TestResult {
    let dir = tempfile::tempdir()?;
    let file = write_credentials(dir.path(), "{\"claudeAiOauth\":{}}", 0o000)?;
    if std::fs::File::open(&file).is_ok() {
        return Ok(());
    }
    let out = login_probe(dir.path())?;
    assert_eq!(out.status.code(), Some(78));
    assert_eq!(std::fs::metadata(&file)?.mode() & 0o777, 0o000);
    Ok(())
}

#[test]
fn a_linked_credentials_file_exits_78() -> TestResult {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("target");
    std::fs::write(&target, "{\"claudeAiOauth\":{}}")?;
    symlink(&target, dir.path().join(".credentials.json"))?;
    assert_eq!(login_probe(dir.path())?.status.code(), Some(78));
    Ok(())
}

#[test]
fn a_missing_directory_exits_78() -> TestResult {
    let dir = tempfile::tempdir()?;
    assert_eq!(
        login_probe(&dir.path().join("absent"))?.status.code(),
        Some(78)
    );
    Ok(())
}

#[test]
fn credentials_that_are_no_login_exit_79_without_echoing_them() -> TestResult {
    for body in [
        format!("not json {SENTINEL}"),
        format!("{{\"other\":\"{SENTINEL}\"}}"),
        format!("{{\"claudeAiOauth\":\"{SENTINEL}\"}}"),
        format!(
            "{{\"claudeAiOauth\":{{}},\"pad\":\"{}\"}}",
            "x".repeat(70_000)
        ),
    ] {
        let dir = tempfile::tempdir()?;
        write_credentials(dir.path(), &body, 0o640)?;
        let out = login_probe(dir.path())?;
        assert_eq!(out.status.code(), Some(79), "{}", body.len());
        assert!(silent(&out));
    }
    Ok(())
}
