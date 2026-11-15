//! Store functions for the Platform layer and Box layers of ADR-0080 and ADR-0081.
//!
//! Each layer version has a number above zero and the lowercase hex `sha256` of its text. A new
//! version takes the next number for its key in one statement; a concurrent insert that loses the
//! primary key race retries with a fresh number, up to [`MAX_INSERT_ATTEMPTS`] times.

use std::fmt::{self, Write as _};

use sha2::{Digest, Sha256};
use sqlx::PgPool;

/// Largest layer text in bytes. Migration 0051 holds the same number in its text CHECKs.
pub const MAX_LAYER_TEXT_BYTES: usize = 65_536;

/// Attempts an insert makes before it gives up on a version number race.
pub const MAX_INSERT_ATTEMPTS: usize = 16;

const UNIQUE_VIOLATION: &str = "23505";

const INSERT_PLATFORM: &str = "INSERT INTO platform_layer_versions (version, text, hash, created_by) \
    SELECT COALESCE(max(version), 0) + 1, $1, $2, $3 FROM platform_layer_versions \
    RETURNING version, text, hash";

const LATEST_PLATFORM: &str = "SELECT version, text, hash FROM platform_layer_versions \
    ORDER BY version DESC LIMIT 1";

const PLATFORM_BY_VERSION: &str =
    "SELECT version, text, hash FROM platform_layer_versions WHERE version = $1";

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

    fn parse(stored: &str) -> Result<Self, LayerError> {
        match stored {
            "append" => Ok(Self::Append),
            "replace" => Ok(Self::Replace),
            _ => Err(LayerError::Corrupt),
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
    /// Postgres or the pool failed, or a CHECK refused the row.
    Database(sqlx::Error),
}

impl fmt::Display for LayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("the layer text is too large"),
            Self::Contended => f.write_str("the layer version is contended"),
            Self::Corrupt => f.write_str("a stored layer row is corrupt"),
            Self::Database(_) => f.write_str("the layer store failed"),
        }
    }
}

impl std::error::Error for LayerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(err) => Some(err),
            Self::TooLarge | Self::Contended | Self::Corrupt => None,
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
        mode: BoxLayerMode::parse(&mode)?,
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
    box_name: &str,
) -> Result<Option<BoxLayerVersion>, LayerError> {
    sqlx::query_as::<_, (i32, String, String, String)>(LATEST_BOX)
        .bind(user_id)
        .bind(box_name)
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
    box_name: &str,
    version: i32,
) -> Result<Option<BoxLayerVersion>, LayerError> {
    sqlx::query_as::<_, (i32, String, String, String)>(BOX_BY_VERSION)
        .bind(user_id)
        .bind(box_name)
        .bind(version)
        .fetch_optional(pool)
        .await?
        .map(box_row)
        .transpose()
}
