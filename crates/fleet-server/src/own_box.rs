//! Own Box state (ADR-0105, ADR-0106): the `own_box` table, the one-time enrolment code and the
//! rotating box token of a fleetd on the owner's hardware.
//!
//! [`OwnBoxes::add`] allocates `own-<id>` and a 128-bit code, stored as a SHA-256 hash.
//! [`OwnBoxes::exchange`] trades the code for the first token. [`OwnBoxes::renew`] trades the
//! current token for a new one and revokes the old one; a revoked token presented again revokes
//! the whole box. Every refusal of the two anonymous paths is one [`OwnBoxError::Refused`], so
//! a caller cannot tell an unknown, used, expired or revoked credential apart, and no client
//! value reaches a message.

use std::fmt;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use chacha20poly1305::aead::OsRng;
use chacha20poly1305::aead::rand_core::RngCore;
use fleet_core::credential::Secret;
use fleet_core::text::is_hostile;
use fleet_core::{BOX_TOKEN_PREFIX, BoxName};
use sqlx::{PgPool, Postgres, Transaction};

use crate::cred::limiter::Limiter;
use crate::cred::users::random_hex;

/// Own Boxes one user may hold, pending and enrolled together. They never count toward the
/// `fleet-boxes` slots (ADR-0088).
pub const MAX_OWN_BOXES_PER_USER: i64 = 5;

/// Unused, unexpired enrolment codes one user may hold.
pub const MAX_PENDING_PER_USER: i64 = 5;

/// Longest own box label in characters.
pub const MAX_LABEL_CHARS: usize = 64;

/// Minutes an enrolment code stays valid.
pub const CODE_TTL_MINUTES: i32 = 15;

/// Hours a box token stays valid: 7 days.
pub const TOKEN_TTL_HOURS: i32 = 168;

/// Hex characters of an enrolment code: 128 bits.
pub const CODE_HEX_CHARS: usize = 32;

/// Fixed refusal for an unknown, used, expired or revoked code or token.
pub const ERR_OWN_BOX_REFUSED: &str = "own box enrolment refused";

/// Fixed refusal when a per-client limit is hit.
pub const ERR_OWN_BOX_RATE: &str = "too many own box enrolment attempts";

/// Fixed refusal at [`MAX_PENDING_PER_USER`].
pub const ERR_TOO_MANY_PENDING: &str = "too many pending own boxes";

/// Fixed refusal at [`MAX_OWN_BOXES_PER_USER`].
pub const ERR_TOO_MANY_OWN_BOXES: &str = "own box limit reached";

/// Fixed text when the owner has no such own box.
pub const ERR_OWN_BOX_NOT_FOUND: &str = "own box not found";

const LOCK_USER: &str = "SELECT id FROM users WHERE id = $1 FOR UPDATE";
const DROP_EXPIRED_PENDING: &str = "\
DELETE FROM own_box WHERE owner_user_id = $1 AND state = 'pending' AND code_expires_at <= now()";
const COUNT_PENDING: &str =
    "SELECT count(*) FROM own_box WHERE owner_user_id = $1 AND state = 'pending'";
const COUNT_LIVE: &str =
    "SELECT count(*) FROM own_box WHERE owner_user_id = $1 AND state IN ('pending', 'enrolled')";
