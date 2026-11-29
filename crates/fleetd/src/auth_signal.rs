//! Authentication failures on the agent's stdout and the mid-job login refresh (ADR-0123).
//!
//! [`classify`] reads one agent stdout line. Only a JSON object of `type` `result` with
//! `is_error` true counts: `api_error_status` 401 is the primary signal, an anchored fixed text in
//! `result` the fallback. A `system` line with `subtype` `api_retry` and `error`
//! `authentication_failed` is a hint and never acts alone. Tool output, file contents and prose
//! sit inside other line types or inside string values, so they never match.
//!
//! The refresh itself runs on the box as the login user, outside the job sandbox, because a job
//! has no route to the OAuth endpoint (ADR-0133). [`StatusRefresh`] holds one lock per login, so
//! one process at a time rotates the refresh token.
//!
//! Inferred, not part of the design: the `error` field name of the `api_retry` line and the exit
//! status 1 of a run that ends on a 401. Neither is verified against a real `claude`.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fleet_core::LoginName;
use serde_json::{Map, Value};

use crate::login::{REFRESH_TIMEOUT, StatusCall};
use crate::login_status::StatusRunner;
use crate::runner::{AgentSpec, MAX_CHUNK_BYTES};

/// Most refreshes one job gets.
pub const MAX_LOGIN_REFRESHES: u32 = 2;

/// How long a refresh counts as current. A job that starts inside this window skips the refresh
/// before launch. Access tokens last longer than this.
pub const FRESH_FOR: Duration = Duration::from_hours(1);

/// Whether a resumed `claude -p` run counts turns and cost across the resume. Unverified. When
/// true the caps pass on unchanged, when false the spend of earlier runs is subtracted.
pub const RESUME_COUNTERS_CUMULATIVE: bool = false;

/// The file a setup-token login stores its token in.
pub const TOKEN_FILE: &str = "oauth-token";

/// Failure of a job whose login could not be refreshed.
pub const ERR_LOGIN_EXPIRED: &str = "login expired and could not be refreshed";

/// Failure of a job whose setup-token login got a 401.
pub const ERR_TOKEN_EXPIRED: &str = "login token expired, store a new token";

/// Failure of a job whose login expired after the refresh limit.
pub const ERR_REFRESH_LIMIT: &str = "login expired again after the refresh limit";

/// Failure of a job that has no session to resume after a refresh.
pub const ERR_NO_SESSION: &str = "agent session is unknown, cannot resume after a login refresh";

const RESUME_PROMPT: &str = "Your login was refreshed after an authentication error. Continue the task from where you stopped.";

const FIXED_TEXTS: [&str; 4] = [
    "Login expired",
    "OAuth token has expired",
    "OAuth session expired and could not be refreshed",
    "API Error: 401",
];

/// What an agent stdout line says about authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSignal {
    /// The run ended on a 401.
    Unauthorized,
    /// The CLI retried after an authentication failure. Never acts alone.
    Hint,
}

/// Classifies one agent stdout line.
#[must_use]
pub fn classify(line: &[u8]) -> Option<AuthSignal> {
    if line.len() > MAX_CHUNK_BYTES || line.first() != Some(&b'{') {
        return None;
    }
    let value: Value = serde_json::from_slice(line).ok()?;
    let object = value.as_object()?;
    match object.get("type")?.as_str()? {
        "result" => result_signal(object),
        "system" => hint(object),
        _ => None,
    }
}

fn result_signal(object: &Map<String, Value>) -> Option<AuthSignal> {
    if !object.get("is_error")?.as_bool()? {
        return None;
    }
    if let Some(Value::Number(status)) = object.get("api_error_status") {
        return (status.as_u64() == Some(401)).then_some(AuthSignal::Unauthorized);
    }
    let text = object.get("result")?.as_str()?;
    FIXED_TEXTS
        .iter()
        .any(|fixed| text.starts_with(fixed))
        .then_some(AuthSignal::Unauthorized)
}

fn hint(object: &Map<String, Value>) -> Option<AuthSignal> {
    (object.get("subtype")?.as_str()? == "api_retry"
        && object.get("error")?.as_str()? == "authentication_failed")
        .then_some(AuthSignal::Hint)
}

/// Turns and dollars the runs of one job have used.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Spent {
    pub(crate) cost_usd: f64,
    pub(crate) turns: u64,
}

/// Auth signals, the latest session and the spend seen on one job's agent stdout.
#[derive(Debug, Default)]
pub(crate) struct AuthWatch {
    unauthorized: bool,
    hinted: bool,
    session: Option<String>,
    spent: Spent,
}

