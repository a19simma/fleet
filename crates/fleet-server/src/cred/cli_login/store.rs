//! The CLI sign-in store: requests, approval, redeem and the audit trail.
//!
//! Every statement binds `now` as epoch milliseconds in `$1` and converts it in SQL, so no
//! statement reads the database clock. A secret is stored as its SHA-256 only.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fleet_core::constant_time_eq;
use fleet_core::credential::Secret;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};

use super::input::{new_handle, new_poll_secret};
use super::{
    AuthCode, Challenge, CliLabel, CliLoginError, ClientKey, Handle, Limits, LoginState,
    MAX_POLL_INTERVAL_SECS, POLL_INTERVAL_SECS, PollSecret, Port, REAP_GRACE, SLOW_DOWN_STEP_SECS,
    SignInCode, Verifier,
};
use crate::cred::clock::Clock;
use crate::cred::users::{LOCK_USER, TOKEN_PREFIX, UserError, random_hex};

const START_LOCK: i64 = 0x434c_494c_4f47;
const CODE_LOCK: i64 = 0x434c_494c_434f;

const LOCK: &str = "SELECT pg_advisory_xact_lock($1)";
const COUNT_STARTS: &str = "\
SELECT count(*) FROM cli_login_audit WHERE action = 'started' AND ip = $2 \
AND created_at > to_timestamp($1::double precision / 1000.0) - $3::bigint * interval '1 second'";
const RATE_ROW_EXISTS: &str = "\
SELECT EXISTS (SELECT 1 FROM cli_login_audit WHERE action = 'refused_rate' AND ip = $2 \
AND created_at > to_timestamp($1::double precision / 1000.0) - $3::bigint * interval '1 second')";
const COUNT_PENDING: &str = "\
SELECT count(*) FROM cli_login_request \
WHERE status = 'pending' AND expires_at > to_timestamp($1::double precision / 1000.0)";
const COUNT_PENDING_IP: &str = "\
SELECT count(*) FROM cli_login_request WHERE status = 'pending' AND client_ip = $2 \
AND expires_at > to_timestamp($1::double precision / 1000.0)";
const DELETE_OLDEST_IP: &str = "\
DELETE FROM cli_login_request WHERE id = (SELECT id FROM cli_login_request \
WHERE status = 'pending' AND client_ip = $2 \
AND expires_at > to_timestamp($1::double precision / 1000.0) ORDER BY id LIMIT 1)";
const INSERT_DEVICE: &str = "\
INSERT INTO cli_login_request \
(kind, poll_hash, sign_in_code_hash, label, client_ip, created_at, expires_at) \
VALUES ('device', sha256($2::bytea), sha256($3::bytea), $4, $5, \
to_timestamp($1::double precision / 1000.0), \
to_timestamp($1::double precision / 1000.0) + $6::bigint * interval '1 second') \
ON CONFLICT (sign_in_code_hash) DO NOTHING RETURNING id";
const INSERT_LOOPBACK: &str = "\
INSERT INTO cli_login_request \
(kind, handle_hash, code_challenge, state, port, label, client_ip, created_at, expires_at) \
VALUES ('loopback', sha256($2::bytea), $3, $4, $5, $6, $7, \
to_timestamp($1::double precision / 1000.0), \
to_timestamp($1::double precision / 1000.0) + $8::bigint * interval '1 second') RETURNING id";
const AUDIT: &str = "\
INSERT INTO cli_login_audit (action, kind, ip, user_id, token_id, created_at) \
VALUES ($2, $3, $4, $5, $6, to_timestamp($1::double precision / 1000.0))";
const LOCK_POLL: &str = "\
SELECT id, status, user_id, label, \
last_polled_at IS NOT NULL AND to_timestamp($1::double precision / 1000.0) \
< last_polled_at + interval_secs * interval '1 second', interval_secs, client_ip \
FROM cli_login_request \
WHERE poll_hash = sha256($2::bytea) AND kind = 'device' \
AND expires_at > to_timestamp($1::double precision / 1000.0) FOR UPDATE";
const TOUCH_POLL: &str = "\
UPDATE cli_login_request SET last_polled_at = to_timestamp($1::double precision / 1000.0), \
interval_secs = $3 WHERE id = $2";
const LOCK_EXCHANGE: &str = "\
SELECT id, user_id, label, code_challenge, client_ip FROM cli_login_request \
WHERE auth_code_hash = sha256($2::bytea) AND kind = 'loopback' AND status = 'approved' \
AND expires_at > to_timestamp($1::double precision / 1000.0) FOR UPDATE";
const BURN: &str = "UPDATE cli_login_request SET status = 'denied' WHERE id = $1";
const REDEEM: &str = "\
UPDATE cli_login_request SET status = 'redeemed' \
WHERE id = $2 AND status = 'approved' \
AND expires_at > to_timestamp($1::double precision / 1000.0) RETURNING user_id";
const COUNT_CLI_TOKENS: &str = "\
SELECT count(*) FROM api_tokens WHERE user_id = $2 AND origin = 'cli_login' \
AND revoked_at IS NULL AND expires_at > to_timestamp($1::double precision / 1000.0)";
const COUNT_ALL_TOKENS: &str = "\
SELECT count(*) FROM api_tokens WHERE user_id = $2 AND revoked_at IS NULL \
AND (expires_at IS NULL OR expires_at > to_timestamp($1::double precision / 1000.0))";
const INSERT_CLI_TOKEN: &str = "\
INSERT INTO api_tokens (user_id, hash, label, created_at, origin, expires_at) \
VALUES ($2, sha256($3::bytea), \
concat_ws(' ', 'fleet cli', NULLIF($4::text, ''), \
to_char(to_timestamp($1::double precision / 1000.0) AT TIME ZONE 'UTC', 'YYYY-MM-DD')), \
to_timestamp($1::double precision / 1000.0), 'cli_login', \
to_timestamp($1::double precision / 1000.0) + $5::bigint * interval '1 second') RETURNING id";
const REVOKE_OWN: &str = "\
UPDATE api_tokens SET revoked_at = coalesce(revoked_at, to_timestamp($1::double precision / 1000.0)) \
WHERE id = $2 AND user_id = $3 AND origin = 'cli_login'";
const DESCRIBE: &str = "\
SELECT kind, label, client_ip, (extract(epoch FROM created_at) * 1000)::bigint \
FROM cli_login_request WHERE handle_hash = sha256($2::bytea) AND status = 'pending' \
AND expires_at > to_timestamp($1::double precision / 1000.0) \
AND (kind = 'loopback' OR claimed_by = $3)";
const LOCK_DECIDE: &str = "\
SELECT id, kind, state, port, client_ip FROM cli_login_request \
WHERE handle_hash = sha256($2::bytea) AND status = 'pending' \
AND expires_at > to_timestamp($1::double precision / 1000.0) \
AND (kind = 'loopback' OR claimed_by = $3) FOR UPDATE";
const APPROVE_DEVICE: &str =
    "UPDATE cli_login_request SET status = 'approved', user_id = $2 WHERE id = $1";
