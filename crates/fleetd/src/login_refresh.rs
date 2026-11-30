//! The child side of the login refresh (ADR-0133): `fleetd login-refresh`.
//!
//! The login directory is writable by the job group, so nothing in it is trusted. The refresh
//! copies only `.credentials.json` into a fresh 0700 scratch directory, runs `claude -p` there as
//! the box user with a cleared environment and no tools, hooks or MCP servers, and copies the
//! credentials back through a temporary file and a rename. A planted `settings.json`, `.claude.json`
//! or plugin in the login directory is never read. Every access to the login directory goes
//! through one directory fd with `O_NOFOLLOW`, an `fstat` for a regular file owned by the caller,
//! and `fchown` and `fchmod` on the open fd.
//!
//! Inferred, not part of the design: the result shape of `claude -p --output-format json` on an
//! auth failure and the `claudeAiOauth.expiresAt` field name, both taken from issue reports and
//! never checked against a real `claude`.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{
    AtFlags, FileType, Gid, Mode, OFlags, RawMode, fchmod, fchown, fstat, openat, renameat,
    unlinkat,
};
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

const GROUP_READABLE: RawMode = 0o640;

const POLL: Duration = Duration::from_millis(100);

const TEMP_TRIES: usize = 8;

/// Scratch directories older than this are removed at the start of a refresh. A refresh lives
/// at most 90 s, so an older directory belongs to a run that died.
pub const SWEEP_AGE: Duration = Duration::from_mins(10);

/// Prefix of a live scratch directory. [`sweep`] removes these and nothing else.
pub const SCRATCH_PREFIX: &str = "fleet-refresh-";

/// Prefix of a scratch directory that holds a rotated token the copy-back could not publish.
pub const KEPT_PREFIX: &str = "fleet-kept-";

/// Kept scratch directories older than this are removed by [`sweep`].
pub const KEPT_MAX_AGE: Duration = Duration::from_hours(7 * 24);

const LOGIN_DIR_MODE: RawMode = 0o3770;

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

/// What `fleetd login-refresh` prints.
///
/// The verdict word, then the access token expiry in milliseconds when the verdict is
/// [`Verdict::Refreshed`] and the expiry is known. The expiry is a timestamp and never a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// What the attempt found.
    pub verdict: Verdict,
    /// Expiry of the access token now in the login, in milliseconds since the epoch.
    pub expires_at: Option<u64>,
}

impl Report {
    /// The line the child prints.
    #[must_use]
    pub fn line(&self) -> String {
        self.expires_at.map_or_else(
            || self.verdict.word().to_owned(),
            |expires| format!("{} {expires}", self.verdict.word()),
        )
    }

    /// The report a printed line names.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split(' ');
        let verdict = Verdict::from_word(parts.next()?)?;
        let expires_at = match parts.next() {
            Some(raw) => Some(raw.parse().ok()?),
            None => None,
        };
        parts.next().is_none().then_some(Self {
            verdict,
            expires_at,
        })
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
    /// The box-private directory where scratch directories are made.
    pub scratch_root: PathBuf,
    /// Longest the request may run.
    pub timeout: Duration,
}

impl Args {
    /// The arguments of a refresh of `dir` with `claude_bin`, scratch under `scratch_root`.
    #[must_use]
    pub fn new(dir: PathBuf, claude_bin: PathBuf, if_stale: bool, scratch_root: PathBuf) -> Self {
        Self {
            dir,
            claude_bin,
            if_stale,
            scratch_root,
            timeout: CLAUDE_TIMEOUT,
        }
    }
}

/// Refreshes the login in `args.dir`. The credentials file ends group readable after every
/// outcome, a kill included.
#[must_use]
pub fn refresh(args: &Args) -> Report {
    let transient = Report {
        verdict: Verdict::Transient,
        expires_at: None,
    };
    let Ok(dir) = open_dir(&args.dir) else {
        return transient;
    };
    if !login_dir_sealed(&dir) {
        return transient;
    }
    if DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&args.scratch_root)
        .is_err()
        || !private_dir(&args.scratch_root)
    {
        return transient;
    }
    sweep(&args.scratch_root, SWEEP_AGE);
    let verdict = attempt(args, &dir);
    repair_credentials(&dir);
    let expires_at = if verdict == Verdict::Refreshed {
        read_credentials(&dir)
            .ok()
            .and_then(|(bytes, _)| expires_at(&bytes))
    } else {
        None
    };
    Report {
        verdict,
        expires_at,
    }
}

