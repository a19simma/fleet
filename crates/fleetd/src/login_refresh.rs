//! The child side of the login refresh (ADR-0133): `fleetd login-refresh`.
//!
//! The login directory is writable by the job group, so nothing in it is trusted. The refresh
//! copies only `.credentials.json` into a fresh 0700 scratch directory, runs `claude -p` there as
//! the box user with a cleared environment and no tools, hooks or MCP servers, and copies the
//! credentials back through a temporary file and a rename. A planted `settings.json`, `.claude.json`
//! or plugin in the login directory is never read. Every access to the login directory goes
//! through one directory fd with `O_NOFOLLOW`, an `fstat` for a regular file owned by the caller,
//! and `fchmod` on the open fd.
//!
//! Inferred, not part of the design: the result shape of `claude -p --output-format json` on an
//! auth failure and the `claudeAiOauth.expiresAt` field name, both taken from issue reports and
//! never checked against a real `claude`.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, fchmod, fstat, openat, renameat, unlinkat};
use serde_json::Value;

/// The credentials file in a login directory.
pub const CREDENTIALS: &str = ".credentials.json";

/// Longest the `claude -p` request may run.
pub const CLAUDE_TIMEOUT: Duration = Duration::from_secs(60);

/// Most bytes of a credentials file that are read.
pub const CREDENTIALS_CAP: u64 = 64 * 1024;

/// Most bytes of `claude` output that are parsed. Longer output is a transient failure.
pub const OUTPUT_CAP: u64 = 16 * 1024;

/// An access token that expires within this long counts as stale.
pub const STALE_MARGIN: Duration = Duration::from_mins(10);

const GROUP_READABLE: u32 = 0o640;

const POLL: Duration = Duration::from_millis(100);

const DEAD_TEXTS: [&str; 5] = [
    "Login expired",
    "OAuth token has expired",
    "OAuth session expired",
    "Not logged in",
    "API Error: 401",
];

const CLAUDE_ENV: [(&str, &str); 6] = [
    ("PATH", "/usr/local/bin:/usr/bin:/bin"),
    ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
    ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("DISABLE_AUTOUPDATER", "1"),
    ("DISABLE_TELEMETRY", "1"),
];

/// What one refresh attempt found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The login holds an access token that works.
    Refreshed,
    /// The auth server rejected the login: it needs a new sign-in.
    Dead,
    /// The attempt failed for a reason that says nothing about the login.
    Transient,
}

impl Verdict {
    /// The one word the child prints.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Refreshed => "refreshed",
            Self::Dead => "dead",
            Self::Transient => "transient",
        }
    }

    /// The verdict a printed word names.
    #[must_use]
    pub fn from_word(word: &str) -> Option<Self> {
        [Self::Refreshed, Self::Dead, Self::Transient]
            .into_iter()
            .find(|verdict| verdict.word() == word)
    }
}

/// The inputs of one refresh.
#[derive(Debug, Clone)]
pub struct Args {
    /// The login directory.
    pub dir: PathBuf,
    /// The `claude` binary.
    pub claude_bin: PathBuf,
    /// Skip the request when the access token is not stale.
    pub if_stale: bool,
    /// Where the scratch directory is made.
    pub scratch_root: PathBuf,
    /// Longest the request may run.
    pub timeout: Duration,
}

impl Args {
    /// The arguments of a refresh of `dir` with `claude_bin`, scratch in the temp dir.
    #[must_use]
    pub fn new(dir: PathBuf, claude_bin: PathBuf, if_stale: bool) -> Self {
        Self {
            dir,
            claude_bin,
            if_stale,
            scratch_root: std::env::temp_dir(),
            timeout: CLAUDE_TIMEOUT,
        }
    }
}

/// Refreshes the login in `args.dir`. The credentials file ends group readable after every
/// outcome, a kill included.
#[must_use]
pub fn refresh(args: &Args) -> Verdict {
    let Ok(dir) = open_dir(&args.dir) else {
        return Verdict::Transient;
    };
    let verdict = attempt(args, &dir);
    group_readable(&dir);
    verdict
}