const INSERT_BOX: &str = "\
INSERT INTO own_box (owner_user_id, label, code_hash, code_expires_at) \
VALUES ($1, $2, sha256($3::bytea), now() + make_interval(mins => $4)) \
RETURNING name, extract(epoch FROM code_expires_at)::bigint";
const REDEEM_CODE: &str = "\
UPDATE own_box SET state = 'enrolled', code_hash = NULL, code_expires_at = NULL, \
enrolled_at = now() \
WHERE code_hash = sha256($1::bytea) AND state = 'pending' AND code_expires_at > now() \
RETURNING owner_user_id, name";
const FIND_TOKEN: &str = "\
SELECT id, user_id, box_name, revoked_at IS NOT NULL, revoked_at < expires_at, expires_at <= now() \
FROM box_tokens WHERE hash = sha256($1::bytea) AND box_name LIKE 'own-%' FOR UPDATE";
const FIND_TOKEN_BOX: &str = "\
SELECT box_name FROM box_tokens WHERE hash = sha256($1::bytea) AND box_name LIKE 'own-%'";
const LOCK_BOX: &str = "SELECT id, owner_user_id, state FROM own_box WHERE name = $1 FOR UPDATE";
const REVOKE_BOX_TOKENS: &str = "\
UPDATE box_tokens SET revoked_at = now() \
WHERE box_name = $1 AND revoked_at IS NULL RETURNING id, user_id";
const INSERT_TOKEN: &str = "\
INSERT INTO box_tokens (user_id, box_name, hash, label, expires_at, system_issued) \
VALUES ($1, $2, sha256($3::bytea), 'own box', now() + make_interval(hours => $4), true) \
RETURNING id, extract(epoch FROM expires_at)::bigint";
const AUDIT_TOKEN: &str = "\
INSERT INTO box_token_audit (token_id, user_id, box_name, action) VALUES ($1, $2, $3, $4)";
const MARK_REVOKED: &str = "UPDATE own_box SET state = 'revoked' WHERE id = $1";
const FIND_OWNED: &str = "SELECT id FROM own_box WHERE name = $1 AND owner_user_id = $2 FOR UPDATE";
const DELETE_BOX: &str = "DELETE FROM own_box WHERE id = $1";
const LIST: &str = "\
SELECT ob.name, ob.label, ob.state, extract(epoch FROM b.last_heartbeat_at)::bigint, \
nullif(b.fleetd_version, ''), \
(SELECT extract(epoch FROM t.expires_at)::bigint FROM box_tokens t \
WHERE t.box_name = ob.name AND t.revoked_at IS NULL AND t.expires_at > now()) \
FROM own_box ob LEFT JOIN boxes b ON b.box = ob.name \
WHERE ob.owner_user_id = $1 ORDER BY ob.id";

type ListRow = (
    String,
    String,
    String,
    Option<i64>,
    Option<String>,
    Option<i64>,
);

/// A validated own box label: at most [`MAX_LABEL_CHARS`] characters with no control or hostile
/// character. Hostile characters are dropped and the rest is trimmed and cut to fit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OwnBoxLabel(String);

impl OwnBoxLabel {
    /// Reads at most `MAX_LABEL_CHARS` characters after dropping hostile ones.
    pub fn sanitise(raw: &str) -> Self {
        let kept: String = raw
            .chars()
            .filter(|c| !is_hostile(*c))
            .take(MAX_LABEL_CHARS)
            .collect();
        Self(kept.trim().to_owned())
    }

    /// The label text, possibly empty.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A well-formed enrolment code: [`CODE_HEX_CHARS`] lowercase hex characters.
#[derive(Clone)]
pub struct EnrolCode(String);

impl EnrolCode {
    /// Parses a code.
    ///
    /// # Errors
    ///
    /// Returns [`OwnBoxError::Refused`] for any other shape, with no detail.
    pub fn new(raw: &str) -> Result<Self, OwnBoxError> {
        if raw.len() == CODE_HEX_CHARS
            && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            Ok(Self(raw.to_owned()))
        } else {
            Err(OwnBoxError::Refused)
        }
    }
}

impl fmt::Debug for EnrolCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EnrolCode(..)")
    }
}

/// A box token presented for renewal, already checked against the token shape.
#[derive(Clone)]
pub struct PresentedToken(String);

impl PresentedToken {
    /// Parses a token.
    ///
    /// # Errors
    ///
    /// Returns [`OwnBoxError::Refused`] for anything but `fbx_` and 64 lowercase hex characters.
    pub fn new(raw: &str) -> Result<Self, OwnBoxError> {
        if fleet_core::box_token::is_token(raw) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(OwnBoxError::Refused)
        }
    }
}

impl fmt::Debug for PresentedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PresentedToken(..)")
    }
}

/// Why an own box operation failed.
#[derive(Debug)]
pub enum OwnBoxError {
    /// An anonymous exchange or renewal was refused. One value for every cause.
    Refused,
    /// The client address hit its limit.
    RateLimited,
    /// The user holds [`MAX_PENDING_PER_USER`] unused codes.
    TooManyPending,
    /// The user holds [`MAX_OWN_BOXES_PER_USER`] own boxes.
    TooManyBoxes,
    /// The user has no such own box.
    NotFound,
    /// The database failed.
    Db(sqlx::Error),
}

impl fmt::Display for OwnBoxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Refused => ERR_OWN_BOX_REFUSED,
            Self::RateLimited => ERR_OWN_BOX_RATE,
            Self::TooManyPending => ERR_TOO_MANY_PENDING,
            Self::TooManyBoxes => ERR_TOO_MANY_OWN_BOXES,
            Self::NotFound => ERR_OWN_BOX_NOT_FOUND,
            Self::Db(_) => "own box database error",
        })
    }
}

