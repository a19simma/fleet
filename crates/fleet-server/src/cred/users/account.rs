//! The account-scoped reads and writes behind `FleetSession` and `FleetAccount` (ADR-0072):
//! browser sessions, API token listing and passkeys. Every query binds the caller's user id.

use std::fmt;

use fleet_core::credential::Secret;

use super::{LOCK_USER, UserError, Users, random_hex};
use crate::web::SESSION_IDLE_SECS;

/// Most characters an API token label may hold.
pub const MAX_API_TOKEN_LABEL_CHARS: usize = 64;

/// An API token label: at most [`MAX_API_TOKEN_LABEL_CHARS`] characters, no control characters,
/// surrounding whitespace trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiTokenLabel(String);

impl ApiTokenLabel {
    /// Trims and validates a label.
    ///
    /// # Errors
    ///
    /// Returns [`UserError::InvalidLabel`] for a label that is too long or holds a control
    /// character.
    pub fn new(raw: &str) -> Result<Self, UserError> {
        let label = raw.trim();
        if label.chars().count() > MAX_API_TOKEN_LABEL_CHARS || label.chars().any(char::is_control)
        {
            return Err(UserError::InvalidLabel);
        }
        Ok(Self(label.to_owned()))
    }

    /// The label text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How long a code made for a new device stays valid, in minutes.
pub const NEW_DEVICE_CODE_TTL_MINUTES: i32 = 10;

/// How long a session's `last_seen` stays unwritten after a use, in seconds. A use within this
/// window leaves the row alone, so a burst of requests writes it once.
pub const SESSION_TOUCH_SECS: i64 = 60;

const LOCK_SESSION: &str = "\
SELECT s.user_id, u.username, u.is_admin, s.csrf, \
s.last_seen <= now() - ($3::bigint * interval '1 second') \
FROM web_sessions s JOIN users u ON u.id = s.user_id \
WHERE s.id_hash = sha256($1::bytea) AND s.expires_at > now() \
AND s.last_seen > now() - ($2::bigint * interval '1 second') FOR UPDATE OF s";
const TOUCH_SESSION: &str =
    "UPDATE web_sessions SET last_seen = now() WHERE id_hash = sha256($1::bytea)";
const DELETE_SESSION: &str = "DELETE FROM web_sessions WHERE id_hash = sha256($1::bytea)";
type TokenListRow = (
    i64,
    String,
    Option<String>,
    bool,
    String,
    Option<String>,
    bool,
);

const LIST_TOKENS: &str = "\
SELECT id, label, \
to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"'), \
revoked_at IS NOT NULL, origin, \
to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"'), \
expires_at IS NOT NULL AND expires_at <= to_timestamp($2::double precision / 1000.0) \
FROM api_tokens WHERE user_id = $1 ORDER BY id DESC";
const LIST_KEYS: &str = "\
SELECT id, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"'), \
to_char(last_used_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"') \
FROM passkeys WHERE user_id = $1 ORDER BY id";
const COUNT_KEYS: &str = "SELECT count(*) FROM passkeys WHERE user_id = $1";
const OWNS_KEY: &str = "SELECT 1 FROM passkeys WHERE id = $1 AND user_id = $2";
const DELETE_KEY: &str = "DELETE FROM passkeys WHERE id = $1 AND user_id = $2";
const LIVE_SESSION: &str = "\
SELECT 1 FROM web_sessions WHERE id_hash = sha256($1::bytea) AND user_id = $2 \
AND expires_at > now() AND last_seen > now() - ($3::bigint * interval '1 second')";
const DELETE_OPEN_CODES: &str = "DELETE FROM setup_codes WHERE user_id = $1 AND used_at IS NULL";
const INSERT_CODE: &str = "\
INSERT INTO setup_codes (user_id, hash, expires_at) \
VALUES ($1, sha256($2::bytea), now() + make_interval(mins => $3))";

/// The user behind a live browser session, read with the user's admin flag in one query.
pub struct SessionOwner {
    /// Owner of the session.
    pub user_id: i64,
    /// Their username.
    pub username: String,
    /// The user's `users.is_admin` flag at the time of the lookup.
    pub is_admin: bool,
    /// The CSRF token a state-changing request must present.
    pub csrf: Secret,
}

impl fmt::Debug for SessionOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionOwner")
            .field("user_id", &self.user_id)
            .field("username", &self.username)
            .field("is_admin", &self.is_admin)
            .field("csrf", &"<redacted>")
            .finish()
    }
}

/// One API token as listed on the account page. The value itself is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiTokenRow {
    /// Row id, used to revoke.
    pub id: i64,
    /// The label the user gave it.
    pub label: String,
    /// When it was created, in UTC.
    pub created_at: String,
    /// Whether it was revoked.
    pub revoked: bool,
    /// `web` or `cli_login`.
    pub origin: String,
    /// When it expires, in UTC; `None` for a token that never expires.
    pub expires_at: Option<String>,
    /// Whether the expiry has passed.
    pub expired: bool,
}