const APPROVE_LOOPBACK: &str = "\
UPDATE cli_login_request SET status = 'approved', user_id = $3, auth_code_hash = sha256($4::bytea), \
expires_at = to_timestamp($1::double precision / 1000.0) + $5::bigint * interval '1 second' \
WHERE id = $2";
const DENY: &str = "UPDATE cli_login_request SET status = 'denied', user_id = $2 WHERE id = $1";
const COUNT_FAIL_USER: &str = "\
SELECT count(*) FROM cli_login_code_failure WHERE user_id = $2 \
AND created_at > to_timestamp($1::double precision / 1000.0) - $3::bigint * interval '1 second'";
const COUNT_FAIL_ALL: &str = "\
SELECT count(*) FROM cli_login_code_failure \
WHERE created_at > to_timestamp($1::double precision / 1000.0) - $2::bigint * interval '1 second'";
const INSERT_FAIL: &str = "\
INSERT INTO cli_login_code_failure (user_id, created_at) \
VALUES ($2, to_timestamp($1::double precision / 1000.0))";
const CLAIM_CODE: &str = "\
UPDATE cli_login_request SET claimed_by = $3, handle_hash = sha256($4::bytea) \
WHERE sign_in_code_hash = sha256($2::bytea) AND kind = 'device' AND status = 'pending' \
AND expires_at > to_timestamp($1::double precision / 1000.0) \
AND (claimed_by IS NULL OR claimed_by = $3) RETURNING id, client_ip";
const REAP_REQUESTS: &str = "\
DELETE FROM cli_login_request \
WHERE expires_at < to_timestamp($1::double precision / 1000.0) - $2::bigint * interval '1 second'";
const REAP_FAILURES: &str = "\
DELETE FROM cli_login_code_failure \
WHERE created_at < to_timestamp($1::double precision / 1000.0) - $2::bigint * interval '1 second'";

