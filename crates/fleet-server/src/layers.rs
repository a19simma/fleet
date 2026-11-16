//! Store functions for the Platform layer and Box layers of ADR-0080 and ADR-0081.
//!
//! Each layer version has a number above zero and the lowercase hex `sha256` of its text. A new
//! version takes the next number for its key in one statement; a concurrent insert that loses the
//! primary key race retries with a fresh number, up to [`MAX_INSERT_ATTEMPTS`] times. One
//! `(user_id, box_name)` keeps at most [`MAX_BOX_LAYER_VERSIONS`] Box layer versions.

use std::fmt::{self, Write as _};
use std::str::FromStr;

use fleet_core::BoxName;

use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};

/// Largest layer text in bytes, shared with the wire contract. Migration 0051 holds the same
/// number in its text CHECKs.
pub use fleet_proto::MAX_LAYER_TEXT_BYTES;

/// Attempts an insert makes before it gives up on a version number race.
pub const MAX_INSERT_ATTEMPTS: usize = 16;

/// Most Box layer versions one `(user_id, box_name)` keeps. [`set_box`] refuses a new version
/// past it with [`LayerError::TooManyVersions`].
pub const MAX_BOX_LAYER_VERSIONS: i64 = 500;

/// Fixed refusal for a Box layer set past [`MAX_BOX_LAYER_VERSIONS`].
pub const ERR_BOX_LAYER_VERSIONS: &str = "the box layer has too many versions";

#[expect(
    clippy::cast_possible_truncation,
    reason = "the assert above the cast proves the value fits"
)]
const LISTED: u16 = {
    assert!(fleet_proto::MAX_LAYER_VERSIONS_LISTED <= u16::MAX as usize);
    fleet_proto::MAX_LAYER_VERSIONS_LISTED as u16
};

const UNIQUE_VIOLATION: &str = "23505";

const INSERT_PLATFORM: &str = "INSERT INTO platform_layer_versions (version, text, hash, created_by) \
    SELECT COALESCE(max(version), 0) + 1, $1, $2, $3 FROM platform_layer_versions \
    RETURNING version, text, hash";

const LATEST_PLATFORM: &str = "SELECT version, text, hash FROM platform_layer_versions \
    ORDER BY version DESC LIMIT 1";

const PLATFORM_BY_VERSION: &str =
    "SELECT version, text, hash FROM platform_layer_versions WHERE version = $1";

const LIST_PLATFORM: &str = "SELECT version, hash, created_at::text FROM platform_layer_versions \
    ORDER BY version DESC LIMIT $1";

const LOCK_ADMIN: &str = "SELECT is_admin FROM users WHERE id = $1 FOR SHARE";

pub(crate) const LOCK_BOX_TOKEN: &str = "SELECT id FROM box_tokens \
    WHERE user_id = $1 AND box_name = $2 AND revoked_at IS NULL AND expires_at > now() \
    LIMIT 1 FOR SHARE";

const LOCK_BOX_TOKEN_FOR_WRITE: &str = "SELECT id FROM box_tokens \
    WHERE user_id = $1 AND box_name = $2 AND revoked_at IS NULL AND expires_at > now() \
    LIMIT 1 FOR UPDATE";

const COUNT_BOX: &str =
    "SELECT count(*) FROM box_layer_versions WHERE user_id = $1 AND box_name = $2";

const INSERT_BOX: &str = "INSERT INTO box_layer_versions (user_id, box_name, version, mode, text, hash) \
    SELECT $1, $2, COALESCE(max(version), 0) + 1, $3, $4, $5 FROM box_layer_versions \
    WHERE user_id = $1 AND box_name = $2 \
    RETURNING version, mode, text, hash";

const LATEST_BOX: &str = "SELECT version, mode, text, hash FROM box_layer_versions \
    WHERE user_id = $1 AND box_name = $2 ORDER BY version DESC LIMIT 1";

const BOX_BY_VERSION: &str = "SELECT version, mode, text, hash FROM box_layer_versions \
    WHERE user_id = $1 AND box_name = $2 AND version = $3";

/// How a Box layer combines with the Profile text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxLayerMode {
    /// The Box layer text follows the Profile text.
    Append,
    /// The Box layer text takes the place of the Profile text.
    Replace,
}

impl BoxLayerMode {
    /// The stored spelling of the mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Replace => "replace",
        }
    }
}