impl AuthWatch {
    pub(crate) fn observe(&mut self, line: &[u8]) {
        match classify(line) {
            Some(AuthSignal::Unauthorized) => self.unauthorized = true,
            Some(AuthSignal::Hint) => self.hinted = true,
            None => {}
        }
        self.note_progress(line);
    }

    fn note_progress(&mut self, line: &[u8]) {
        let wanted = [&b"\"init\""[..], &b"\"result\""[..]];
        if line.len() > MAX_CHUNK_BYTES
            || !wanted
                .iter()
                .any(|key| line.windows(key.len()).any(|window| window == *key))
        {
            return;
        }
        let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("system") if object.get("subtype").and_then(Value::as_str) == Some("init") => {
                if let Some(id) = crate::resume::session_id_of(line) {
                    self.session = Some(id);
                }
            }
            Some("result") => {
                if let Some(cost) = object.get("total_cost_usd").and_then(Value::as_f64)
                    && cost.is_finite()
                    && cost > 0.0
                {
                    self.spent.cost_usd += cost;
                }
                self.spent.turns += object.get("num_turns").and_then(Value::as_u64).unwrap_or(0);
            }
            _ => {}
        }
    }

    pub(crate) fn take_unauthorized(&mut self) -> bool {
        std::mem::take(&mut self.unauthorized)
    }

    pub(crate) fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    pub(crate) const fn spent(&self) -> Spent {
        self.spent
    }

    #[cfg(test)]
    pub(crate) const fn hinted(&self) -> bool {
        self.hinted
    }
}

/// Which cap a resumed run would start over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capped {
    Turns,
    Budget,
}

fn flag_at(argv: &[std::ffi::OsString], flag: &str) -> Option<usize> {
    argv.iter()
        .position(|arg| arg == flag)
        .filter(|at| at + 1 < argv.len())
}

fn value_at(argv: &[std::ffi::OsString], flag: &str) -> Option<(usize, String)> {
    let at = flag_at(argv, flag)?;
    let value = argv.get(at + 1)?.to_str()?;
    Some((at + 1, value.to_owned()))
}

fn set_at(argv: &mut [std::ffi::OsString], at: usize, value: String) {
    if let Some(slot) = argv.get_mut(at) {
        *slot = value.into();
    }
}

/// The spec of the run that continues `prev` after a login refresh.
///
/// The prompt becomes the resume prompt, `--resume <session>` replaces any earlier resume, and
/// `--max-turns` and `--max-budget-usd` shrink by `spent` unless
/// [`RESUME_COUNTERS_CUMULATIVE`].
///
/// # Errors
///
/// [`Capped`] when `spent` already reaches a cap.
pub(crate) fn resume_spec(
    prev: &AgentSpec,
    session: &str,
    spent: Spent,
) -> Result<AgentSpec, Capped> {
    let mut spec = prev.clone();
    if let Some(at) = flag_at(&spec.argv, "--resume") {
        spec.argv.drain(at..=at + 1);
    }
    if let Some(at) = flag_at(&spec.argv, "-p") {
        set_at(&mut spec.argv, at + 1, RESUME_PROMPT.to_owned());
        spec.argv
            .splice(at + 2..at + 2, ["--resume".into(), session.into()]);
    }
    if RESUME_COUNTERS_CUMULATIVE {
        return Ok(spec);
    }
    if let Some((at, value)) = value_at(&spec.argv, "--max-turns")
        && let Ok(cap) = value.parse::<u64>()
    {
        let left = cap.saturating_sub(spent.turns);
        if left == 0 {
            return Err(Capped::Turns);
        }
        set_at(&mut spec.argv, at, left.to_string());
    }
    if let Some((at, value)) = value_at(&spec.argv, "--max-budget-usd")
        && let Ok(cap) = value.parse::<f64>()
    {
        let left = cap - spent.cost_usd;
        if left < 0.01 {
            return Err(Capped::Budget);
        }
        set_at(&mut spec.argv, at, format!("{left:.2}"));
    }
    Ok(spec)
}

/// Whether the login directory `dir` holds a setup token, which is never refreshed.
#[must_use]
pub fn is_token_login(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(TOKEN_FILE)).is_ok()
}

/// The result of one refresh attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    /// The login is signed in with an access expiry far enough ahead and later than before.
    Refreshed,
    /// The login did not refresh.
    Dead,
}

/// The boxed future of [`LoginRefresh::refresh`].
pub type RefreshFuture<'a> = Pin<Box<dyn Future<Output = Refresh> + Send + 'a>>;