type ExchangeRow = (i64, Option<i64>, String, Option<String>, String);

type DecideRow = (i64, String, Option<String>, Option<i32>, String);

type PollRow = (i64, String, Option<i64>, String, bool, i32, String);

/// A freshly minted CLI token. The plaintext is shown once and never stored.
pub struct CliToken {
    /// The `api_tokens` row id.
    pub id: i64,
    /// The bearer value for the CLI.
    pub token: Secret,
    /// Expiry in milliseconds since the Unix epoch.
    pub expires_at_ms: i64,
}

impl fmt::Debug for CliToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliToken")
            .field("id", &self.id)
            .field("token", &"[REDACTED]")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// A started loopback sign-in.
#[derive(Debug)]
pub struct LoopbackStart {
    /// The handle for the browser URL. It is a secret until the request ends.
    pub handle: Secret,
    /// Seconds until the request expires.
    pub expires_in_secs: u64,
}

/// A started device sign-in.
#[derive(Debug)]
pub struct DeviceStart {
    /// The secret the CLI polls with.
    pub poll_secret: Secret,
    /// The code the User types.
    pub sign_in_code: SignInCode,
    /// Seconds between polls.
    pub interval_secs: i32,
    /// Seconds until the request expires.
    pub expires_in_secs: u64,
}

/// The answer to one poll.
#[derive(Debug)]
pub enum PollOutcome {
    /// Not decided yet.
    Pending,
    /// The poll came early; wait this many seconds between polls from now on.
    SlowDown {
        /// The new interval in seconds.
        interval_secs: i32,
    },
    /// Approved and redeemed; the token is returned once.
    Approved(CliToken),
    /// The User denied the request.
    Denied,
    /// Unknown, expired or redeemed. One answer for all three.
    Invalid,
}

/// What the confirm page shows about a pending request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    /// True for a loopback sign-in, false for a device sign-in.
    pub loopback: bool,
    /// The CLI host label, empty when none.
    pub label: String,
    /// The client key the request came from.
    pub client_ip: String,
    /// When the request started, in milliseconds since the Unix epoch.
    pub started_at_ms: i64,
}

/// A User's decision on one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Approve the request.
    Approve,
    /// Deny the request.
    Deny,
}

/// The result of a decision.
#[derive(Debug)]
pub enum Decided {
    /// Denied. The code no longer works.
    Denied,
    /// A device request approved; the CLI collects the token by polling.
    ApprovedDevice,
    /// A loopback request approved; the page sends the browser back with this code and state.
    ApprovedLoopback {
        /// The one-shot auth code.
        auth_code: Secret,
        /// The CLI's state, echoed back.
        state: String,
        /// The CLI's loopback port.
        port: Port,
    },
}

/// The CLI sign-in store over one pool and one clock.
#[derive(Clone)]
pub struct CliLogins {
    pool: PgPool,
    clock: Arc<dyn Clock>,
    limits: Limits,
}

impl fmt::Debug for CliLogins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CliLogins(..)")
    }
}

fn secs(d: Duration) -> i64 {
    i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
}

fn digest_b64(verifier: &Verifier) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_str().as_bytes()))
}

async fn audit(
    conn: &mut PgConnection,
    now: i64,
    action: &str,
    kind: &str,
    ip: &str,
    ids: (Option<i64>, Option<i64>),
) -> Result<(), sqlx::Error> {
    sqlx::query(AUDIT)
        .bind(now)
        .bind(action)
        .bind(kind)
        .bind(ip)
        .bind(ids.0)
        .bind(ids.1)
        .execute(conn)
        .await?;
    Ok(())
}