/// One passkey as listed on the account page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyRow {
    /// Row id, used to delete.
    pub id: i64,
    /// When it was created, in UTC.
    pub created: String,
    /// When it last signed in, in UTC, or `None` when it never has.
    pub last_used: Option<String>,
}

impl Users {
    /// Resolves a session cookie value to its user and admin flag, runs `check` on it and, when
    /// the check passes, moves the idle window, all in one transaction that holds the session
    /// row locked.
    ///
    /// Answers `None` when the session is unknown, ended, past its absolute expiry or idle for
    /// [`SESSION_IDLE_SECS`] or longer. A logout racing the lookup either ends the session first
    /// and the lookup answers `None`, or waits until the lookup committed. A refused check
    /// answers `Some(Err(..))` and leaves the row alone. The idle window moves to now only when
    /// it was last moved [`SESSION_TOUCH_SECS`] or more ago.
    ///
    /// # Errors
    ///
    /// Returns [`UserError::Db`] for a database failure.
    pub async fn resolve_session<E>(
        &self,
        cookie: &[u8],
        check: impl FnOnce(&SessionOwner) -> Result<(), E>,
    ) -> Result<Option<Result<SessionOwner, E>>, UserError> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(i64, String, bool, String, bool)> = sqlx::query_as(LOCK_SESSION)
            .bind(cookie)
            .bind(SESSION_IDLE_SECS)
            .bind(SESSION_TOUCH_SECS)
            .fetch_optional(&mut *tx)
            .await?;
        let Some((user_id, username, is_admin, csrf, stale)) = row else {
            return Ok(None);
        };
        let owner = SessionOwner {
            user_id,
            username,
            is_admin,
            csrf: Secret::new(csrf),
        };
        if let Err(refusal) = check(&owner) {
            return Ok(Some(Err(refusal)));
        }
        if stale {
            sqlx::query(TOUCH_SESSION)
                .bind(cookie)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Some(Ok(owner)))
    }

    /// Deletes the session behind a cookie value. An unknown value is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`UserError::Db`] for a database failure.
    pub async fn end_session(&self, cookie: &[u8]) -> Result<(), UserError> {
        sqlx::query(DELETE_SESSION)
            .bind(cookie)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Lists the user's API tokens, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`UserError::Db`] for a database failure.
    pub async fn list_api_tokens(&self, user_id: i64) -> Result<Vec<ApiTokenRow>, UserError> {
        let rows: Vec<TokenListRow> = sqlx::query_as(LIST_TOKENS)
            .bind(user_id)
            .bind(self.clock.now_ms())
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, label, created, revoked, origin, expires_at, expired)| ApiTokenRow {
                    id,
                    label,
                    created_at: created.unwrap_or_default(),
                    revoked,
                    origin,
                    expires_at,
                    expired,
                },
            )
            .collect())
    }

    /// Lists the user's passkeys in creation order.
    ///
    /// # Errors
    ///
    /// Returns [`UserError::Db`] for a database failure.
    pub async fn list_passkeys(&self, user_id: i64) -> Result<Vec<PasskeyRow>, UserError> {
        let rows: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(LIST_KEYS)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(id, created, last_used)| PasskeyRow {
                id,
                created: created.unwrap_or_default(),
                last_used,
            })
            .collect())
    }

    /// Deletes one of the user's passkeys, never the last one.
    ///
    /// The user row is locked first, so two concurrent deletes cannot leave the user with
    /// none.
    ///
    /// # Errors
    ///
    /// Returns [`UserError::NoSuchUser`] for an unknown user, [`UserError::PasskeyNotFound`]
    /// for an unknown id or another user's passkey,
    /// [`UserError::LastPasskey`] for the user's only passkey and [`UserError::Db`].
    pub async fn delete_passkey(&self, user_id: i64, passkey_id: i64) -> Result<(), UserError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(LOCK_USER)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(UserError::NoSuchUser)?;
        sqlx::query(OWNS_KEY)
            .bind(passkey_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(UserError::PasskeyNotFound)?;
        let held: i64 = sqlx::query_scalar(COUNT_KEYS)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        if held <= 1 {
            return Err(UserError::LastPasskey);
        }
        sqlx::query(DELETE_KEY)
            .bind(passkey_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Issues a single-use code for registering a passkey on a new device. It expires after
    /// [`NEW_DEVICE_CODE_TTL_MINUTES`] and replaces the user's other open codes. `cookie`
    /// must still name a live session of `user_id` under the user lock.
    ///
    /// # Errors
    ///
    /// Returns [`UserError::NotFound`] for a missing user or an ended session and
    /// [`UserError::Db`].
    pub async fn new_device_code(&self, user_id: i64, cookie: &[u8]) -> Result<Secret, UserError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(LOCK_USER)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(UserError::NotFound)?;
        sqlx::query(LIVE_SESSION)
            .bind(cookie)
            .bind(user_id)
            .bind(SESSION_IDLE_SECS)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(UserError::NotFound)?;
        sqlx::query(DELETE_OPEN_CODES)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        let code = Secret::new(random_hex());
        sqlx::query(INSERT_CODE)
            .bind(user_id)
            .bind(code.expose())
            .bind(NEW_DEVICE_CODE_TTL_MINUTES)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(code)
    }
}
