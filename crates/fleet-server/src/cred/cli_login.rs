//! CLI sign-in requests and the CLI tokens they mint (ADR-0097, ADR-0098).
//!
//! Every client string is parsed once, here, into a typed value that holds only what the
//! grammar allows. Every refusal is a fixed message that never repeats client input. The store
//! in [`store`] reads time only through an injected [`Clock`](super::clock::Clock).

mod input;
mod store;

use std::fmt;
use std::time::Duration;

pub use input::{
    AuthCode, Challenge, CliLabel, ClientKey, Handle, HexSecret, LoginState, PollSecret, Port,
    SignInCode, Verifier,
};
pub use store::{
    CliLogins, CliToken, Decided, Decision, Description, DeviceStart, LoopbackStart, PollOutcome,
};

use super::users::MAX_LIVE_API_TOKENS;

/// Fixed refusal for any malformed, unknown, expired or used request.
pub const ERR_INVALID: &str = "invalid sign-in request";

/// Fixed refusal when a rate limit is hit.
pub const ERR_RATE: &str = "too many sign-in requests";

/// Fixed refusal when the server holds too many open requests.
pub const ERR_UNAVAILABLE: &str = "sign-in not available";

/// Fixed refusal at the cap of live CLI tokens.
pub const ERR_CAP: &str = "too many cli sign-ins; revoke one on /tokens";

/// Longest accepted CLI host label in characters.
pub const MAX_LABEL_CHARS: usize = 40;

/// Starts one client may make in [`START_WINDOW`].
pub const MAX_STARTS_PER_IP: i64 = 10;

/// Length of the window for [`MAX_STARTS_PER_IP`].
pub const START_WINDOW: Duration = Duration::from_mins(15);

/// Pending requests the server holds across all clients.
pub const MAX_PENDING_GLOBAL: i64 = 200;

/// Pending requests one client holds. A start past it replaces the client's oldest.
pub const MAX_OPEN_PER_IP: i64 = 5;

/// Lifetime of a request until a User approves it.
pub const REQUEST_TTL: Duration = Duration::from_mins(10);

/// Lifetime of the one-shot auth code of a loopback sign-in, from approval.
pub const AUTH_CODE_TTL: Duration = Duration::from_secs(60);

/// Live `cli_login` tokens one user holds.
pub const MAX_LIVE_CLI_TOKENS: i64 = 10;

/// Lifetime of a CLI token.
pub const CLI_TOKEN_LIFETIME: Duration = Duration::from_hours(90 * 24);

/// Wrong sign-in codes one user may enter in [`CODE_FAILURE_WINDOW`].
pub const MAX_CODE_FAILURES_PER_USER: i64 = 5;

/// Wrong sign-in codes all users may enter in [`CODE_FAILURE_WINDOW`].
pub const MAX_CODE_FAILURES_GLOBAL: i64 = 50;

/// Length of the window for the wrong-code limits.
pub const CODE_FAILURE_WINDOW: Duration = Duration::from_mins(15);

/// How long a finished request stays before the reaper deletes it.
pub const REAP_GRACE: Duration = Duration::from_hours(1);

/// First poll interval of a device sign-in, in seconds.
pub const POLL_INTERVAL_SECS: i32 = 5;

/// Seconds added to the interval after a poll that came too early.
pub const SLOW_DOWN_STEP_SECS: i32 = 5;

/// Longest poll interval in seconds.
pub const MAX_POLL_INTERVAL_SECS: i32 = 60;

/// Limits of the store. Tests shrink them; production uses [`Limits::default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Starts per client in `start_window`.
    pub starts_per_ip: i64,
    /// Window of `starts_per_ip`.
    pub start_window: Duration,
    /// Pending requests across all clients.
    pub pending_global: i64,
    /// Pending requests per client.
    pub open_per_ip: i64,
    /// Lifetime of a request until approval.
    pub request_ttl: Duration,
    /// Lifetime of a loopback auth code from approval.
    pub auth_code_ttl: Duration,
    /// Live `cli_login` tokens per user.
    pub cli_tokens_per_user: i64,
    /// Live API tokens of any origin per user.
    pub api_tokens_per_user: i64,
    /// Lifetime of a minted token.
    pub token_lifetime: Duration,
    /// Wrong codes per user in `code_failure_window`.
    pub code_failures_per_user: i64,
    /// Wrong codes across all users in `code_failure_window`.
    pub code_failures_global: i64,
    /// Window of the wrong-code limits.
    pub code_failure_window: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            starts_per_ip: MAX_STARTS_PER_IP,
            start_window: START_WINDOW,
            pending_global: MAX_PENDING_GLOBAL,
            open_per_ip: MAX_OPEN_PER_IP,
            request_ttl: REQUEST_TTL,
            auth_code_ttl: AUTH_CODE_TTL,
            cli_tokens_per_user: MAX_LIVE_CLI_TOKENS,
            api_tokens_per_user: MAX_LIVE_API_TOKENS,
            token_lifetime: CLI_TOKEN_LIFETIME,
            code_failures_per_user: MAX_CODE_FAILURES_PER_USER,
            code_failures_global: MAX_CODE_FAILURES_GLOBAL,
            code_failure_window: CODE_FAILURE_WINDOW,
        }
    }
}

/// Why a CLI sign-in operation failed. Messages are fixed text.
#[derive(Debug)]
pub enum CliLoginError {
    /// The input is malformed, or the request is unknown, expired, used or not the caller's.
    Invalid,
    /// The client hit the start rate limit.
    RateLimited,
    /// The server holds too many open requests.
    Unavailable,
    /// The user holds the cap of live CLI tokens or API tokens.
    TooManyTokens,
    /// The user or the server hit the wrong-code limit.
    TooManyAttempts,
    /// The database failed.
    Db(sqlx::Error),
}

impl fmt::Display for CliLoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => ERR_INVALID,
            Self::RateLimited => ERR_RATE,
            Self::Unavailable => ERR_UNAVAILABLE,
            Self::TooManyTokens => ERR_CAP,
            Self::TooManyAttempts => "too many wrong codes",
            Self::Db(_) => "cli sign-in database error",
        })
    }
}

impl std::error::Error for CliLoginError {}

impl From<sqlx::Error> for CliLoginError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}