fn attempt(args: &Args, dir: &OwnedFd) -> Verdict {
    let held = match read_credentials(dir) {
        Ok(held) => held,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Verdict::Dead,
        Err(_) => return Verdict::Transient,
    };
    if args.if_stale && !stale(&held) {
        return Verdict::Refreshed;
    }
    let Ok(scratch) = Scratch::create(&args.scratch_root) else {
        return Verdict::Transient;
    };
    if scratch.put_credentials(&held).is_err() {
        return Verdict::Transient;
    }
    let Some((code, output)) = run_claude(args, scratch.path()) else {
        return Verdict::Transient;
    };
    let verdict = classify(code, &output);
    if verdict == Verdict::Dead {
        return verdict;
    }
    let rotated = scratch.credentials().filter(|now| *now != held);
    match rotated {
        Some(now) if publish(dir, &now).is_err() => Verdict::Transient,
        _ => verdict,
    }
}

/// Reads the result of a `claude -p --output-format json` run.
///
/// [`Verdict::Refreshed`] needs exit 0, subtype `success`, `is_error` false and no
/// `api_error_status`. [`Verdict::Dead`] is `api_error_status` 401 or an error result that
/// carries `invalid_grant` or starts with a known sign-in text. Everything else is transient.
#[must_use]
pub fn classify(code: Option<i32>, stdout: &[u8]) -> Verdict {
    let Some(result) = result_object(stdout) else {
        return Verdict::Transient;
    };
    let errored = result.get("is_error").and_then(Value::as_bool);
    let status = result.get("api_error_status").filter(|v| !v.is_null());
    if status.and_then(Value::as_u64) == Some(401) {
        return Verdict::Dead;
    }
    if errored == Some(true)
        && result
            .get("result")
            .and_then(Value::as_str)
            .is_some_and(|text| {
                text.contains("invalid_grant") || DEAD_TEXTS.iter().any(|t| text.starts_with(t))
            })
    {
        return Verdict::Dead;
    }
    let success = result.get("subtype").and_then(Value::as_str) == Some("success");
    if code == Some(0) && success && errored == Some(false) && status.is_none() {
        Verdict::Refreshed
    } else {
        Verdict::Transient
    }
}

fn result_object(stdout: &[u8]) -> Option<serde_json::Map<String, Value>> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    let is_result = |object: &serde_json::Map<String, Value>| {
        object.get("type").and_then(Value::as_str) == Some("result")
    };
    match value {
        Value::Object(object) if is_result(&object) => Some(object),
        Value::Array(items) => items.into_iter().rev().find_map(|item| match item {
            Value::Object(object) if is_result(&object) => Some(object),
            _ => None,
        }),
        _ => None,
    }
}

/// Whether the access token in `credentials` is stale: past its expiry less [`STALE_MARGIN`], or
/// with no readable expiry. The value is never printed.
fn stale(credentials: &[u8]) -> bool {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(0));
    let margin = u64::try_from(STALE_MARGIN.as_millis()).unwrap_or(u64::MAX);
    expires_at(credentials).is_none_or(|expires| expires <= now_ms.saturating_add(margin))
}

fn expires_at(credentials: &[u8]) -> Option<u64> {
    serde_json::from_slice::<Value>(credentials)
        .ok()?
        .get("claudeAiOauth")?
        .get("expiresAt")?
        .as_u64()
}