/// A mode outside `append` and `replace`, as text or as a wire value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidBoxLayerMode;

impl fmt::Display for InvalidBoxLayerMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(fleet_proto::ERR_BOX_LAYER_MODE)
    }
}

impl std::error::Error for InvalidBoxLayerMode {}

impl FromStr for BoxLayerMode {
    type Err = InvalidBoxLayerMode;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "append" => Ok(Self::Append),
            "replace" => Ok(Self::Replace),
            _ => Err(InvalidBoxLayerMode),
        }
    }
}

impl TryFrom<i32> for BoxLayerMode {
    type Error = InvalidBoxLayerMode;

    fn try_from(wire: i32) -> Result<Self, Self::Error> {
        match fleet_proto::v1::BoxLayerMode::try_from(wire) {
            Ok(fleet_proto::v1::BoxLayerMode::Append) => Ok(Self::Append),
            Ok(fleet_proto::v1::BoxLayerMode::Replace) => Ok(Self::Replace),
            Ok(fleet_proto::v1::BoxLayerMode::Unspecified) | Err(_) => Err(InvalidBoxLayerMode),
        }
    }
}

impl From<BoxLayerMode> for fleet_proto::v1::BoxLayerMode {
    fn from(mode: BoxLayerMode) -> Self {
        match mode {
            BoxLayerMode::Append => Self::Append,
            BoxLayerMode::Replace => Self::Replace,
        }
    }
}

/// One stored Platform layer version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformLayerVersion {
    /// Version number, starting at 1.
    pub version: i32,
    /// Layer text.
    pub text: String,
    /// Lowercase hex `sha256` of the text.
    pub hash: String,
}

/// One stored Box layer version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxLayerVersion {
    /// Version number per `(user_id, box_name)`, starting at 1.
    pub version: i32,
    /// How the text combines with the Profile text.
    pub mode: BoxLayerMode,
    /// Layer text.
    pub text: String,
    /// Lowercase hex `sha256` of the text.
    pub hash: String,
}

/// A layer store failure.
#[derive(Debug)]
pub enum LayerError {
    /// The text is longer than [`MAX_LAYER_TEXT_BYTES`]. Nothing is stored.
    TooLarge,
    /// Every attempt lost the version number race. Nothing is stored.
    Contended,
    /// A stored row holds a mode the store does not know.
    Corrupt,
    /// The acting user is not an admin. Nothing is stored.
    NotAdmin,
    /// The user holds no active per-Box token for the Box name. Nothing is stored.
    NotOwner,
    /// The Box layer already holds the most versions it may keep. Nothing is stored.
    TooManyVersions,
    /// Postgres or the pool failed, or a CHECK refused the row.
    Database(sqlx::Error),
}

impl fmt::Display for LayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("the layer text is too large"),
            Self::Contended => f.write_str("the layer version is contended"),
            Self::Corrupt => f.write_str("a stored layer row is corrupt"),
            Self::NotAdmin => f.write_str("the acting user is not an admin"),
            Self::NotOwner => f.write_str("the user does not own the box name"),
            Self::TooManyVersions => f.write_str(ERR_BOX_LAYER_VERSIONS),
            Self::Database(_) => f.write_str("the layer store failed"),
        }
    }
}

impl std::error::Error for LayerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(err) => Some(err),
            Self::TooLarge
            | Self::Contended
            | Self::Corrupt
            | Self::NotAdmin
            | Self::NotOwner
            | Self::TooManyVersions => None,
        }
    }
}

impl From<sqlx::Error> for LayerError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err)
    }
}

/// Lowercase hex `sha256` of a layer text.
#[must_use]
pub fn layer_hash(text: &str) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(text.as_bytes()) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn is_version_race(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == UNIQUE_VIOLATION)
}

const fn check_size(text: &str) -> Result<(), LayerError> {
    if text.len() > MAX_LAYER_TEXT_BYTES {
        return Err(LayerError::TooLarge);
    }
    Ok(())
}