/// Removes the live scratch directories under `root` that are at least `min_age` old, and the
/// kept ones that are at least [`KEPT_MAX_AGE`] old.
pub fn sweep(root: &Path, min_age: Duration) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let age = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok());
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let live = name.starts_with(SCRATCH_PREFIX) && age.is_some_and(|age| age >= min_age);
        let kept = name.starts_with(KEPT_PREFIX) && age.is_some_and(|age| age >= KEPT_MAX_AGE);
        if is_dir && (live || kept) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Sweeps `root` with [`SWEEP_AGE`] when it is private to the caller, and does nothing otherwise.
pub fn sweep_private(root: &Path) {
    if private_dir(root) {
        sweep(root, SWEEP_AGE);
    }
}

fn private_dir(path: &Path) -> bool {
    let Ok(fd) = open_dir(path) else {
        return false;
    };
    fstat(&fd).is_ok_and(|stat| {
        stat.st_uid == rustix::process::geteuid().as_raw() && stat.st_mode.trailing_zeros() >= 6
    })
}

/// Makes the login directory setgid and sticky (3770) when the caller owns it. A directory of
/// another owner is refused.
fn login_dir_sealed(dir: &OwnedFd) -> bool {
    let Ok(stat) = fstat(dir) else {
        return false;
    };
    if stat.st_uid != rustix::process::geteuid().as_raw() {
        return false;
    }
    if stat.st_mode & 0o7777 == LOGIN_DIR_MODE {
        return true;
    }
    fchmod(dir, Mode::from_raw_mode(LOGIN_DIR_MODE)).is_ok()
        && fstat(dir).is_ok_and(|after| after.st_mode & 0o7777 == LOGIN_DIR_MODE)
}

fn note(message: &str) {
    let _ = writeln!(io::stderr(), "fleetd login-refresh: {message}");
}

fn attempt(args: &Args, dir: &OwnedFd) -> Verdict {
    let Ok((held, identity)) = read_credentials(dir) else {
        return Verdict::Transient;
    };
    if args.if_stale && !stale(&held) {
        return Verdict::Refreshed;
    }
    let Ok(mut scratch) = Scratch::create(&args.scratch_root, &login_name(&args.dir)) else {
        return Verdict::Transient;
    };
    if scratch.put_credentials(&held).is_err() {
        return Verdict::Transient;
    }
    let verdict = run_claude(args, scratch.path())
        .map_or(Verdict::Transient, |ran| classify(ran.code, &ran.output));
    if verdict == Verdict::Dead {
        return verdict;
    }
    let rotated = scratch
        .credentials()
        .filter(|now| *now != held && is_login(now));
    rotated.map_or(verdict, |now| {
        copy_back(
            dir,
            &mut scratch,
            &Rotation {
                held: &held,
                now: &now,
            },
            identity,
            verdict,
        )
    })
}

struct Rotation<'a> {
    held: &'a [u8],
    now: &'a [u8],
}

fn copy_back(
    dir: &OwnedFd,
    scratch: &mut Scratch,
    rotation: &Rotation<'_>,
    identity: Identity,
    verdict: Verdict,
) -> Verdict {
    if unchanged(dir, identity) {
        if publish(dir, rotation.now).is_ok() {
            return verdict;
        }
        keep_and_note(scratch, "the rotated token could not be copied back");
        return Verdict::Transient;
    }
    if fresh_sign_in(dir, rotation.held, identity) {
        note("a new sign-in landed during the refresh, so the rotated token was not copied back");
        return verdict;
    }
    keep_and_note(scratch, "the credentials changed during the refresh");
    Verdict::Transient
}