/// How a box refreshes a login. Slice 2 adds a server-side implementation.
pub trait LoginRefresh: Send + Sync + Debug {
    /// Refreshes the login `name` whose directory is `dir` now, after a 401.
    fn refresh<'a>(&'a self, name: &'a LoginName, dir: &'a Path) -> RefreshFuture<'a>;

    /// Refreshes the login before a job starts, unless a refresh is still current. A box with no
    /// pre-launch refresh answers [`Refresh::Refreshed`].
    fn ensure<'a>(&'a self, _name: &'a LoginName, _dir: &'a Path) -> RefreshFuture<'a> {
        Box::pin(std::future::ready(Refresh::Refreshed))
    }
}

/// Whether the stdout of a [`StatusCall::Refresh`] is a model answer rather than an error result.
fn answered(stdout: &[u8]) -> bool {
    serde_json::from_slice::<Value>(stdout)
        .ok()
        .and_then(|value| value.get("is_error")?.as_bool())
        .is_some_and(|errored| !errored)
}

type Slot = Arc<tokio::sync::Mutex<Option<Instant>>>;

/// Refreshes through one `claude -p` request as the login user, under one lock per login.
///
/// The request makes Claude renew an expired access token and write the rotated refresh token
/// back. `claude auth status` is not known to do that. The lock holds the time of the last good
/// refresh, so two callers on one login never run two refreshes at once.
#[derive(Debug)]
pub(crate) struct StatusRefresh {
    runner: StatusRunner,
    slots: Mutex<BTreeMap<LoginName, Slot>>,
}

impl StatusRefresh {
    pub(crate) const fn new(runner: StatusRunner) -> Self {
        Self {
            runner,
            slots: Mutex::new(BTreeMap::new()),
        }
    }

    async fn run(&self, name: &LoginName, dir: &Path, force: bool) -> Refresh {
        let slot = Arc::clone(
            self.slots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(name.clone())
                .or_default(),
        );
        let mut last = slot.lock().await;
        if !force && last.is_some_and(|at| at.elapsed() < FRESH_FOR) {
            return Refresh::Refreshed;
        }
        let outcome = self
            .runner
            .run(name, dir, REFRESH_TIMEOUT, StatusCall::Refresh)
            .await;
        if let Some((Some(0), stdout)) = outcome
            && answered(&stdout)
        {
            *last = Some(Instant::now());
            Refresh::Refreshed
        } else {
            *last = None;
            Refresh::Dead
        }
    }
}

