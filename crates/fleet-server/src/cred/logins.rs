//! The Claude login registry (ADR-0094): one resident `claude_login` credential row per login.
//!
//! A row holds the login name (the `label` column), its state and the times fleetd reported. It
//! holds no ciphertext, no key id and no file bytes, and nothing in this crate opens a Claude
//! credentials file. [`Logins::report`] takes the user id and box name of a per-Box token. It
//! locks the token's user row `FOR UPDATE`, which re-reads the actor and serialises the cap check,
//! then re-reads the box under `FOR SHARE` and refuses a box the user does not own. A Managed
//! Box (`sbx-`) or an enrolled Own Box (`own-`) qualifies, and the reporting box name is stored
//! in `login_box`, which pins a Login Job to an Own Box (ADR-0095).

use fleet_core::{LoginName, MAX_LOGINS_PER_USER};
use sqlx::{PgPool, Postgres, Transaction};

const LOCK_USER: &str = "SELECT id FROM users WHERE id = $1 FOR UPDATE";

const OWNED_BOX: &str = "\
SELECT id FROM managed_box WHERE name = $1 AND owner_user_id = $2 \
AND state NOT IN ('gone', 'failed_start', 'lost') FOR SHARE";

const OWNED_OWN_BOX: &str = "\
SELECT id FROM own_box WHERE name = $1 AND owner_user_id = $2 AND state = 'enrolled' FOR SHARE";

const EXISTING: &str = "\
SELECT id, tombstoned_at IS NOT NULL FROM credentials \
WHERE user_id = $1 AND kind = 'claude_login' AND host = 'claude' AND label = $2 FOR UPDATE";

const COUNT: &str = "\
SELECT count(*) FROM credentials \
WHERE user_id = $1 AND kind = 'claude_login' AND tombstoned_at IS NULL";

const LIST: &str = "\
SELECT label, login_state, (EXTRACT(EPOCH FROM created_at) * 1000)::bigint, \
(EXTRACT(EPOCH FROM login_checked_at) * 1000)::bigint, \
(EXTRACT(EPOCH FROM expires_at) * 1000)::bigint \
FROM credentials WHERE user_id = $1 AND kind = 'claude_login' AND tombstoned_at IS NULL ORDER BY id";

const INSERT: &str = "\
INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint, host, label, \
login_state, login_checked_at, expires_at, login_box) \
VALUES ($1, 'claude_login', 'resident', NULL, NULL, '', 'claude', $2, $3, \
CASE WHEN $3 = 'pending' THEN NULL ELSE now() END, to_timestamp($4::bigint / 1000.0), $5) \
RETURNING label, login_state, (EXTRACT(EPOCH FROM created_at) * 1000)::bigint, \
(EXTRACT(EPOCH FROM login_checked_at) * 1000)::bigint, \
(EXTRACT(EPOCH FROM expires_at) * 1000)::bigint";

const UPDATE: &str = "\
UPDATE credentials SET login_state = $2, login_checked_at = now(), \
expires_at = to_timestamp($3::bigint / 1000.0), login_box = $4 \
WHERE id = $1 AND (login_box IS NULL OR login_box = $4 \
OR (login_box NOT LIKE 'own-%' AND $4 NOT LIKE 'own-%') \
OR (login_box LIKE 'own-%' AND NOT EXISTS (SELECT 1 FROM own_box \
WHERE name = login_box AND state = 'enrolled'))) \
RETURNING label, login_state, (EXTRACT(EPOCH FROM created_at) * 1000)::bigint, \
(EXTRACT(EPOCH FROM login_checked_at) * 1000)::bigint, \
(EXTRACT(EPOCH FROM expires_at) * 1000)::bigint";

const DEFAULT_LOGIN: &str = "\
SELECT c.label FROM credentials c \
LEFT JOIN LATERAL (SELECT count(*) FILTER (WHERE j.state IN ('QUEUED', 'RUNNING')) AS active, \
max(j.created_at) AS last_used FROM jobs j \
WHERE j.user_id = c.user_id AND j.claude_login = c.label) u ON true \
WHERE c.user_id = $1 AND c.kind = 'claude_login' AND c.host = 'claude' \
AND c.tombstoned_at IS NULL AND c.login_state = 'ready' \
AND (c.expires_at IS NULL OR c.expires_at > now()) \
ORDER BY u.active, u.last_used NULLS FIRST, c.id LIMIT 1";

type Fields = (String, String, i64, Option<i64>, Option<i64>);

/// Latest `expires_at_ms` a report may carry: the end of year 9999.
pub const MAX_EXPIRES_MS: u64 = 253_402_300_799_000;

/// The state of a login, as `claude auth status` reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginStateKind {
    /// Named, no successful status check yet.
    Pending,
    /// The status check passed.
    Ready,
    /// The status check failed: the User signs in again.
    AuthFailed,
}

impl LoginStateKind {
    /// The value stored in `credentials.login_state`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::AuthFailed => "auth_failed",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "pending" => Some(Self::Pending),
            "ready" => Some(Self::Ready),
            "auth_failed" => Some(Self::AuthFailed),
            _ => None,
        }
    }
}

/// A login as stored: name, state and times, in milliseconds since the epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginRow {
    /// The login name.
    pub name: String,
    /// The state.
    pub state: LoginStateKind,
    /// When the row was created.
    pub created_at_ms: u64,
    /// When fleetd last reported a state other than pending.
    pub last_checked_at_ms: Option<u64>,
    /// `loginExpiresAt` as fleetd reported it.
    pub expires_at_ms: Option<u64>,
}