fn keep_and_note(scratch: &mut Scratch, reason: &str) {
    match scratch.keep() {
        Some(kept) => note(&format!(
            "{reason}, and the rotated token is kept in {}",
            kept.display()
        )),
        None => note(&format!(
            "{reason}, and the rotated token could not be kept"
        )),
    }
}

fn refresh_token(credentials: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(credentials)
        .ok()?
        .get("claudeAiOauth")?
        .get("refreshToken")?
        .as_str()
        .map(str::to_owned)
}

fn fresh_sign_in(dir: &OwnedFd, held: &[u8], identity: Identity) -> bool {
    let Ok((now, seen)) = read_credentials(dir) else {
        return false;
    };
    let (Some(before), Some(after)) = (refresh_token(held), refresh_token(&now)) else {
        return false;
    };
    let later = seen.mtime > identity.mtime
        || (seen.mtime == identity.mtime && seen.mtime_nsec > identity.mtime_nsec);
    before != after && later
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
    open_regular_of(dir, name, Some(rustix::process::geteuid().as_raw()))
}

fn open_regular_of(dir: &OwnedFd, name: &str, owner: Option<u32>) -> io::Result<File> {
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || owner.is_some_and(|owner| stat.st_uid != owner)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl Identity {
    fn of(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        })
    }
}

fn read_credentials(dir: &OwnedFd) -> io::Result<(Vec<u8>, Identity)> {
    let file = open_regular(dir, CREDENTIALS)?;
    let identity = Identity::of(&file)?;
    Ok((read_capped(file, CREDENTIALS_CAP)?, identity))
}

fn unchanged(dir: &OwnedFd, identity: Identity) -> bool {
    open_regular(dir, CREDENTIALS)
        .and_then(|file| Identity::of(&file))
        .is_ok_and(|now| now == identity)
}

fn is_login(credentials: &[u8]) -> bool {
    serde_json::from_slice::<Value>(credentials)
        .is_ok_and(|value| value.get("claudeAiOauth").is_some_and(Value::is_object))
}

/// The exit status `fleetd login-check` returns when the credentials file cannot be made
/// readable by the login directory's group. `claude auth status` never exits with it.
pub const UNREADABLE_EXIT: u8 = 78;

/// Whether the job group can read the credentials file of a login directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// There is no credentials file, so there is nothing to read or repair.
    Absent,
    /// The file already has the directory's group and mode 0640.
    Readable,
    /// The file had another group or mode and now has the directory's group and mode 0640.
    Repaired,
    /// The file is not a regular file of the caller, or its group or mode could not be set.
    Unreadable,
}

/// The exit status `fleetd login-probe` returns when the credentials file parses as no login.
pub const MALFORMED_EXIT: u8 = 79;

/// The file of a setup-token login that the pickup script reads.
const OAUTH_TOKEN: &str = "oauth-token";

/// What the job account sees in a login directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// Every file that exists opens and the credentials file, when present, holds a login.
    Usable,
    /// A file is a link, is not a regular file, or cannot be opened or read by this account.
    Unreadable,
    /// The credentials file is over the size cap or is not JSON with a `claudeAiOauth` object.
    Malformed,
}

/// Opens the credentials file and the setup token of the login directory `dir` read-only, as the
/// calling account, and checks the credentials parse as a login.
///
/// It never changes a mode or an owner, never follows a link, and returns no file content. A file
/// of any owner is accepted: the directory check of ADR-0095 owns the owner rule, and this probe
/// answers only whether the calling account can read what a job reads.
#[must_use]
pub fn probe_access(dir: &Path) -> Probe {
    let Ok(dir) = open_dir(dir) else {
        return Probe::Unreadable;
    };
    match open_regular_of(&dir, OAUTH_TOKEN, None) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Probe::Unreadable,
    }
    let file = match open_regular_of(&dir, CREDENTIALS, None) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Probe::Usable,
        Err(_) => return Probe::Unreadable,
    };
    let mut bytes = Vec::new();
    if file
        .take(CREDENTIALS_CAP.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Probe::Unreadable;
    }
    if bytes.len() as u64 > CREDENTIALS_CAP || !is_login(&bytes) {
        return Probe::Malformed;
    }
    Probe::Usable
}