/// Stores `text` as the next Platform layer version, created by the admin `created_by`.
///
/// # Errors
///
/// [`LayerError::TooLarge`] for text over the cap, [`LayerError::Contended`] when every attempt
/// lost the number race, [`LayerError::Database`] otherwise.
pub async fn insert_platform(
    pool: &PgPool,
    created_by: i64,
    text: &str,
) -> Result<PlatformLayerVersion, LayerError> {
    check_size(text)?;
    let hash = layer_hash(text);
    for _ in 0..MAX_INSERT_ATTEMPTS {
        let row = sqlx::query_as::<_, (i32, String, String)>(INSERT_PLATFORM)
            .bind(text)
            .bind(&hash)
            .bind(created_by)
            .fetch_one(pool)
            .await;
        match row {
            Ok((version, text, hash)) => {
                return Ok(PlatformLayerVersion {
                    version,
                    text,
                    hash,
                });
            }
            Err(err) if is_version_race(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(LayerError::Contended)
}

/// The newest Platform layer version, or `None` when there is none.
///
/// # Errors
///
/// [`LayerError::Database`] when the read fails.
pub async fn latest_platform(pool: &PgPool) -> Result<Option<PlatformLayerVersion>, LayerError> {
    let row = sqlx::query_as::<_, (i32, String, String)>(LATEST_PLATFORM)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(version, text, hash)| PlatformLayerVersion {
        version,
        text,
        hash,
    }))
}

/// Platform layer version `version`, or `None` when it does not exist.
///
/// # Errors
///
/// [`LayerError::Database`] when the read fails.
pub async fn platform_version(
    pool: &PgPool,
    version: i32,
) -> Result<Option<PlatformLayerVersion>, LayerError> {
    let row = sqlx::query_as::<_, (i32, String, String)>(PLATFORM_BY_VERSION)
        .bind(version)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(version, text, hash)| PlatformLayerVersion {
        version,
        text,
        hash,
    }))
}

fn box_row(
    (version, mode, text, hash): (i32, String, String, String),
) -> Result<BoxLayerVersion, LayerError> {
    Ok(BoxLayerVersion {
        version,
        mode: mode.parse().map_err(|_| LayerError::Corrupt)?,
        text,
        hash,
    })
}

/// Stores `text` as the next Box layer version of `(user_id, box_name)`.
///
/// The caller has checked that `user_id` owns `box_name` (ADR-0081). The schema refuses a box
/// name outside the ADR-0069 shape.
///
/// # Errors
///
/// [`LayerError::TooLarge`] for text over the cap, [`LayerError::Contended`] when every attempt
/// lost the number race, [`LayerError::Database`] otherwise.
pub async fn insert_box(
    pool: &PgPool,
    user_id: i64,
    box_name: &str,
    mode: BoxLayerMode,
    text: &str,
) -> Result<BoxLayerVersion, LayerError> {
    check_size(text)?;
    let hash = layer_hash(text);
    for _ in 0..MAX_INSERT_ATTEMPTS {
        let row = sqlx::query_as::<_, (i32, String, String, String)>(INSERT_BOX)
            .bind(user_id)
            .bind(box_name)
            .bind(mode.as_str())
            .bind(text)
            .bind(&hash)
            .fetch_one(pool)
            .await;
        match row {
            Ok(row) => return box_row(row),
            Err(err) if is_version_race(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(LayerError::Contended)
}

/// The newest Box layer version of `(user_id, box_name)`, or `None` when there is none.
///
/// # Errors
///
/// [`LayerError::Database`] when the read fails, [`LayerError::Corrupt`] for an unknown mode.
pub async fn latest_box(
    pool: &PgPool,
    user_id: i64,
    box_name: &BoxName,
) -> Result<Option<BoxLayerVersion>, LayerError> {
    sqlx::query_as::<_, (i32, String, String, String)>(LATEST_BOX)
        .bind(user_id)
        .bind(box_name.as_str())
        .fetch_optional(pool)
        .await?
        .map(box_row)
        .transpose()
}

/// Box layer version `version` of `(user_id, box_name)`, or `None` when it does not exist.
///
/// # Errors
///
/// [`LayerError::Database`] when the read fails, [`LayerError::Corrupt`] for an unknown mode.
pub async fn box_version(
    pool: &PgPool,
    user_id: i64,
    box_name: &BoxName,
    version: i32,
) -> Result<Option<BoxLayerVersion>, LayerError> {
    sqlx::query_as::<_, (i32, String, String, String)>(BOX_BY_VERSION)
        .bind(user_id)
        .bind(box_name.as_str())
        .bind(version)
        .fetch_optional(pool)
        .await?
        .map(box_row)
        .transpose()
}

/// One entry of the Platform layer version list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformLayerInfo {
    /// Version number.
    pub version: i32,
    /// Lowercase hex `sha256` of the text.
    pub hash: String,
    /// Creation time as Postgres text.
    pub created_at: String,
}

/// The outcome of a set: the newest version and whether this call stored it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Set<T> {
    /// The newest version after the call.
    pub layer: T,
    /// `false` when the newest version already held the same content and nothing was stored.
    pub created: bool,
}

/// The newest Platform layer versions, newest first, at most `limit`.
///
/// # Errors
///
/// [`LayerError::Database`] when the read fails.
pub async fn list_platform(
    pool: &PgPool,
    limit: u16,
) -> Result<Vec<PlatformLayerInfo>, LayerError> {
    let rows = sqlx::query_as::<_, (i32, String, String)>(LIST_PLATFORM)
        .bind(i64::from(limit))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(version, hash, created_at)| PlatformLayerInfo {
            version,
            hash,
            created_at,
        })
        .collect())
}