/// Why a report or a list failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoginError {
    /// The user does not own a live Managed Box or an enrolled Own Box of this name.
    NotOwner,
    /// The user already holds [`MAX_LOGINS_PER_USER`] logins.
    CapReached,
    /// A pending report named a login that exists, or another box already holds the login.
    NameTaken,
    /// The store failed.
    Storage,
}

/// The login registry over the server's pool.
#[derive(Debug, Clone)]
pub struct Logins {
    pool: PgPool,
}

fn row_of(fields: Fields) -> Result<LoginRow, LoginError> {
    let (name, state, created, checked, expires) = fields;
    let ms = |value: i64| u64::try_from(value).map_err(|_| LoginError::Storage);
    Ok(LoginRow {
        name,
        state: LoginStateKind::parse(&state).ok_or(LoginError::Storage)?,
        created_at_ms: ms(created)?,
        last_checked_at_ms: checked.map(ms).transpose()?,
        expires_at_ms: expires.map(ms).transpose()?,
    })
}

fn storage(_: sqlx::Error) -> LoginError {
    LoginError::Storage
}

impl Logins {
    /// Builds the registry over `pool`.
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Records a login status reported by the box `box_name` for `user_id`.
    ///
    /// A report for an existing name updates state, check time and expiry. A pending report for
    /// an existing name is refused. A report for a new name creates the row when the user holds
    /// fewer than [`MAX_LOGINS_PER_USER`] logins.
    ///
    /// # Errors
    ///
    /// Returns [`LoginError::NotOwner`] when `box_name` is neither a live Managed Box nor an
    /// enrolled Own Box of `user_id`,
    /// [`LoginError::CapReached`], [`LoginError::NameTaken`] and [`LoginError::Storage`].
    pub async fn report(
        &self,
        user_id: i64,
        box_name: &str,
        name: &LoginName,
        state: LoginStateKind,
        expires_at_ms: Option<u64>,
    ) -> Result<LoginRow, LoginError> {
        let expires = expires_at_ms
            .map(i64::try_from)
            .transpose()
            .map_err(|_| LoginError::Storage)?;
        let mut tx = self.pool.begin().await.map_err(storage)?;
        sqlx::query_scalar::<_, i64>(LOCK_USER)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(storage)?
            .ok_or(LoginError::NotOwner)?;
        let managed = sqlx::query_scalar::<_, i64>(OWNED_BOX)
            .bind(box_name)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(storage)?;
        if managed.is_none() {
            sqlx::query_scalar::<_, i64>(OWNED_OWN_BOX)
                .bind(box_name)
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(storage)?
                .ok_or(LoginError::NotOwner)?;
        }
        let fields = write(&mut tx, user_id, box_name, name, state, expires).await?;
        tx.commit().await.map_err(storage)?;
        row_of(fields)
    }

    /// The login a Job of `user_id` takes when it names none (ADR-0100), or `None`.
    ///
    /// Ready means the state is `ready` and the reported expiry is unset or in the future.
    /// Least used means the fewest `QUEUED` and `RUNNING` Jobs on the login, then the oldest
    /// latest Job creation (a login never used first), then the oldest login row.
    ///
    /// # Errors
    ///
    /// Returns [`LoginError::Storage`] when the read fails.
    pub async fn default_login(&self, user_id: i64) -> Result<Option<String>, LoginError> {
        sqlx::query_scalar(DEFAULT_LOGIN)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(storage)
    }

    /// Lists the logins of `user_id`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`LoginError::Storage`] when the read fails.
    pub async fn list(&self, user_id: i64) -> Result<Vec<LoginRow>, LoginError> {
        sqlx::query_as::<_, Fields>(LIST)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?
            .into_iter()
            .map(row_of)
            .collect()
    }
}

async fn write(
    tx: &mut Transaction<'_, Postgres>,
    user_id: i64,
    box_name: &str,
    name: &LoginName,
    state: LoginStateKind,
    expires: Option<i64>,
) -> Result<Fields, LoginError> {
    let existing: Option<(i64, bool)> = sqlx::query_as(EXISTING)
        .bind(user_id)
        .bind(name.as_str())
        .fetch_optional(&mut **tx)
        .await
        .map_err(storage)?;
    match existing {
        Some((_, true)) => Err(LoginError::NameTaken),
        Some(_) if state == LoginStateKind::Pending => Err(LoginError::NameTaken),
        Some((id, false)) => sqlx::query_as(UPDATE)
            .bind(id)
            .bind(state.as_str())
            .bind(expires)
            .bind(box_name)
            .fetch_optional(&mut **tx)
            .await
            .map_err(storage)?
            .ok_or(LoginError::NameTaken),
        None => {
            let held: i64 = sqlx::query_scalar(COUNT)
                .bind(user_id)
                .fetch_one(&mut **tx)
                .await
                .map_err(storage)?;
            if usize::try_from(held).map_err(|_| LoginError::Storage)? >= MAX_LOGINS_PER_USER {
                return Err(LoginError::CapReached);
            }
            sqlx::query_as(INSERT)
                .bind(user_id)
                .bind(name.as_str())
                .bind(state.as_str())
                .bind(expires)
                .bind(box_name)
                .fetch_one(&mut **tx)
                .await
                .map_err(storage)
        }
    }
}
