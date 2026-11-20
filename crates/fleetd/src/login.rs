//! Claude login status reports (ADR-0087, ADR-0094).
//!
//! For each directory under the logins root whose name passes [`LoginName`], fleetd runs
//! `claude auth status` with `CLAUDE_CONFIG_DIR` set to it and reports the result to
//! `ReportLogin`: `ready` for exit 0, `auth_failed` for exit 1 or an expiry in the past, and
//! `loginExpiresAt` when the status output carries one. Any other outcome (a spawn failure, a
//! timeout, another exit code) reports nothing, so a transient error leaves the registered
//! state as it was. fleetd lists directory names and never opens `.credentials.json` or any other
//! file in a login directory. The child runs with a cleared environment: no Fleet token reaches
//! it.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use fleet_core::LoginName;
use fleet_proto::v1::fleet_logins_client::FleetLoginsClient;
use fleet_proto::v1::{LoginState, ReportLoginRequest};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::MissedTickBehavior;
use tonic::Request;
use tonic::transport::Channel;

use crate::system::now_ms;
use crate::token::Token;
use crate::transport::endpoint;

/// Environment variable holding the absolute path of the logins root.
pub const LOGINS_DIR_ENV: &str = "FLEETD_LOGINS_DIR";

/// Time between status sweeps.
pub const LOGIN_REPORT_PERIOD: Duration = Duration::from_secs(30 * 60);

/// Longest a `claude auth status` run may take.
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(20);

/// Most bytes of status output that are parsed. Longer output is ignored.
pub const STATUS_OUTPUT_CAP: usize = 16 * 1024;

/// Most directory entries one sweep looks at.
pub const MAX_SWEEP_ENTRIES: usize = 64;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// What a status run says about one login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// The login is signed in.
    Ready {
        /// `loginExpiresAt`, in milliseconds since the epoch, when the output has one.
        expires_at_ms: Option<u64>,
    },
    /// The login needs a new sign-in.
    AuthFailed,
    /// The run says nothing about the login.
    Unknown,
}

fn parse_expiry(stdout: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(stdout)
        .ok()?
        .get("loginExpiresAt")?
        .as_u64()
}

/// Turns an exit code and the status output into a [`Check`].
///
/// Exit 0 is `Ready`, unless the output carries an expiry at or before `now_ms`, which is
/// `AuthFailed`. Exit 1 is `AuthFailed`. Anything else is `Unknown`.
pub fn classify(code: Option<i32>, stdout: &[u8], now_ms: u64) -> Check {
    match code {
        Some(0) => {
            let expires_at_ms = parse_expiry(stdout);
            if expires_at_ms.is_some_and(|ms| ms <= now_ms) {
                Check::AuthFailed
            } else {
                Check::Ready { expires_at_ms }
            }
        }
        Some(1) => Check::AuthFailed,
        _ => Check::Unknown,
    }
}

async fn run_status(claude_bin: &Path, config_dir: &Path) -> Option<(Option<i32>, Vec<u8>)> {
    let mut command = Command::new(claude_bin);
    command
        .args(["auth", "status"])
        .env_clear()
        .env("CLAUDE_CONFIG_DIR", config_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for name in ["PATH", "HOME"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let work = async {
        let mut buf = Vec::new();
        let cap = u64::try_from(STATUS_OUTPUT_CAP).unwrap_or(u64::MAX);
        let _ = (&mut stdout)
            .take(cap.saturating_add(1))
            .read_to_end(&mut buf)
            .await;
        if buf.len() > STATUS_OUTPUT_CAP {
            buf.clear();
        }
        let status = child.wait().await.ok()?;
        Some((status.code(), buf))
    };
    let outcome = tokio::time::timeout(STATUS_TIMEOUT, work)
        .await
        .ok()
        .flatten();
    drop(stdout);
    outcome
}

/// Runs `claude auth status` for the login directory `config_dir` and classifies the result.
pub async fn check(claude_bin: &Path, config_dir: &Path) -> Check {
    match run_status(claude_bin, config_dir).await {
        Some((code, stdout)) => classify(code, &stdout, now_ms()),
        None => Check::Unknown,
    }
}

fn login_names(root: &Path) -> Vec<LoginName> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<LoginName> = entries
        .filter_map(Result::ok)
        .take(MAX_SWEEP_ENTRIES)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|n| LoginName::new(n).ok())
        })
        .collect();
    names.sort();
    names
}