impl std::error::Error for OwnBoxError {}

impl From<sqlx::Error> for OwnBoxError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// A started enrolment. The code is shown once and never stored in the clear.
#[derive(Debug)]
pub struct Added {
    /// The allocated `own-<id>` name.
    pub name: BoxName,
    /// The one-time code.
    pub code: Secret,
    /// When the code expires, in seconds since the Unix epoch.
    pub code_expires_at_unix: i64,
}

/// A box token issued by the exchange or a renewal.
#[derive(Debug)]
pub struct Issued {
    /// The box the token is bound to.
    pub name: BoxName,
    /// The bearer value, shown once.
    pub token: Secret,
    /// The expiry in seconds since the Unix epoch.
    pub expires_at_unix: i64,
}

/// The state of an own box as the table stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnBoxState {
    /// A code was issued and not yet used.
    Pending,
    /// The code was used and a token was issued.
    Enrolled,
    /// A replayed token revoked the box.
    Revoked,
}

impl OwnBoxState {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "pending" => Some(Self::Pending),
            "enrolled" => Some(Self::Enrolled),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }
}

/// One own box as its owner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnBoxRow {
    /// The `own-<id>` name.
    pub name: String,
    /// The sanitised label.
    pub label: String,
    /// The state.
    pub state: OwnBoxState,
    /// The last heartbeat, in seconds since the Unix epoch.
    pub last_seen_at_unix: Option<i64>,
    /// The fleetd version of the last heartbeat.
    pub fleetd_version: Option<String>,
    /// The expiry of the live token, in seconds since the Unix epoch.
    pub token_expires_at_unix: Option<i64>,
}

/// Per-client limits of the two anonymous paths. A success gives its attempt back, so only
/// refused attempts count.
#[derive(Clone)]
pub struct OwnBoxLimits {
    exchange: Arc<Limiter>,
    renew: Arc<Limiter>,
}

impl fmt::Debug for OwnBoxLimits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OwnBoxLimits(..)")
    }
}

impl OwnBoxLimits {
    /// The production limits: 5 refused exchanges per client and 20 overall in 15 minutes, and
    /// 10 refused renewals per client and 200 overall, so a flood of bad codes cannot stop
    /// boxes from renewing.
    pub fn system() -> Self {
        let clock: crate::cred::limiter::Clock = Arc::new(std::time::Instant::now);
        let window = crate::cred::limiter::WINDOW;
        Self {
            exchange: Arc::new(Limiter::with_limits(clock.clone(), 20, 5, window)),
            renew: Arc::new(Limiter::with_limits(clock, 200, 10, window)),
        }
    }

    /// Explicit limiters, for tests.
    pub fn new(exchange: Limiter, renew: Limiter) -> Self {
        Self {
            exchange: Arc::new(exchange),
            renew: Arc::new(renew),
        }
    }
}

fn bucket(addr: Option<IpAddr>) -> IpAddr {
    match addr.unwrap_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED)) {
        IpAddr::V6(v6) => {
            let prefix = u128::from(v6) & (u128::MAX << 64);
            IpAddr::V6(Ipv6Addr::from(prefix))
        }
        v4 @ IpAddr::V4(_) => v4,
    }
}

fn name_of(raw: &str) -> Result<BoxName, OwnBoxError> {
    BoxName::new(raw)
        .ok()
        .filter(BoxName::is_own)
        .ok_or_else(|| OwnBoxError::Db(sqlx::Error::Decode("own_box name".into())))
}

fn random_code() -> Secret {
    use fmt::Write as _;

    let mut bytes = [0_u8; CODE_HEX_CHARS / 2];
    OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(CODE_HEX_CHARS);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    Secret::new(out)
}

async fn issue_token(
    tx: &mut Transaction<'_, Postgres>,
    user_id: i64,
    name: &BoxName,
) -> Result<Issued, OwnBoxError> {
    let token = Secret::new(format!("{BOX_TOKEN_PREFIX}{}", random_hex()));
    let (id, expires_at_unix): (i64, i64) = sqlx::query_as(INSERT_TOKEN)
        .bind(user_id)
        .bind(name.as_str())
        .bind(token.expose())
        .bind(TOKEN_TTL_HOURS)
        .fetch_one(&mut **tx)
        .await?;
    audit(tx, id, user_id, name, "issue").await?;
    Ok(Issued {
        name: name.clone(),
        token,
        expires_at_unix,
    })
}