impl CliLogins {
    /// Builds the store with the production limits.
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self::with_limits(pool, clock, Limits::default())
    }

    /// Builds the store with explicit limits, for tests that shrink them.
    pub fn with_limits(pool: PgPool, clock: Arc<dyn Clock>, limits: Limits) -> Self {
        Self {
            pool,
            clock,
            limits,
        }
    }

    async fn gate_start(
        &self,
        conn: &mut PgConnection,
        now: i64,
        kind: &str,
        key: &ClientKey,
    ) -> Result<(), CliLoginError> {
        let limits = self.limits;
        sqlx::query(LOCK)
            .bind(START_LOCK)
            .execute(&mut *conn)
            .await?;
        let starts: i64 = sqlx::query_scalar(COUNT_STARTS)
            .bind(now)
            .bind(key.as_str())
            .bind(secs(limits.start_window))
            .fetch_one(&mut *conn)
            .await?;
        if starts >= limits.starts_per_ip {
            let logged: bool = sqlx::query_scalar(RATE_ROW_EXISTS)
                .bind(now)
                .bind(key.as_str())
                .bind(secs(limits.start_window))
                .fetch_one(&mut *conn)
                .await?;
            if !logged {
                audit(conn, now, "refused_rate", kind, key.as_str(), (None, None)).await?;
            }
            return Err(CliLoginError::RateLimited);
        }
        let pending: i64 = sqlx::query_scalar(COUNT_PENDING)
            .bind(now)
            .fetch_one(&mut *conn)
            .await?;
        if pending >= limits.pending_global {
            return Err(CliLoginError::Unavailable);
        }
        let open: i64 = sqlx::query_scalar(COUNT_PENDING_IP)
            .bind(now)
            .bind(key.as_str())
            .fetch_one(&mut *conn)
            .await?;
        if open >= limits.open_per_ip {
            sqlx::query(DELETE_OLDEST_IP)
                .bind(now)
                .bind(key.as_str())
                .execute(&mut *conn)
                .await?;
        }
        Ok(())
    }

    /// Starts a loopback sign-in. The limits apply before any row is written; a refused start
    /// writes only a `refused_rate` audit row, once per window.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::RateLimited`], [`CliLoginError::Unavailable`] and
    /// [`CliLoginError::Db`].
    pub async fn start_loopback(
        &self,
        challenge: &Challenge,
        state: &LoginState,
        port: Port,
        label: &CliLabel,
        key: &ClientKey,
    ) -> Result<LoopbackStart, CliLoginError> {
        let now = self.clock.now_ms();
        let mut tx = self.pool.begin().await?;
        if let Err(refusal) = self.gate_start(&mut tx, now, "loopback", key).await {
            if matches!(refusal, CliLoginError::RateLimited) {
                tx.commit().await?;
            }
            return Err(refusal);
        }
        let handle = new_handle();
        sqlx::query_scalar::<_, i64>(INSERT_LOOPBACK)
            .bind(now)
            .bind(handle.as_bytes())
            .bind(challenge.as_str())
            .bind(state.as_str())
            .bind(i32::from(port.get()))
            .bind(label.as_str())
            .bind(key.as_str())
            .bind(secs(self.limits.request_ttl))
            .fetch_one(&mut *tx)
            .await?;
        audit(
            &mut tx,
            now,
            "started",
            "loopback",
            key.as_str(),
            (None, None),
        )
        .await?;
        tx.commit().await?;
        Ok(LoopbackStart {
            handle: Secret::new(handle),
            expires_in_secs: self.limits.request_ttl.as_secs(),
        })
    }

    /// Starts a device sign-in.
    ///
    /// # Errors
    ///
    /// The errors of [`CliLogins::start_loopback`].
    pub async fn start_device(
        &self,
        label: &CliLabel,
        key: &ClientKey,
    ) -> Result<DeviceStart, CliLoginError> {
        let now = self.clock.now_ms();
        let mut tx = self.pool.begin().await?;
        if let Err(refusal) = self.gate_start(&mut tx, now, "device", key).await {
            if matches!(refusal, CliLoginError::RateLimited) {
                tx.commit().await?;
            }
            return Err(refusal);
        }
        let poll = new_poll_secret();
        let mut inserted = false;
        let mut code = SignInCode::generate();
        for _ in 0..8 {
            let row: Option<(i64,)> = sqlx::query_as(INSERT_DEVICE)
                .bind(now)
                .bind(poll.as_bytes())
                .bind(code.as_str().as_bytes())
                .bind(label.as_str())
                .bind(key.as_str())
                .bind(secs(self.limits.request_ttl))
                .fetch_optional(&mut *tx)
                .await?;
            if row.is_some() {
                inserted = true;
                break;
            }
            code = SignInCode::generate();
        }
        if !inserted {
            return Err(CliLoginError::Unavailable);
        }
        audit(
            &mut tx,
            now,
            "started",
            "device",
            key.as_str(),
            (None, None),
        )
        .await?;
        tx.commit().await?;
        Ok(DeviceStart {
            poll_secret: Secret::new(poll),
            sign_in_code: code,
            interval_secs: POLL_INTERVAL_SECS,
            expires_in_secs: self.limits.request_ttl.as_secs(),
        })
    }

    async fn mint(
        &self,
        tx: &mut PgConnection,
        now: i64,
        request: i64,
        kind: &str,
        label: &str,
        ip: &str,
    ) -> Result<CliToken, CliLoginError> {
        let user_id: i64 = sqlx::query_scalar(REDEEM)
            .bind(now)
            .bind(request)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(CliLoginError::Invalid)?;
        sqlx::query(LOCK_USER)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(CliLoginError::Invalid)?;
        let cli: i64 = sqlx::query_scalar(COUNT_CLI_TOKENS)
            .bind(now)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        let all: i64 = sqlx::query_scalar(COUNT_ALL_TOKENS)
            .bind(now)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        if cli >= self.limits.cli_tokens_per_user || all >= self.limits.api_tokens_per_user {
            return Err(CliLoginError::TooManyTokens);
        }
        let token = Secret::new(format!("{TOKEN_PREFIX}{}", random_hex()));
        let id: i64 = sqlx::query_scalar(INSERT_CLI_TOKEN)
            .bind(now)
            .bind(user_id)
            .bind(token.expose())
            .bind(label)
            .bind(secs(self.limits.token_lifetime))
            .fetch_one(&mut *tx)
            .await?;
        audit(tx, now, "redeemed", kind, ip, (Some(user_id), Some(id))).await?;
        let lifetime_ms = i64::try_from(self.limits.token_lifetime.as_millis()).unwrap_or(i64::MAX);
        Ok(CliToken {
            id,
            token,
            expires_at_ms: now.saturating_add(lifetime_ms),
        })
    }

    async fn audit_cap(&self, now: i64, kind: &str, ip: &str) -> Result<(), CliLoginError> {
        let mut conn = self.pool.acquire().await?;
        audit(&mut conn, now, "refused_cap", kind, ip, (None, None)).await?;
        Ok(())
    }

    /// Answers one poll of a device sign-in. An approved request is redeemed in the same
    /// transaction that answers, so the token is returned to exactly one poll.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::TooManyTokens`] at the token cap (the request stays approved until it
    /// expires) and [`CliLoginError::Db`].
    pub async fn poll(&self, secret: &PollSecret) -> Result<PollOutcome, CliLoginError> {
        let now = self.clock.now_ms();
        let mut tx = self.pool.begin().await?;
        let row: Option<PollRow> = sqlx::query_as(LOCK_POLL)
            .bind(now)
            .bind(secret.as_str().as_bytes())
            .fetch_optional(&mut *tx)
            .await?;
        let Some((id, status, _user, label, too_soon, interval, ip)) = row else {
            return Ok(PollOutcome::Invalid);
        };
        if status == "redeemed" {
            return Ok(PollOutcome::Invalid);
        }
        if too_soon {
            let slower = interval
                .saturating_add(SLOW_DOWN_STEP_SECS)
                .min(MAX_POLL_INTERVAL_SECS);
            sqlx::query(TOUCH_POLL)
                .bind(now)
                .bind(id)
                .bind(slower)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(PollOutcome::SlowDown {
                interval_secs: slower,
            });
        }
        sqlx::query(TOUCH_POLL)
            .bind(now)
            .bind(id)
            .bind(interval)
            .execute(&mut *tx)
            .await?;
        match status.as_str() {
            "denied" => {
                tx.commit().await?;
                Ok(PollOutcome::Denied)
            }
            "approved" => match self.mint(&mut tx, now, id, "device", &label, &ip).await {
                Ok(token) => {
                    tx.commit().await?;
                    Ok(PollOutcome::Approved(token))
                }
                Err(CliLoginError::TooManyTokens) => {
                    drop(tx);
                    self.audit_cap(now, "device", &ip).await?;
                    Err(CliLoginError::TooManyTokens)
                }
                Err(other) => Err(other),
            },
            _ => {
                tx.commit().await?;
                Ok(PollOutcome::Pending)
            }
        }
    }

    /// Exchanges the one-shot auth code and the PKCE verifier of a loopback sign-in for the
    /// token. A wrong verifier burns the request and writes a `bad_verifier` audit row.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Invalid`] for an unknown, expired, used or mismatched request,
    /// [`CliLoginError::TooManyTokens`] at the token cap and [`CliLoginError::Db`].
    pub async fn exchange(
        &self,
        code: &AuthCode,
        verifier: &Verifier,
    ) -> Result<CliToken, CliLoginError> {
        let now = self.clock.now_ms();
        let mut tx = self.pool.begin().await?;
        let row: Option<ExchangeRow> = sqlx::query_as(LOCK_EXCHANGE)
            .bind(now)
            .bind(code.as_str().as_bytes())
            .fetch_optional(&mut *tx)
            .await?;
        let Some((id, user_id, label, challenge, ip)) = row else {
            return Err(CliLoginError::Invalid);
        };
        let expected = digest_b64(verifier);
        let stored = challenge.unwrap_or_default();
        if !constant_time_eq(expected.as_bytes(), stored.as_bytes()) {
            sqlx::query(BURN).bind(id).execute(&mut *tx).await?;
            audit(
                &mut tx,
                now,
                "bad_verifier",
                "loopback",
                &ip,
                (user_id, None),
            )
            .await?;
            tx.commit().await?;
            return Err(CliLoginError::Invalid);
        }
        match self.mint(&mut tx, now, id, "loopback", &label, &ip).await {
            Ok(token) => {
                tx.commit().await?;
                Ok(token)
            }
            Err(CliLoginError::TooManyTokens) => {
                drop(tx);
                self.audit_cap(now, "loopback", &ip).await?;
                Err(CliLoginError::TooManyTokens)
            }
            Err(other) => Err(other),
        }
    }

    /// The store's clock reading in milliseconds since the Unix epoch.
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// Claims a device request by the sign-in code a signed-in User typed and returns the handle
    /// for the confirm page. A wrong code counts against the user and the server; the limits
    /// are checked before the lookup, so a locked-out user learns nothing about any code.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::TooManyAttempts`] over a limit, [`CliLoginError::Invalid`] for a code
    /// that is unknown, expired, used or claimed by another user, and [`CliLoginError::Db`].
    pub async fn claim_code(
        &self,
        user_id: i64,
        code: &SignInCode,
    ) -> Result<Secret, CliLoginError> {
        let now = self.clock.now_ms();
        let limits = self.limits;
        let mut tx = self.pool.begin().await?;
        sqlx::query(LOCK).bind(CODE_LOCK).execute(&mut *tx).await?;
        let by_user: i64 = sqlx::query_scalar(COUNT_FAIL_USER)
            .bind(now)
            .bind(user_id)
            .bind(secs(limits.code_failure_window))
            .fetch_one(&mut *tx)
            .await?;
        let all: i64 = sqlx::query_scalar(COUNT_FAIL_ALL)
            .bind(now)
            .bind(secs(limits.code_failure_window))
            .fetch_one(&mut *tx)
            .await?;
        if by_user >= limits.code_failures_per_user || all >= limits.code_failures_global {
            return Err(CliLoginError::TooManyAttempts);
        }
        let handle = new_handle();
        let claimed: Option<(i64, String)> = sqlx::query_as(CLAIM_CODE)
            .bind(now)
            .bind(code.as_str().as_bytes())
            .bind(user_id)
            .bind(handle.as_bytes())
            .fetch_optional(&mut *tx)
            .await?;
        if claimed.is_none() {
            sqlx::query(INSERT_FAIL)
                .bind(now)
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Err(CliLoginError::Invalid);
        }
        tx.commit().await?;
        Ok(Secret::new(handle))
    }

    /// Describes a pending request for the confirm page, or `None` when the handle is unknown,
    /// ended, or a device request claimed by another user.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Db`].
    pub async fn describe(
        &self,
        user_id: i64,
        handle: &Handle,
    ) -> Result<Option<Description>, CliLoginError> {
        let row: Option<(String, String, String, i64)> = sqlx::query_as(DESCRIBE)
            .bind(self.clock.now_ms())
            .bind(handle.as_str().as_bytes())
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(
            row.map(|(kind, label, client_ip, started_at_ms)| Description {
                loopback: kind == "loopback",
                label,
                client_ip,
                started_at_ms,
            }),
        )
    }

    /// Records a User's decision on a pending request. The request row is locked, so two
    /// decisions cannot both win.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Invalid`] when the handle is unknown, ended or not the caller's, and
    /// [`CliLoginError::Db`].
    pub async fn decide(
        &self,
        user_id: i64,
        handle: &Handle,
        decision: Decision,
    ) -> Result<Decided, CliLoginError> {
        let now = self.clock.now_ms();
        let mut tx = self.pool.begin().await?;
        let row: Option<DecideRow> = sqlx::query_as(LOCK_DECIDE)
            .bind(now)
            .bind(handle.as_str().as_bytes())
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some((id, kind, state, port, ip)) = row else {
            return Err(CliLoginError::Invalid);
        };
        let ids = (Some(user_id), None);
        let outcome = match (decision, kind.as_str()) {
            (Decision::Deny, _) => {
                sqlx::query(DENY)
                    .bind(id)
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await?;
                audit(&mut tx, now, "denied", &kind, &ip, ids).await?;
                Decided::Denied
            }
            (Decision::Approve, "loopback") => {
                let code = new_handle();
                sqlx::query(APPROVE_LOOPBACK)
                    .bind(now)
                    .bind(id)
                    .bind(user_id)
                    .bind(code.as_bytes())
                    .bind(secs(self.limits.auth_code_ttl))
                    .execute(&mut *tx)
                    .await?;
                audit(&mut tx, now, "approved", &kind, &ip, ids).await?;
                let port = port
                    .and_then(|p| u32::try_from(p).ok())
                    .and_then(|p| Port::new(p).ok())
                    .ok_or(CliLoginError::Invalid)?;
                Decided::ApprovedLoopback {
                    auth_code: Secret::new(code),
                    state: state.unwrap_or_default(),
                    port,
                }
            }
            (Decision::Approve, _) => {
                sqlx::query(APPROVE_DEVICE)
                    .bind(id)
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await?;
                audit(&mut tx, now, "approved", &kind, &ip, ids).await?;
                Decided::ApprovedDevice
            }
        };
        tx.commit().await?;
        Ok(outcome)
    }

    /// Revokes the caller's own CLI token. A web token, another user's token and an unknown id
    /// are all `NotFound`.
    ///
    /// # Errors
    ///
    /// [`UserError::NotFound`] and [`UserError::Db`].
    pub async fn revoke_own(&self, user_id: i64, token_id: i64) -> Result<(), UserError> {
        let done = sqlx::query(REVOKE_OWN)
            .bind(self.clock.now_ms())
            .bind(token_id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 0 {
            return Err(UserError::NotFound);
        }
        Ok(())
    }

    /// Deletes requests that ended more than [`REAP_GRACE`] ago and wrong-code rows older than
    /// the window. Returns the number of rows deleted. Audit rows stay.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Db`].
    pub async fn reap(&self) -> Result<u64, CliLoginError> {
        let now = self.clock.now_ms();
        let requests = sqlx::query(REAP_REQUESTS)
            .bind(now)
            .bind(secs(REAP_GRACE))
            .execute(&self.pool)
            .await?
            .rows_affected();
        let failures = sqlx::query(REAP_FAILURES)
            .bind(now)
            .bind(secs(self.limits.code_failure_window))
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(requests.saturating_add(failures))
    }
}