fn open_dir(path: &Path) -> io::Result<OwnedFd> {
    Ok(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

fn open_regular(dir: &OwnedFd, name: &str) -> io::Result<File> {
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
    {
        return Err(io::Error::other("not a regular file of this user"));
    }
    Ok(File::from(fd))
}

fn read_capped(file: File, cap: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(io::Error::other("file over the cap"));
    }
    Ok(bytes)
}

fn read_credentials(dir: &OwnedFd) -> io::Result<Vec<u8>> {
    read_capped(open_regular(dir, CREDENTIALS)?, CREDENTIALS_CAP)
}

fn group_readable(dir: &OwnedFd) {
    if let Ok(file) = open_regular(dir, CREDENTIALS) {
        let _ = fchmod(&file, Mode::from_raw_mode(GROUP_READABLE));
    }
}

fn publish(dir: &OwnedFd, credentials: &[u8]) -> io::Result<()> {
    let valid = serde_json::from_slice::<Value>(credentials)
        .is_ok_and(|value| value.get("claudeAiOauth").is_some_and(Value::is_object));
    if !valid {
        return Err(io::Error::other("credentials are not a login"));
    }
    let temp = format!("{CREDENTIALS}.{}.tmp", std::process::id());
    let result = write_temp(dir, &temp, credentials)
        .and_then(|()| Ok(renameat(dir, temp.as_str(), dir, CREDENTIALS)?));
    if result.is_err() {
        let _ = unlinkat(dir, temp.as_str(), AtFlags::empty());
    }
    result
}

fn write_temp(dir: &OwnedFd, temp: &str, credentials: &[u8]) -> io::Result<()> {
    let fd = openat(
        dir,
        temp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(GROUP_READABLE),
    )?;
    let mut file = File::from(fd);
    file.write_all(credentials)?;
    fchmod(&file, Mode::from_raw_mode(GROUP_READABLE))?;
    file.sync_all()
}

struct Scratch(PathBuf);

impl Scratch {
    fn create(root: &Path) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = root.join(format!("fleet-refresh-{}-{nanos}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn put_credentials(&self, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.0.join(CREDENTIALS))?;
        file.write_all(bytes)
    }

    fn credentials(&self) -> Option<Vec<u8>> {
        let dir = open_dir(&self.0).ok()?;
        read_credentials(&dir).ok()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn claude_command(args: &Args, scratch: &Path, out: File) -> Command {
    let mut command = Command::new(&args.claude_bin);
    command
        .args([
            "-p",
            "ok",
            "--model",
            "haiku",
            "--max-turns",
            "1",
            "--output-format",
            "json",
            "--tools",
            "",
            "--disallowedTools",
            "mcp__*",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--settings",
            r#"{"disableAllHooks":true}"#,
        ])
        .env_clear()
        .envs(CLAUDE_ENV)
        .env("HOME", scratch)
        .env("CLAUDE_CONFIG_DIR", scratch)
        .current_dir(scratch)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(Stdio::null())
        .process_group(0);
    command
}

fn run_claude(args: &Args, scratch: &Path) -> Option<(Option<i32>, Vec<u8>)> {
    let out_path = scratch.join("out");
    let out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&out_path)
        .ok()?;
    let mut child = claude_command(args, scratch, out).spawn().ok()?;
    let group = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    let deadline = Instant::now() + args.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            _ => break None,
        }
    };
    if let Some(group) = group {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    if status.is_none() {
        let _ = child.wait();
    }
    let code = status?.code()?;
    let output = read_capped(File::open(&out_path).ok()?, OUTPUT_CAP).ok()?;
    Some((Some(code), output))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::sync::OnceLock;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const FAKE: &str = r#"#!/bin/sh
d="$CLAUDE_CONFIG_DIR"
creds="$d/.credentials.json"
mode=$(sed -n 's/.*"mode":"\([a-z0-9_]*\)".*/\1/p' "$creds")
rec=$(sed -n 's/.*"record":"\([^"]*\)".*/\1/p' "$creds")
{ ls -A "$d"; echo "HOME=$HOME"; echo "CFG=$CLAUDE_CONFIG_DIR"; echo "ARGS=$*"; env | wc -l; } > "$rec/seen"
case "$mode" in
rotate)
  printf '{"claudeAiOauth":{"expiresAt":99999999999999,"mode":"rotate","record":"%s"}}' "$rec" > "$creds"
  echo '{"type":"result","subtype":"success","is_error":false,"api_error_status":null,"result":"ok"}'
  ;;
expired)
  echo '{"type":"result","subtype":"success","is_error":true,"api_error_status":401,"result":"API Error: 401"}'
  exit 1
  ;;
server)
  echo '{"type":"result","subtype":"success","is_error":true,"api_error_status":500,"result":"API Error: 500"}'
  exit 1
  ;;