/// Gives the credentials file the group of the login directory and mode 0640, through the open
/// descriptors only. A file that is a link, a non-regular file or another user's is
/// [`Access::Unreadable`] and is never touched.
fn repair_credentials(dir: &OwnedFd) -> Access {
    let file = match open_regular(dir, CREDENTIALS) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Access::Absent,
        Err(_) => return Access::Unreadable,
    };
    let (Ok(want), Ok(have)) = (fstat(dir), fstat(&file)) else {
        return Access::Unreadable;
    };
    if have.st_gid == want.st_gid && have.st_mode & 0o7777 == GROUP_READABLE {
        return Access::Readable;
    }
    let chowned =
        have.st_gid == want.st_gid || fchown(&file, None, Some(Gid::from_raw(want.st_gid))).is_ok();
    let chmodded = fchmod(&file, Mode::from_raw_mode(GROUP_READABLE)).is_ok();
    let fixed = fstat(&file)
        .is_ok_and(|now| now.st_gid == want.st_gid && now.st_mode & 0o7777 == GROUP_READABLE);
    if chowned && chmodded && fixed {
        Access::Repaired
    } else {
        Access::Unreadable
    }
}

/// Repairs and judges the credentials file of the login directory `dir`, as the box user.
///
/// A directory that is not a directory or cannot be opened without following a link is
/// [`Access::Unreadable`].
#[must_use]
pub fn check_access(dir: &Path) -> Access {
    open_dir(dir).map_or(Access::Unreadable, |fd| repair_credentials(&fd))
}