/// Whether `user_id` holds an unrevoked, unexpired per-Box token for `box_name` (ADR-0081).
///
/// # Errors
///
/// [`LayerError::Database`] when the read fails.
pub async fn owns_box(pool: &PgPool, user_id: i64, box_name: &BoxName) -> Result<bool, LayerError> {
    let mut conn = pool.acquire().await?;
    holds_box_token(&mut conn, LOCK_BOX_TOKEN, user_id, box_name).await
}

async fn holds_box_token(
    conn: &mut PgConnection,
    lock: &'static str,
    user_id: i64,
    box_name: &BoxName,
) -> Result<bool, LayerError> {
    Ok(sqlx::query_scalar::<_, i64>(lock)
        .bind(user_id)
        .bind(box_name.as_str())
        .fetch_optional(conn)
        .await?
        .is_some())
}

/// Sets the Platform layer text as admin `actor`.
///
/// One transaction takes `FOR SHARE` on the actor row and refuses a user who is not an admin.
/// When the newest version holds the same hash, it is returned and nothing is stored.
///
/// # Errors
///
/// [`LayerError::TooLarge`], [`LayerError::NotAdmin`], [`LayerError::Contended`] or
/// [`LayerError::Database`].
pub async fn set_platform(
    pool: &PgPool,
    actor: i64,
    text: &str,
) -> Result<Set<PlatformLayerVersion>, LayerError> {
    check_size(text)?;
    let hash = layer_hash(text);
    for _ in 0..MAX_INSERT_ATTEMPTS {
        let mut tx = pool.begin().await?;
        let admin = sqlx::query_scalar::<_, bool>(LOCK_ADMIN)
            .bind(actor)
            .fetch_optional(&mut *tx)
            .await?;
        if admin != Some(true) {
            return Err(LayerError::NotAdmin);
        }
        let latest = sqlx::query_as::<_, (i32, String, String)>(LATEST_PLATFORM)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some((version, text, latest_hash)) = latest
            && latest_hash == hash
        {
            return Ok(Set {
                layer: PlatformLayerVersion {
                    version,
                    text,
                    hash: latest_hash,
                },
                created: false,
            });
        }
        let row = sqlx::query_as::<_, (i32, String, String)>(INSERT_PLATFORM)
            .bind(text)
            .bind(&hash)
            .bind(actor)
            .fetch_one(&mut *tx)
            .await;
        match row {
            Ok((version, text, hash)) => {
                tx.commit().await.map_err(|err| {
                    if is_version_race(&err) {
                        LayerError::Contended
                    } else {
                        LayerError::Database(err)
                    }
                })?;
                return Ok(Set {
                    layer: PlatformLayerVersion {
                        version,
                        text,
                        hash,
                    },
                    created: true,
                });
            }
            Err(err) if is_version_race(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(LayerError::Contended)
}

/// Sets the Box layer of `(user_id, box_name)`, keeping at most `max_versions` versions.
///
/// One transaction takes `FOR UPDATE` on the user's active per-Box token row for `box_name` and
/// refuses when there is none (ADR-0081). The lock serialises sets on one Box name, so the
/// version count read after it holds until the insert. When the newest version holds the same
/// hash and mode, it is returned and nothing is stored. Callers pass
/// [`MAX_BOX_LAYER_VERSIONS`]; a test passes a smaller cap.
///
/// # Errors
///
/// [`LayerError::TooLarge`], [`LayerError::NotOwner`], [`LayerError::TooManyVersions`],
/// [`LayerError::Contended`], [`LayerError::Corrupt`] or [`LayerError::Database`].
pub async fn set_box(
    pool: &PgPool,
    user_id: i64,
    box_name: &BoxName,
    mode: BoxLayerMode,
    text: &str,
    max_versions: i64,
) -> Result<Set<BoxLayerVersion>, LayerError> {
    check_size(text)?;
    let hash = layer_hash(text);
    for _ in 0..MAX_INSERT_ATTEMPTS {
        let mut tx = pool.begin().await?;
        if !holds_box_token(&mut tx, LOCK_BOX_TOKEN_FOR_WRITE, user_id, box_name).await? {
            return Err(LayerError::NotOwner);
        }
        let latest = sqlx::query_as::<_, (i32, String, String, String)>(LATEST_BOX)
            .bind(user_id)
            .bind(box_name.as_str())
            .fetch_optional(&mut *tx)
            .await?
            .map(box_row)
            .transpose()?;
        if let Some(latest) = latest
            && latest.hash == hash
            && latest.mode == mode
        {
            return Ok(Set {
                layer: latest,
                created: false,
            });
        }
        let stored = sqlx::query_scalar::<_, i64>(COUNT_BOX)
            .bind(user_id)
            .bind(box_name.as_str())
            .fetch_one(&mut *tx)
            .await?;
        if stored >= max_versions {
            return Err(LayerError::TooManyVersions);
        }
        let row = sqlx::query_as::<_, (i32, String, String, String)>(INSERT_BOX)
            .bind(user_id)
            .bind(box_name.as_str())
            .bind(mode.as_str())
            .bind(text)
            .bind(&hash)
            .fetch_one(&mut *tx)
            .await;
        match row {
            Ok(row) => {
                let layer = box_row(row)?;
                tx.commit().await?;
                return Ok(Set {
                    layer,
                    created: true,
                });
            }
            Err(err) if is_version_race(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(LayerError::Contended)
}

fn layer_status(err: &LayerError) -> tonic::Status {
    match err {
        LayerError::TooLarge => tonic::Status::invalid_argument(fleet_proto::ERR_LAYER_TOO_LARGE),
        LayerError::NotAdmin => tonic::Status::permission_denied(crate::auth::ADMIN_REQUIRED),
        LayerError::NotOwner => tonic::Status::not_found(fleet_proto::ERR_BOX_LAYER_NOT_FOUND),
        LayerError::TooManyVersions => tonic::Status::resource_exhausted(ERR_BOX_LAYER_VERSIONS),
        LayerError::Contended => tonic::Status::aborted("the layer version is contended"),
        LayerError::Corrupt | LayerError::Database(_) => {
            tracing::error!(error = %err, "layer storage failed");
            tonic::Status::unavailable("storage unavailable")
        }
    }
}

fn platform_reply(layer: PlatformLayerVersion) -> fleet_proto::v1::PlatformLayer {
    fleet_proto::v1::PlatformLayer {
        version: layer.version,
        text: layer.text,
        hash: layer.hash,
    }
}

/// The wire form of a stored Box layer version.
#[must_use]
pub fn box_reply(layer: BoxLayerVersion) -> fleet_proto::v1::BoxLayer {
    fleet_proto::v1::BoxLayer {
        version: layer.version,
        mode: fleet_proto::v1::BoxLayerMode::from(layer.mode).into(),
        text: layer.text,
        hash: layer.hash,
    }
}

fn box_not_found() -> tonic::Status {
    tonic::Status::not_found(fleet_proto::ERR_BOX_LAYER_NOT_FOUND)
}

fn box_name_of(raw: &str) -> Result<BoxName, tonic::Status> {
    fleet_proto::validate_box(raw).map_err(|_| box_not_found())
}

/// `GetPlatformLayer` for any signed-in User.
///
/// # Errors
///
/// `NOT_FOUND` with [`fleet_proto::ERR_PLATFORM_LAYER_NOT_FOUND`] when the version is missing,
/// `UNAVAILABLE` when the store fails.
pub async fn get_platform_rpc(
    pool: &PgPool,
    request: &fleet_proto::v1::GetPlatformLayerRequest,
) -> Result<fleet_proto::v1::PlatformLayer, tonic::Status> {
    let found = match request.version {
        Some(version) => platform_version(pool, version).await,
        None => latest_platform(pool).await,
    }
    .map_err(|err| layer_status(&err))?;
    found
        .map(platform_reply)
        .ok_or_else(|| tonic::Status::not_found(fleet_proto::ERR_PLATFORM_LAYER_NOT_FOUND))
}

/// `ListPlatformLayerVersions` for any signed-in User.
///
/// # Errors
///
/// `UNAVAILABLE` when the store fails.
pub async fn list_platform_rpc(
    pool: &PgPool,
) -> Result<fleet_proto::v1::ListPlatformLayerVersionsReply, tonic::Status> {
    let rows = list_platform(pool, LISTED)
        .await
        .map_err(|err| layer_status(&err))?;
    Ok(fleet_proto::v1::ListPlatformLayerVersionsReply {
        versions: rows
            .into_iter()
            .map(|row| fleet_proto::v1::PlatformLayerVersionInfo {
                version: row.version,
                hash: row.hash,
                created_at: row.created_at,
            })
            .collect(),
    })
}

/// `SetPlatformLayer` for admin `actor`.
///
/// # Errors
///
/// `INVALID_ARGUMENT` over the cap, `PERMISSION_DENIED` when `actor` is not an admin,
/// `UNAVAILABLE` when the store fails.
pub async fn set_platform_rpc(
    pool: &PgPool,
    actor: i64,
    request: &fleet_proto::v1::SetPlatformLayerRequest,
) -> Result<fleet_proto::v1::SetPlatformLayerReply, tonic::Status> {
    let set = set_platform(pool, actor, &request.text)
        .await
        .map_err(|err| layer_status(&err))?;
    Ok(fleet_proto::v1::SetPlatformLayerReply {
        layer: Some(platform_reply(set.layer)),
        created: set.created,
    })
}

/// `GetBoxLayer` for `user_id`, who must hold an active per-Box token for the Box name.
///
/// # Errors
///
/// `NOT_FOUND` with [`fleet_proto::ERR_BOX_LAYER_NOT_FOUND`] for an invalid name, a name the
/// user does not hold, or a missing version; `UNAVAILABLE` when the store fails.
pub async fn get_box_rpc(
    pool: &PgPool,
    user_id: i64,
    request: &fleet_proto::v1::GetBoxLayerRequest,
) -> Result<fleet_proto::v1::BoxLayer, tonic::Status> {
    let name = box_name_of(&request.r#box)?;
    if !owns_box(pool, user_id, &name)
        .await
        .map_err(|err| layer_status(&err))?
    {
        return Err(box_not_found());
    }
    let found = match request.version {
        Some(version) => box_version(pool, user_id, &name, version).await,
        None => latest_box(pool, user_id, &name).await,
    }
    .map_err(|err| layer_status(&err))?;
    found.map(box_reply).ok_or_else(box_not_found)
}

/// `SetBoxLayer` for `user_id`, who must hold an active per-Box token for the Box name.
///
/// # Errors
///
/// `NOT_FOUND` as [`get_box_rpc`], `INVALID_ARGUMENT` for an unset mode or text over the cap,
/// `RESOURCE_EXHAUSTED` with [`ERR_BOX_LAYER_VERSIONS`] past [`MAX_BOX_LAYER_VERSIONS`],
/// `UNAVAILABLE` when the store fails.
pub async fn set_box_rpc(
    pool: &PgPool,
    user_id: i64,
    request: &fleet_proto::v1::SetBoxLayerRequest,
) -> Result<fleet_proto::v1::SetBoxLayerReply, tonic::Status> {
    let name = box_name_of(&request.r#box)?;
    let mode = BoxLayerMode::try_from(request.mode)
        .map_err(|_| tonic::Status::invalid_argument(fleet_proto::ERR_BOX_LAYER_MODE))?;
    let set = set_box(
        pool,
        user_id,
        &name,
        mode,
        &request.text,
        MAX_BOX_LAYER_VERSIONS,
    )
    .await
    .map_err(|err| layer_status(&err))?;
    Ok(fleet_proto::v1::SetBoxLayerReply {
        layer: Some(box_reply(set.layer)),
        created: set.created,
    })
}