async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    token_id: i64,
    user_id: i64,
    name: &BoxName,
    action: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(AUDIT_TOKEN)
        .bind(token_id)
        .bind(user_id)
        .bind(name.as_str())
        .bind(action)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

async fn revoke_tokens(
    tx: &mut Transaction<'_, Postgres>,
    name: &BoxName,
) -> Result<(), sqlx::Error> {
    let closed: Vec<(i64, i64)> = sqlx::query_as(REVOKE_BOX_TOKENS)
        .bind(name.as_str())
        .fetch_all(&mut **tx)
        .await?;
    for (id, user_id) in closed {
        audit(tx, id, user_id, name, "revoke").await?;
    }
    Ok(())
}

/// Reads and writes `own_box` rows and the tokens bound to them.
#[derive(Debug, Clone)]
pub struct OwnBoxes {
    pool: PgPool,
    limits: OwnBoxLimits,
}

impl OwnBoxes {
    /// Builds the store with the production limits.
    pub fn new(pool: PgPool) -> Self {
        Self::with_limits(pool, OwnBoxLimits::system())
    }

    /// Builds the store with explicit limits, for tests that shrink them.
    pub const fn with_limits(pool: PgPool, limits: OwnBoxLimits) -> Self {
        Self { pool, limits }
    }