fn publish(dir: &OwnedFd, credentials: &[u8]) -> io::Result<()> {
    if !is_login(credentials) {
        return Err(io::Error::other("credentials are not a login"));
    }
    for _ in 0..TEMP_TRIES {
        let temp = format!("{CREDENTIALS}.{}.tmp", random_suffix()?);
        match write_temp(dir, &temp, credentials) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                let _ = unlinkat(dir, temp.as_str(), AtFlags::empty());
                return Err(err);
            }
            Ok(()) => {
                let renamed = renameat(dir, temp.as_str(), dir, CREDENTIALS);
                if renamed.is_err() {
                    let _ = unlinkat(dir, temp.as_str(), AtFlags::empty());
                }
                return Ok(renamed?);
            }
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn random_suffix() -> io::Result<String> {
    let mut bytes = [0_u8; 8];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:016x}", u64::from_le_bytes(bytes)))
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

struct Scratch {
    path: PathBuf,
    login: String,
    kept: bool,
}

impl Scratch {
    fn create(root: &Path, login: &str) -> io::Result<Self> {
        let path = root.join(format!("{SCRATCH_PREFIX}{}", random_suffix()?));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self {
            path,
            login: login.to_owned(),
            kept: false,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn put_credentials(&self, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.path.join(CREDENTIALS))?;
        file.write_all(bytes)
    }

    fn credentials(&self) -> Option<Vec<u8>> {
        let dir = open_dir(&self.path).ok()?;
        read_credentials(&dir).ok().map(|(bytes, _)| bytes)
    }

    fn keep(&mut self) -> Option<PathBuf> {
        let parent = self.path.parent()?.to_path_buf();
        let prefix = kept_prefix(&self.login);
        let kept = parent.join(format!("{prefix}{}", random_suffix().ok()?));
        for entry in std::fs::read_dir(&self.path).ok()?.flatten() {
            if entry.file_name() != CREDENTIALS {
                let _ = std::fs::remove_file(entry.path())
                    .or_else(|_| std::fs::remove_dir_all(entry.path()));
            }
        }
        std::fs::rename(&self.path, &kept).ok()?;
        self.path.clone_from(&kept);
        self.kept = true;
        prune_kept(&parent, &prefix, &kept);
        Some(kept)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.kept {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn login_name(dir: &Path) -> String {
    dir.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

fn kept_prefix(login: &str) -> String {
    format!("{KEPT_PREFIX}{login}-")
}

fn prune_kept(root: &Path, prefix: &str, newest: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let same_login = name.strip_prefix(prefix).is_some_and(|rest| {
            rest.len() == 16 && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        if same_login && entry.path() != newest && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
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

struct Ran {
    code: Option<i32>,
    output: Vec<u8>,
}

/// Runs `claude` and returns what it left, or `None` when it could not start. A timeout, a
/// signal death and unreadable or oversized output leave an empty output, so the caller still
/// reads the scratch credentials.
fn run_claude(args: &Args, scratch: &Path) -> Option<Ran> {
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
    let code = status.and_then(|status| status.code());
    let output = if code.is_some() {
        File::open(&out_path)
            .ok()
            .and_then(|file| read_capped(file, OUTPUT_CAP).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Some(Ran { code, output })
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
login=$(sed -n 's/.*"login":"\([^"]*\)".*/\1/p' "$creds")
mode=$(sed -n 's/.*"mode":"\([a-z0-9_]*\)".*/\1/p' "$creds")
rec=$(sed -n 's/.*"record":"\([^"]*\)".*/\1/p' "$creds")
{ ls -A "$d"; echo "HOME=$HOME"; echo "CFG=$CLAUDE_CONFIG_DIR"; echo "ARGS=$*"; env | wc -l; } > "$rec/seen"
case "$mode" in
rotate)
  printf '{"claudeAiOauth":{"expiresAt":99999999999999,"mode":"rotate","record":"%s"}}' "$rec" > "$creds"
  echo '{"type":"result","subtype":"success","is_error":false,"api_error_status":null,"result":"ok"}'
  ;;
rotate_locked)
  chmod 1500 "$login"
  printf '{"claudeAiOauth":{"expiresAt":99999999999999,"mode":"rotate_locked","record":"%s"}}' "$rec" > "$creds"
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
rotate_hang)
  printf '{"claudeAiOauth":{"expiresAt":99999999999999,"mode":"rotate_hang","record":"%s"}}' "$rec" > "$creds"
  exec sleep 30
  ;;
rotate_flood)
  printf '{"claudeAiOauth":{"expiresAt":99999999999999,"mode":"rotate_flood","record":"%s"}}' "$rec" > "$creds"
  head -c 40000 /dev/zero | tr '\0' x
  ;;
touched)
  sleep 0.1
  touch "$login/.credentials.json"
  printf '{"claudeAiOauth":{"expiresAt":99999999999999,"mode":"touched","refreshToken":"rot","record":"%s"}}' "$rec" > "$creds"
  echo '{"type":"result","subtype":"success","is_error":false,"api_error_status":null,"result":"ok"}'
  ;;
relogin)
  sleep 0.1
  printf '{"claudeAiOauth":{"expiresAt":1,"mode":"rotate","who":"user","refreshToken":"new","record":"%s"}}' "$rec" > "$login/relogin.tmp"
  mv "$login/relogin.tmp" "$login/.credentials.json"
  printf '{"claudeAiOauth":{"expiresAt":99999999999999,"mode":"relogin","refreshToken":"rot","record":"%s"}}' "$rec" > "$creds"
  echo '{"type":"result","subtype":"success","is_error":false,"api_error_status":null,"result":"ok"}'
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
                r#"{{"claudeAiOauth":{{"expiresAt":{expires},"mode":"{mode}","refreshToken":"old","record":"{}","login":"{}"}}}}"#,
                login.record.path().display(),
                login.dir.path().display()
            );
            std::fs::set_permissions(login.scratch.path(), std::fs::Permissions::from_mode(0o700))?;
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

    fn other_group() -> Option<u32> {
        let own = rustix::process::getegid();
        if rustix::process::geteuid().is_root() {
            return Some(own.as_raw().wrapping_add(4242));
        }
        rustix::process::getgroups()
            .ok()?
            .into_iter()
            .find(|gid| *gid != own)
            .map(Gid::as_raw)
    }

    #[test]
    fn a_private_or_foreign_group_credentials_file_ends_group_readable() -> TestResult {
        let login = Login::new("rotate", 1)?;
        let file = login.dir.path().join(CREDENTIALS);
        assert_eq!(check_access(login.dir.path()), Access::Repaired);
        assert_eq!(login.mode()?, 0o640);
        assert_eq!(check_access(login.dir.path()), Access::Readable);
        if let Some(gid) = other_group() {
            std::os::unix::fs::chown(&file, None, Some(gid))?;
            assert_eq!(check_access(login.dir.path()), Access::Repaired);
            assert_eq!(
                std::fs::metadata(&file)?.gid(),
                std::fs::metadata(login.dir.path())?.gid()
            );
        }
        Ok(())
    }

    #[test]
    fn a_linked_credentials_file_is_unreadable_and_its_target_is_untouched() -> TestResult {
        let login = Login::new("rotate", 1)?;
        let file = login.dir.path().join(CREDENTIALS);
        let target = login.dir.path().join("target");
        std::fs::rename(&file, &target)?;
        symlink(&target, &file)?;
        assert_eq!(check_access(login.dir.path()), Access::Unreadable);
        assert_eq!(std::fs::metadata(&target)?.mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn a_login_without_credentials_is_absent_and_a_linked_directory_is_unreadable() -> TestResult {
        let login = Login::new("rotate", 1)?;
        std::fs::remove_file(login.dir.path().join(CREDENTIALS))?;
        assert_eq!(check_access(login.dir.path()), Access::Absent);
        let link = login.scratch.path().join("link");
        symlink(login.dir.path(), &link)?;
        assert_eq!(check_access(&link), Access::Unreadable);
        Ok(())
    }

    #[test]
    fn a_refresh_runs_in_an_isolated_scratch_dir_and_copies_back_group_readable() -> TestResult {
        let login = Login::new("rotate", 1)?;
        std::fs::write(login.dir.path().join("settings.json"), r#"{"hooks":{}}"#)?;
        std::fs::write(login.dir.path().join(".claude.json"), "{}")?;
        let verdict = refresh(&login.args(false)).verdict;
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
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Transient);
        assert!(!login.record.path().join("seen").exists());
        Ok(())
    }

    #[test]
    fn a_missing_credentials_file_is_transient_and_never_dead() -> TestResult {
        let login = Login::new("rotate", 1)?;
        std::fs::remove_file(login.dir.path().join(CREDENTIALS))?;
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Transient);
        assert!(!login.record.path().join("seen").exists());
        Ok(())
    }

    #[test]
    fn an_access_token_with_time_left_skips_the_request_only_when_asked() -> TestResult {
        let login = Login::new("rotate", 99_999_999_999_999)?;
        assert_eq!(refresh(&login.args(true)).verdict, Verdict::Refreshed);
        assert!(!login.record.path().join("seen").exists());
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Refreshed);
        assert!(login.record.path().join("seen").exists());
        Ok(())
    }

    #[test]
    fn a_401_is_dead_and_a_server_error_is_transient_and_neither_copies_back() -> TestResult {
        let dead = Login::new("expired", 1)?;
        let before = std::fs::read(dead.dir.path().join(CREDENTIALS))?;
        assert_eq!(refresh(&dead.args(false)).verdict, Verdict::Dead);
        assert_eq!(std::fs::read(dead.dir.path().join(CREDENTIALS))?, before);
        assert_eq!(dead.mode()?, 0o640);
        let transient = Login::new("server", 1)?;
        assert_eq!(refresh(&transient.args(false)).verdict, Verdict::Transient);
        Ok(())
    }

    #[test]
    fn a_timeout_kills_the_group_and_still_fixes_the_mode() -> TestResult {
        let login = Login::new("hang", 1)?;
        let mut args = login.args(false);
        args.timeout = Duration::from_millis(500);
        assert_eq!(refresh(&args).verdict, Verdict::Transient);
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
    fn a_report_round_trips_through_its_line() {
        for verdict in [Verdict::Refreshed, Verdict::Dead, Verdict::Transient] {
            for expires_at in [None, Some(1_700_000_000_000)] {
                let report = Report {
                    verdict,
                    expires_at,
                };
                assert_eq!(Report::parse(&report.line()), Some(report));
            }
        }
        for bad in ["refreshed\n", "refreshed x", "refreshed 1 2", "", "other 1"] {
            assert_eq!(Report::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_refresh_reports_the_expiry_of_the_token_it_leaves() -> TestResult {
        let login = Login::new("rotate", 1)?;
        let report = refresh(&login.args(false));
        assert_eq!(report.expires_at, Some(99_999_999_999_999));
        Ok(())
    }

    #[test]
    fn a_rotated_token_survives_a_timeout_and_oversized_output() -> TestResult {
        for mode in ["rotate_hang", "rotate_flood"] {
            let login = Login::new(mode, 1)?;
            let mut args = login.args(false);
            args.timeout = Duration::from_millis(800);
            assert_eq!(refresh(&args).verdict, Verdict::Transient, "{mode}");
            let kept = std::fs::read_to_string(login.dir.path().join(CREDENTIALS))?;
            assert!(kept.contains("99999999999999"), "{mode}");
            assert_eq!(login.mode()?, 0o640);
        }
        Ok(())
    }

    #[test]
    fn a_planted_temp_name_cannot_block_the_copy_back() -> TestResult {
        let login = Login::new("rotate", 1)?;
        let planted = login
            .dir
            .path()
            .join(format!("{CREDENTIALS}.{}.tmp", std::process::id()));
        std::fs::write(&planted, "planted")?;
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Refreshed);
        let kept = std::fs::read_to_string(login.dir.path().join(CREDENTIALS))?;
        assert!(kept.contains("99999999999999"));
        assert_eq!(std::fs::read_to_string(planted)?, "planted");
        Ok(())
    }

    #[test]
    fn a_failed_copy_back_keeps_the_rotated_token_in_the_scratch_root() -> TestResult {
        if rustix::process::geteuid().is_root() {
            return Ok(());
        }
        let login = Login::new("rotate_locked", 1)?;
        let verdict = refresh(&login.args(false)).verdict;
        std::fs::set_permissions(login.dir.path(), std::fs::Permissions::from_mode(0o700))?;
        assert_eq!(verdict, Verdict::Transient);
        let kept: Vec<_> = std::fs::read_dir(login.scratch.path())?.collect::<Result<_, _>>()?;
        assert_eq!(kept.len(), 1);
        let name = kept[0].file_name().to_string_lossy().into_owned();
        assert!(name.starts_with(KEPT_PREFIX), "{name}");
        let saved = std::fs::read_to_string(kept[0].path().join(CREDENTIALS))?;
        assert!(saved.contains("99999999999999"));
        assert_eq!(std::fs::metadata(kept[0].path())?.mode() & 0o777, 0o700);
        Ok(())
    }

    #[test]
    fn a_login_replaced_during_the_refresh_is_not_overwritten() -> TestResult {
        let login = Login::new("relogin", 1)?;
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Refreshed);
        let now = std::fs::read_to_string(login.dir.path().join(CREDENTIALS))?;
        assert!(now.contains(r#""who":"user""#));
        assert!(!now.contains("99999999999999"));
        assert_eq!(std::fs::read_dir(login.scratch.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_touched_credentials_file_keeps_the_rotated_token_in_the_scratch_root() -> TestResult {
        let login = Login::new("touched", 1)?;
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Transient);
        let live = std::fs::read_to_string(login.dir.path().join(CREDENTIALS))?;
        assert!(live.contains(r#""refreshToken":"old""#));
        let kept: Vec<_> = std::fs::read_dir(login.scratch.path())?.collect::<Result<_, _>>()?;
        assert_eq!(kept.len(), 1);
        let saved = std::fs::read_to_string(kept[0].path().join(CREDENTIALS))?;
        assert!(saved.contains(r#""refreshToken":"rot""#));
        Ok(())
    }

    #[test]
    fn only_the_newest_kept_dir_stays_and_it_holds_only_the_credentials() -> TestResult {
        let login = Login::new("touched", 1)?;
        let name = login_name(login.dir.path());
        let older = login
            .scratch
            .path()
            .join(format!("fleet-kept-{name}-0000000000000000"));
        std::fs::create_dir(&older)?;
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Transient);
        assert!(!older.exists());
        let kept: Vec<_> = std::fs::read_dir(login.scratch.path())?.collect::<Result<_, _>>()?;
        assert_eq!(kept.len(), 1);
        let files: Vec<_> = std::fs::read_dir(kept[0].path())?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<Result<_, _>>()?;
        assert_eq!(files, [CREDENTIALS]);
        Ok(())
    }

    #[test]
    fn the_startup_sweep_skips_a_root_that_is_not_private() -> TestResult {
        let root = tempfile::tempdir()?;
        let stale = root.path().join("fleet-refresh-a");
        std::fs::create_dir(&stale)?;
        File::open(&stale)?.set_modified(SystemTime::now() - SWEEP_AGE - Duration::from_mins(1))?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755))?;
        sweep_private(root.path());
        assert!(stale.exists());
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        sweep_private(root.path());
        assert!(!stale.exists());
        Ok(())
    }

    #[test]
    fn another_logins_kept_dir_survives_a_keep() -> TestResult {
        let login = Login::new("touched", 1)?;
        let other = login
            .scratch
            .path()
            .join("fleet-kept-other-0000000000000000");
        std::fs::create_dir(&other)?;
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Transient);
        assert!(other.exists());
        Ok(())
    }

    #[test]
    fn a_sticky_or_group_only_login_dir_is_repaired_to_3770() -> TestResult {
        for mode in [0o1777, 0o1770, 0o3777] {
            let login = Login::new("rotate", 1)?;
            std::fs::set_permissions(login.dir.path(), std::fs::Permissions::from_mode(mode))?;
            assert_eq!(refresh(&login.args(false)).verdict, Verdict::Refreshed);
            assert_eq!(std::fs::metadata(login.dir.path())?.mode() & 0o7777, 0o3770);
        }
        Ok(())
    }

    #[test]
    fn a_2770_login_dir_is_migrated_to_3770_and_a_loose_scratch_root_is_refused() -> TestResult {
        let login = Login::new("rotate", 1)?;
        std::fs::set_permissions(login.dir.path(), std::fs::Permissions::from_mode(0o2770))?;
        assert_eq!(refresh(&login.args(false)).verdict, Verdict::Refreshed);
        assert_eq!(std::fs::metadata(login.dir.path())?.mode() & 0o7777, 0o3770);
        let loose = Login::new("rotate", 1)?;
        std::fs::set_permissions(loose.scratch.path(), std::fs::Permissions::from_mode(0o755))?;
        assert_eq!(refresh(&loose.args(false)).verdict, Verdict::Transient);
        assert!(!loose.record.path().join("seen").exists());
        Ok(())
    }

    #[test]
    fn the_sweep_removes_old_live_scratch_dirs_and_keeps_the_rest() -> TestResult {
        let root = tempfile::tempdir()?;
        for name in ["fleet-refresh-a", "fleet-kept-a", "other"] {
            std::fs::create_dir(root.path().join(name))?;
        }
        sweep(root.path(), Duration::from_mins(1));
        assert_eq!(std::fs::read_dir(root.path())?.count(), 3);
        let old = SystemTime::now() - KEPT_MAX_AGE - Duration::from_mins(1);
        File::open(root.path().join("fleet-kept-a"))?.set_modified(old)?;
        sweep(root.path(), Duration::ZERO);
        let mut left: Vec<String> = std::fs::read_dir(root.path())?
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_, _>>()?;
        left.sort();
        assert_eq!(left, ["other"]);
        Ok(())
    }
}