/// Why a reporter could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReporterError {
    /// The server URL is not a valid endpoint.
    InvalidUrl,
    /// The logins root is not an absolute path.
    RelativeRoot,
}

impl fmt::Display for ReporterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidUrl => "FLEET_SERVER_URL is not a valid URL",
            Self::RelativeRoot => "the logins root must be an absolute path",
        })
    }
}

impl std::error::Error for ReporterError {}

/// Sweeps the logins root and reports each login to the server.
pub struct LoginReporter {
    channel: Channel,
    token: Token,
    claude_bin: PathBuf,
    root: PathBuf,
    period: Duration,
}

impl fmt::Debug for LoginReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginReporter").finish_non_exhaustive()
    }
}

impl LoginReporter {
    /// Builds a reporter for `url` that sends `token` and scans `root`. Call it inside a tokio
    /// runtime.
    ///
    /// # Errors
    ///
    /// Fails when the URL is not an endpoint or `root` is not absolute.
    pub fn new(
        url: &str,
        token: &Token,
        claude_bin: PathBuf,
        root: PathBuf,
    ) -> Result<Self, ReporterError> {
        if !root.is_absolute() {
            return Err(ReporterError::RelativeRoot);
        }
        let endpoint = endpoint(url, None).map_err(|_| ReporterError::InvalidUrl)?;
        Ok(Self {
            channel: endpoint.connect_lazy(),
            token: token.clone(),
            claude_bin,
            root,
            period: LOGIN_REPORT_PERIOD,
        })
    }

    /// Replaces the time between sweeps, [`LOGIN_REPORT_PERIOD`] by default.
    #[must_use]
    pub const fn with_period(mut self, period: Duration) -> Self {
        self.period = period;
        self
    }

    /// Sweeps once now and then once per period until `shutdown` resolves.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let mut tick = tokio::time::interval(self.period);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tokio::pin!(shutdown);
        loop {
            let sweep = async {
                tick.tick().await;
                self.sweep().await;
            };
            tokio::select! {
                () = &mut shutdown => return,
                () = sweep => {}
            }
        }
    }

    /// Checks and reports every login directory once.
    pub async fn sweep(&self) {
        let mut client = FleetLoginsClient::new(self.channel.clone());
        for name in login_names(&self.root) {
            let dir = self.root.join(name.as_str());
            let (state, expires_at_ms) = match check(&self.claude_bin, &dir).await {
                Check::Ready { expires_at_ms } => (LoginState::Ready, expires_at_ms),
                Check::AuthFailed => (LoginState::AuthFailed, None),
                Check::Unknown => continue,
            };
            self.send(&mut client, &name, state, expires_at_ms).await;
        }
    }

    async fn send(
        &self,
        client: &mut FleetLoginsClient<Channel>,
        name: &LoginName,
        state: LoginState,
        expires_at_ms: Option<u64>,
    ) {
        let Ok(authorization) = self.token.header() else {
            tracing::warn!("login report failed: token is not usable");
            return;
        };
        let mut request = Request::new(ReportLoginRequest {
            name: name.as_str().to_owned(),
            state: state.into(),
            expires_at_ms,
        });
        request
            .metadata_mut()
            .insert("authorization", authorization);
        match tokio::time::timeout(REQUEST_TIMEOUT, client.report_login(request)).await {
            Ok(Ok(_)) => {}
            Ok(Err(status)) => tracing::warn!(code = ?status.code(), "login report failed"),
            Err(_) => tracing::warn!("login report failed: timed out"),
        }
    }
}