    /// Starts an enrolment for `user_id`: allocates `own-<id>` and a one-time code.
    ///
    /// Locks the user row, drops the user's expired pending rows, then checks
    /// [`MAX_PENDING_PER_USER`] and [`MAX_OWN_BOXES_PER_USER`].
    ///
    /// # Errors
    ///
    /// Returns [`OwnBoxError::NotFound`] when the user is gone, [`OwnBoxError::TooManyPending`],
    /// [`OwnBoxError::TooManyBoxes`] and [`OwnBoxError::Db`].
    pub async fn add(&self, user_id: i64, label: &OwnBoxLabel) -> Result<Added, OwnBoxError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query_scalar::<_, i64>(LOCK_USER)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(OwnBoxError::NotFound)?;
        sqlx::query(DROP_EXPIRED_PENDING)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        let pending: i64 = sqlx::query_scalar(COUNT_PENDING)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        if pending >= MAX_PENDING_PER_USER {
            return Err(OwnBoxError::TooManyPending);
        }
        let live: i64 = sqlx::query_scalar(COUNT_LIVE)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        if live >= MAX_OWN_BOXES_PER_USER {
            return Err(OwnBoxError::TooManyBoxes);
        }
        let code = random_code();
        let (name, code_expires_at_unix): (String, i64) = sqlx::query_as(INSERT_BOX)
            .bind(user_id)
            .bind(label.as_str())
            .bind(code.expose())
            .bind(CODE_TTL_MINUTES)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Added {
            name: name_of(&name)?,
            code,
            code_expires_at_unix,
        })
    }

    /// Lists every own box of `user_id`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`OwnBoxError::Db`].
    pub async fn list(&self, user_id: i64) -> Result<Vec<OwnBoxRow>, OwnBoxError> {
        let rows: Vec<ListRow> = sqlx::query_as(LIST)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|(name, label, state, seen, version, expires)| {
                Ok(OwnBoxRow {
                    name,
                    label,
                    state: OwnBoxState::parse(&state).ok_or_else(|| {
                        OwnBoxError::Db(sqlx::Error::Decode("own_box state".into()))
                    })?,
                    last_seen_at_unix: seen,
                    fleetd_version: version,
                    token_expires_at_unix: expires,
                })
            })
            .collect()
    }

    /// Removes an own box of `user_id`: revokes every token of the name, clears the login pins
    /// that name it and deletes the row.
    ///
    /// # Errors
    ///
    /// Returns [`OwnBoxError::NotFound`] for an unknown name and another user's name alike, and
    /// [`OwnBoxError::Db`].
    pub async fn remove(&self, user_id: i64, name: &BoxName) -> Result<(), OwnBoxError> {
        if !name.is_own() {
            return Err(OwnBoxError::NotFound);
        }
        let mut tx = self.pool.begin().await?;
        let id: i64 = sqlx::query_scalar(FIND_OWNED)
            .bind(name.as_str())
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(OwnBoxError::NotFound)?;
        revoke_tokens(&mut tx, name).await?;
        sqlx::query(DELETE_BOX).bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    fn reserve(
        limiter: &Limiter,
        addr: Option<IpAddr>,
    ) -> Result<crate::cred::limiter::Reservation, OwnBoxError> {
        limiter
            .reserve(bucket(addr))
            .ok_or(OwnBoxError::RateLimited)
    }

    /// Trades a one-time code for the first box token. Anonymous: `addr` picks the limit bucket.
    ///
    /// # Errors
    ///
    /// Returns [`OwnBoxError::RateLimited`], [`OwnBoxError::Refused`] for a malformed, unknown,
    /// used or expired code, and [`OwnBoxError::Db`].
    pub async fn exchange(
        &self,
        raw_code: &str,
        addr: Option<IpAddr>,
    ) -> Result<Issued, OwnBoxError> {
        let reservation = Self::reserve(&self.limits.exchange, addr)?;
        let issued = self.exchange_inner(raw_code).await?;
        self.limits.exchange.release(reservation);
        Ok(issued)
    }

    async fn exchange_inner(&self, raw_code: &str) -> Result<Issued, OwnBoxError> {
        let code = EnrolCode::new(raw_code)?;
        let mut tx = self.pool.begin().await?;
        let (owner, name): (i64, String) = sqlx::query_as(REDEEM_CODE)
            .bind(code.0.as_bytes())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(OwnBoxError::Refused)?;
        let name = name_of(&name)?;
        let issued = issue_token(&mut tx, owner, &name).await?;
        tx.commit().await?;
        Ok(issued)
    }

    /// Trades the current box token for a new one and revokes the old one. A token that was
    /// revoked earlier revokes the whole box (clone detection). Anonymous: `addr` picks the
    /// limit bucket.
    ///
    /// # Errors
    ///
    /// Returns [`OwnBoxError::RateLimited`], [`OwnBoxError::Refused`] for a malformed, unknown,
    /// expired or revoked token, and [`OwnBoxError::Db`].
    pub async fn renew(
        &self,
        raw_token: &str,
        addr: Option<IpAddr>,
    ) -> Result<Issued, OwnBoxError> {
        let reservation = Self::reserve(&self.limits.renew, addr)?;
        let issued = self.renew_inner(raw_token).await?;
        self.limits.renew.release(reservation);
        Ok(issued)
    }

    async fn renew_inner(&self, raw_token: &str) -> Result<Issued, OwnBoxError> {
        let token = PresentedToken::new(raw_token)?;
        let mut tx = self.pool.begin().await?;
        let box_name: String = sqlx::query_scalar(FIND_TOKEN_BOX)
            .bind(token.0.as_bytes())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(OwnBoxError::Refused)?;
        let name = name_of(&box_name)?;
        let (box_id, box_owner, box_state): (i64, i64, String) = sqlx::query_as(LOCK_BOX)
            .bind(name.as_str())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(OwnBoxError::Refused)?;
        let found: Option<(i64, i64, String, bool, Option<bool>, bool)> =
            sqlx::query_as(FIND_TOKEN)
                .bind(token.0.as_bytes())
                .fetch_optional(&mut *tx)
                .await?;
        let Some((token_id, owner, _, revoked, revoked_early, expired)) = found else {
            return Err(OwnBoxError::Refused);
        };
        let enrolled = box_state == "enrolled" && box_owner == owner;
        if revoked {
            if revoked_early == Some(true) && box_state == "enrolled" {
                return self.revoke_clone(tx, &name, box_id).await;
            }
            return Err(OwnBoxError::Refused);
        }
        if expired || !enrolled {
            return Err(OwnBoxError::Refused);
        }
        sqlx::query("UPDATE box_tokens SET revoked_at = now() WHERE id = $1")
            .bind(token_id)
            .execute(&mut *tx)
            .await?;
        audit(&mut tx, token_id, owner, &name, "revoke").await?;
        let issued = issue_token(&mut tx, owner, &name).await?;
        tx.commit().await?;
        Ok(issued)
    }

    async fn revoke_clone(
        &self,
        mut tx: Transaction<'_, Postgres>,
        name: &BoxName,
        box_id: i64,
    ) -> Result<Issued, OwnBoxError> {
        sqlx::query(MARK_REVOKED)
            .bind(box_id)
            .execute(&mut *tx)
            .await?;
        revoke_tokens(&mut tx, name).await?;
        tracing::warn!(
            own_box = name.as_str(),
            "revoked own box token replayed, box revoked"
        );
        tx.commit().await?;
        Err(OwnBoxError::Refused)
    }
}