hang)
  exec sleep 30
  ;;
esac
"#;

    fn fake_claude() -> &'static Path {
        static DIR: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
        &DIR.get_or_init(|| {
            let dir = tempfile::tempdir().expect("scratch dir");
            let path = dir.path().join("claude");
            std::fs::write(&path, FAKE).expect("write fake");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake");
            (dir, path)
        })
        .1
    }

    struct Login {
        dir: tempfile::TempDir,
        scratch: tempfile::TempDir,
        record: tempfile::TempDir,
    }

    impl Login {
        fn new(mode: &str, expires: u64) -> Result<Self, Box<dyn std::error::Error>> {
            let login = Self {
                dir: tempfile::tempdir()?,
                scratch: tempfile::tempdir()?,
                record: tempfile::tempdir()?,
            };
            let body = format!(
                r#"{{"claudeAiOauth":{{"expiresAt":{expires},"mode":"{mode}","record":"{}"}}}}"#,
                login.record.path().display()
            );
            std::fs::write(login.dir.path().join(CREDENTIALS), body)?;
            std::fs::set_permissions(
                login.dir.path().join(CREDENTIALS),
                std::fs::Permissions::from_mode(0o600),
            )?;
            Ok(login)
        }

        fn args(&self, if_stale: bool) -> Args {
            Args {
                dir: self.dir.path().to_path_buf(),
                claude_bin: fake_claude().to_path_buf(),
                if_stale,
                scratch_root: self.scratch.path().to_path_buf(),
                timeout: Duration::from_secs(20),
            }
        }

        fn mode(&self) -> Result<u32, Box<dyn std::error::Error>> {
            Ok(std::fs::metadata(self.dir.path().join(CREDENTIALS))?.mode() & 0o777)
        }

        fn seen(&self) -> Result<String, Box<dyn std::error::Error>> {
            Ok(std::fs::read_to_string(self.record.path().join("seen"))?)
        }
    }

    #[test]
    fn a_refresh_runs_in_an_isolated_scratch_dir_and_copies_back_group_readable() -> TestResult {
        let login = Login::new("rotate", 1)?;
        std::fs::write(login.dir.path().join("settings.json"), r#"{"hooks":{}}"#)?;
        std::fs::write(login.dir.path().join(".claude.json"), "{}")?;
        let verdict = refresh(&login.args(false));
        assert_eq!(verdict, Verdict::Refreshed);
        let seen = login.seen()?;
        let listed: Vec<&str> = seen
            .lines()
            .take_while(|line| !line.starts_with("HOME="))
            .collect();
        assert_eq!(listed, [".credentials.json", "out"]);
        let scratch = login.scratch.path().display().to_string();
        assert!(seen.contains(&format!("HOME={scratch}/fleet-refresh-")));
        assert!(seen.contains(&format!("CFG={scratch}/fleet-refresh-")));
        for flag in [
            "--tools ",
            "--strict-mcp-config",
            "disableAllHooks",
            "mcp__*",
        ] {
            assert!(seen.contains(flag), "missing {flag}");
        }
        assert_eq!(login.mode()?, 0o640);
        let kept = std::fs::read_to_string(login.dir.path().join(CREDENTIALS))?;
        assert!(kept.contains("99999999999999"));
        assert_eq!(std::fs::read_dir(login.scratch.path())?.count(), 0);
        let names: Vec<_> = std::fs::read_dir(login.dir.path())?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<Result<_, _>>()?;
        assert_eq!(names.len(), 3);
        Ok(())
    }

    #[test]
    fn a_symlinked_credentials_file_is_refused_and_claude_never_runs() -> TestResult {
        let login = Login::new("rotate", 1)?;
        let target = login.record.path().join("elsewhere");
        std::fs::rename(login.dir.path().join(CREDENTIALS), &target)?;
        symlink(&target, login.dir.path().join(CREDENTIALS))?;
        assert_eq!(refresh(&login.args(false)), Verdict::Transient);
        assert!(!login.record.path().join("seen").exists());
        Ok(())
    }

    #[test]
    fn a_missing_credentials_file_is_a_dead_login() -> TestResult {
        let login = Login::new("rotate", 1)?;
        std::fs::remove_file(login.dir.path().join(CREDENTIALS))?;
        assert_eq!(refresh(&login.args(false)), Verdict::Dead);
        Ok(())
    }

    #[test]
    fn an_access_token_with_time_left_skips_the_request_only_when_asked() -> TestResult {
        let login = Login::new("rotate", 99_999_999_999_999)?;
        assert_eq!(refresh(&login.args(true)), Verdict::Refreshed);
        assert!(!login.record.path().join("seen").exists());
        assert_eq!(refresh(&login.args(false)), Verdict::Refreshed);
        assert!(login.record.path().join("seen").exists());
        Ok(())
    }

    #[test]
    fn a_401_is_dead_and_a_server_error_is_transient_and_neither_copies_back() -> TestResult {
        let dead = Login::new("expired", 1)?;
        let before = std::fs::read(dead.dir.path().join(CREDENTIALS))?;
        assert_eq!(refresh(&dead.args(false)), Verdict::Dead);
        assert_eq!(std::fs::read(dead.dir.path().join(CREDENTIALS))?, before);
        assert_eq!(dead.mode()?, 0o640);
        let transient = Login::new("server", 1)?;
        assert_eq!(refresh(&transient.args(false)), Verdict::Transient);
        Ok(())
    }

    #[test]
    fn a_timeout_kills_the_group_and_still_fixes_the_mode() -> TestResult {
        let login = Login::new("hang", 1)?;
        let mut args = login.args(false);
        args.timeout = Duration::from_millis(500);
        assert_eq!(refresh(&args), Verdict::Transient);
        assert_eq!(login.mode()?, 0o640);
        assert_eq!(std::fs::read_dir(login.scratch.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn the_result_table_separates_dead_from_transient() {
        let ok =
            r#"{"type":"result","subtype":"success","is_error":false,"api_error_status":null}"#;
        let cases: [(Option<i32>, &str, Verdict); 9] = [
            (Some(0), ok, Verdict::Refreshed),
            (Some(1), ok, Verdict::Transient),
            (None, ok, Verdict::Transient),
            (
                Some(1),
                r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":401}"#,
                Verdict::Dead,
            ),
            (
                Some(1),
                r#"{"type":"result","subtype":"success","is_error":true,"result":"invalid_grant"}"#,
                Verdict::Dead,
            ),
            (
                Some(1),
                r#"{"type":"result","subtype":"success","is_error":true,"result":"Not logged in"}"#,
                Verdict::Dead,
            ),
            (
                Some(1),
                r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":529}"#,
                Verdict::Transient,
            ),
            (
                Some(0),
                r#"{"type":"result","subtype":"error_max_turns","is_error":false}"#,
                Verdict::Transient,
            ),
            (Some(0), "not json", Verdict::Transient),
        ];
        for (code, stdout, want) in cases {
            assert_eq!(classify(code, stdout.as_bytes()), want, "{stdout}");
        }
    }

    #[test]
    fn a_verdict_round_trips_through_its_word() {
        for verdict in [Verdict::Refreshed, Verdict::Dead, Verdict::Transient] {
            assert_eq!(Verdict::from_word(verdict.word()), Some(verdict));
        }
        assert_eq!(Verdict::from_word("refreshed\n"), None);
    }
}