impl LoginRefresh for StatusRefresh {
    fn refresh<'a>(&'a self, name: &'a LoginName, dir: &'a Path) -> RefreshFuture<'a> {
        Box::pin(self.run(name, dir, true))
    }

    fn ensure<'a>(&'a self, name: &'a LoginName, dir: &'a Path) -> RefreshFuture<'a> {
        Box::pin(self.run(name, dir, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT_401: &str = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":401,"result":"Failed to authenticate. API Error: 401","session_id":"s1"}"#;

    fn hit(line: &str) -> Option<AuthSignal> {
        classify(line.as_bytes())
    }

    #[test]
    fn a_401_result_line_is_unauthorized() {
        assert_eq!(hit(RESULT_401), Some(AuthSignal::Unauthorized));
        let fallback =
            r#"{"type":"result","is_error":true,"result":"OAuth token has expired. Run /login"}"#;
        assert_eq!(hit(fallback), Some(AuthSignal::Unauthorized));
    }

    #[test]
    fn tool_output_and_prose_with_the_same_words_never_match() {
        let tool = serde_json::json!({
            "type": "user",
            "message": {"content": [{"type": "tool_result", "content": RESULT_401}]},
        });
        let prose = serde_json::json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": "API Error: 401 OAuth token has expired"}]},
        });
        let ok_result =
            r#"{"type":"result","is_error":false,"result":"API Error: 401 is what the doc says"}"#;
        let other_status =
            r#"{"type":"result","is_error":true,"api_error_status":500,"result":"API Error: 401"}"#;
        let unanchored =
            r#"{"type":"result","is_error":true,"result":"the log said Login expired"}"#;
        for line in [tool.to_string(), prose.to_string()] {
            assert_eq!(hit(&line), None);
        }
        for line in [
            ok_result,
            other_status,
            unanchored,
            "API Error: 401",
            "Login expired",
        ] {
            assert_eq!(hit(line), None);
        }
    }

    #[test]
    fn an_api_retry_is_a_hint_and_never_unauthorized() {
        let line = r#"{"type":"system","subtype":"api_retry","error":"authentication_failed"}"#;
        assert_eq!(hit(line), Some(AuthSignal::Hint));
        let mut watch = AuthWatch::default();
        watch.observe(line.as_bytes());
        assert!(watch.hinted());
        assert!(!watch.take_unauthorized());
    }

    #[test]
    fn the_watch_tracks_the_latest_session_and_the_spend() {
        let mut watch = AuthWatch::default();
        for line in [
            r#"{"type":"system","subtype":"init","session_id":"a-1"}"#,
            r#"{"type":"result","is_error":true,"api_error_status":401,"total_cost_usd":0.5,"num_turns":3}"#,
            r#"{"type":"system","subtype":"init","session_id":"b-2"}"#,
        ] {
            watch.observe(line.as_bytes());
        }
        assert_eq!(watch.session(), Some("b-2"));
        assert_eq!(
            watch.spent(),
            Spent {
                cost_usd: 0.5,
                turns: 3
            }
        );
        assert!(watch.take_unauthorized());
        assert!(!watch.take_unauthorized());
    }

    fn spec() -> AgentSpec {
        let argv = [
            "claude",
            "-p",
            "task",
            "--resume",
            "old",
            "--max-turns",
            "10",
            "--max-budget-usd",
            "2.00",
        ];
        AgentSpec {
            argv: argv.map(Into::into).into(),
            ..AgentSpec::default()
        }
    }

    #[test]
    fn a_resume_spec_swaps_prompt_and_session_and_shrinks_the_caps() {
        let spent = Spent {
            cost_usd: 0.5,
            turns: 3,
        };
        let next = resume_spec(&spec(), "new-1", spent).expect("under the caps");
        let argv: Vec<_> = next
            .argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv[..5],
            ["claude", "-p", RESUME_PROMPT, "--resume", "new-1"]
        );
        assert_eq!(argv[5..], ["--max-turns", "7", "--max-budget-usd", "1.50"]);
    }

    #[test]
    fn a_resume_past_a_cap_is_refused() {
        let turns = Spent {
            cost_usd: 0.0,
            turns: 10,
        };
        let budget = Spent {
            cost_usd: 2.0,
            turns: 1,
        };
        assert_eq!(resume_spec(&spec(), "s", turns).err(), Some(Capped::Turns));
        assert_eq!(
            resume_spec(&spec(), "s", budget).err(),
            Some(Capped::Budget)
        );
    }

    fn fake_claude(dir: &Path, result: &str) -> StatusRefresh {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("claude");
        let body = format!(
            "#!/bin/sh\necho \"$@\" >> \"$CLAUDE_CONFIG_DIR/../calls\"\nsleep 0.2\numask 077\necho x > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\necho '{result}'\n"
        );
        std::fs::write(&bin, body).expect("write");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        StatusRefresh::new(StatusRunner::Local { claude_bin: bin })
    }

    fn login(dir: &Path) -> (LoginName, std::path::PathBuf) {
        let config = dir.join("work");
        std::fs::create_dir(&config).expect("mkdir");
        (LoginName::new("work").expect("name"), config)
    }

    #[tokio::test]
    async fn one_refresh_runs_for_concurrent_starts_and_leaves_the_file_to_the_group() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let refresh = fake_claude(dir.path(), r#"{"type":"result","is_error":false}"#);
        let (name, config) = login(dir.path());
        let (a, b) = tokio::join!(
            refresh.ensure(&name, &config),
            refresh.ensure(&name, &config)
        );
        assert_eq!((a, b), (Refresh::Refreshed, Refresh::Refreshed));
        assert_eq!(refresh.ensure(&name, &config).await, Refresh::Refreshed);
        let calls = std::fs::read_to_string(dir.path().join("calls")).expect("calls");
        assert_eq!(calls.lines().count(), 1);
        assert!(calls.starts_with("-p ok --model haiku"));
        let mode = std::fs::metadata(config.join(".credentials.json"))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o770, 0o660);
        assert_eq!(refresh.refresh(&name, &config).await, Refresh::Refreshed);
        let calls = std::fs::read_to_string(dir.path().join("calls")).expect("calls");
        assert_eq!(calls.lines().count(), 2);
    }

    #[tokio::test]
    async fn an_error_result_is_a_dead_login_and_the_next_start_tries_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let refresh = fake_claude(
            dir.path(),
            r#"{"type":"result","is_error":true,"result":"Invalid grant"}"#,
        );
        let (name, config) = login(dir.path());
        assert_eq!(refresh.ensure(&name, &config).await, Refresh::Dead);
        assert_eq!(refresh.ensure(&name, &config).await, Refresh::Dead);
        let calls = std::fs::read_to_string(dir.path().join("calls")).expect("calls");
        assert_eq!(calls.lines().count(), 2);
    }

    #[test]
    fn a_token_file_marks_a_token_login() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!is_token_login(dir.path()));
        std::fs::write(dir.path().join(TOKEN_FILE), "x").expect("write");
        assert!(is_token_login(dir.path()));
    }
}
