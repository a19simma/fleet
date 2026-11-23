//! The interactive Claude login fan-out broker (ADR-0121).
//!
//! The login box derives an access-token-only credential from the real sign-in. A scheduler
//! opens a `LoginDerive` session on the login box and a `LoginInstall` session on each of the
//! owner's other boxes, and moves one frame between them in memory. The server stores no token:
//! the frame lives in a [`fleet_core::DerivedCredential`] for one pass and is wiped on drop. The
//! tables hold only the mode, the expiry and the failure count, and a log line carries byte
//! counts and durations. Pushes are server-initiated: no client RPC asks for one.

use std::future::Future;
use std::time::Duration;

use fleet_core::{DerivedCredential, LoginName};

mod broker;
mod store;

pub use broker::{Broker, PassReport, PushRefused};
pub use store::{FanoutRow, FanoutStore};

/// `FAILED_PRECONDITION` text for a login report that asks for `interactive-fanout` while
/// `FLEET_LOGIN_FANOUT` is off.
pub const FANOUT_OFF: &str = "interactive login fan-out is off";

/// `FAILED_PRECONDITION` text for a login report from a box that cannot be a fan-out source.
pub const FANOUT_NEEDS_MANAGED_BOX: &str = "interactive login fan-out needs a managed box";

/// Hint shown for a login marked `auth_failed` after repeated derive failures.
pub const AUTH_FAILED_HINT: &str = "login credential could not be derived, sign in again";

/// Remaining credential life under which the scheduler pushes a fresh credential.
pub const PUSH_BEFORE: Duration = Duration::from_hours(3);

/// Hard limit of one derive or install session.
pub const SESSION_LIMIT: Duration = Duration::from_secs(30);

/// How often the scheduler runs a pass.
pub const PASS_INTERVAL: Duration = Duration::from_secs(60);

/// Derive failures in a row that mark a login `auth_failed`.
pub const DERIVE_FAILURES_BEFORE_AUTH_FAILED: i16 = 2;

/// Timing and threshold settings of the broker. Every value is injected so a test shrinks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FanoutLimits {
    /// Pause between scheduler passes.
    pub interval: Duration,
    /// A target whose credential has less life left than this gets a push.
    pub push_before: Duration,
    /// Hard limit of one session.
    pub session_limit: Duration,
}

impl Default for FanoutLimits {
    fn default() -> Self {
        Self {
            interval: PASS_INTERVAL,
            push_before: PUSH_BEFORE,
            session_limit: SESSION_LIMIT,
        }
    }
}

/// Why a session did not deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionError {
    /// The session never ran: the box is offline, busy, paused or not the owner's. Retried on a
    /// later pass and never counted against the login.
    Unavailable,
    /// The session ran and the box ended it badly, sent a bad frame or ran out of time.
    Failed,
}

/// Opens the shell sessions the broker needs. The real implementation rides the shell relay's
/// hub; a test supplies a fake.
pub trait Sessions: Send + Sync + 'static {
    /// Runs a `LoginDerive` session on `box_id` and returns the one frame it produced.
    fn derive(
        &self,
        owner_id: i64,
        box_id: i64,
        login: &LoginName,
        limit: Duration,
    ) -> impl Future<Output = Result<Vec<u8>, SessionError>> + Send;

    /// Runs a `LoginInstall` session on `box_id` and delivers `credential` to it.
    fn install(
        &self,
        owner_id: i64,
        box_id: i64,
        login: &LoginName,
        credential: &DerivedCredential,
        limit: Duration,
    ) -> impl Future<Output = Result<(), SessionError>> + Send;
}

/// Reads the expiry in milliseconds from a derived credential frame.
///
/// Inferred, not part of the design: the frame is the Claude credentials JSON with
/// `claudeAiOauth.expiresAt`. A frame that does not parse yields `None`.
#[must_use]
pub fn expires_at_ms(credential: &DerivedCredential) -> Option<i64> {
    #[derive(serde::Deserialize)]
    struct Frame {
        #[serde(rename = "claudeAiOauth")]
        oauth: Oauth,
    }
    #[derive(serde::Deserialize)]
    struct Oauth {
        #[serde(rename = "expiresAt")]
        expires_at: i64,
    }
    serde_json::from_slice::<Frame>(credential.as_bytes())
        .ok()
        .map(|frame| frame.oauth.expires_at)
        .filter(|ms| *ms > 0)
}
