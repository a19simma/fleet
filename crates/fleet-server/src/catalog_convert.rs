//! One-shot conversion of Catalog Selections into inline Profile versions (ADR-0078).
//!
//! The Selection is an opt-out list, so every admin-enabled Catalog item reaches every Profile
//! that did not switch it off. [`convert`] copies those items into the inline home of their kind
//! in the latest version of each Profile stream and writes one new version without a Selection.
//! A marker row in `catalog_conversion` (migration 0052) per Profile records each outcome, and
//! one `catalog_conversion_run` row ends the conversion: once it exists, no later run converts
//! anything, so a Profile saved after the run keeps its content.

use std::collections::HashSet;
use std::fmt;

use fleet_core::catalog::{CatalogItem, CatalogKind, MAX_CATALOG};
use fleet_core::tools::ToolSpec;
use fleet_core::{ContextFile, Profile, Selection, Skill, Subagent};
use fleet_proto::MAX_PROFILE_JSON_BYTES;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};

use crate::cred::capability::PROFILE_TOOLS;
use crate::profiles::{ProfileContent, ProfileFault, validate_create};

const SKILL_FILE: &str = "SKILL.md";

/// The two-key transaction advisory lock [`convert`] holds in [`Mode::Apply`]: `(7801, 52)`.
///
/// The two-key space does not overlap the one-key space the per-Profile version lock uses.
pub const LOCK_CONVERSION: &str = "SELECT pg_advisory_xact_lock(7801, 52)";
const READ_ONLY: &str = "SET TRANSACTION READ ONLY";
const RUN_EXISTS: &str = "SELECT EXISTS (SELECT 1 FROM catalog_conversion_run)";
const PENDING_FOR_UPDATE: &str = "SELECT p.id, p.owner_user_id, p.name, p.latest_version, \
     b.content FROM profile p \
     JOIN profile_version v ON v.profile_id = p.id AND v.version = p.latest_version \
     JOIN profile_blob b ON b.hash = v.hash \
     WHERE NOT EXISTS (SELECT 1 FROM catalog_conversion c WHERE c.profile_id = p.id) \
     ORDER BY p.id FOR UPDATE OF p";
const PENDING: &str = "SELECT p.id, p.owner_user_id, p.name, p.latest_version, \
     b.content FROM profile p \
     JOIN profile_version v ON v.profile_id = p.id AND v.version = p.latest_version \
     JOIN profile_blob b ON b.hash = v.hash \
     WHERE NOT EXISTS (SELECT 1 FROM catalog_conversion c WHERE c.profile_id = p.id) \
     ORDER BY p.id";
const ENABLED_FOR_SHARE: &str = "SELECT id, kind, name, content FROM catalog_items \
     WHERE admin_enabled ORDER BY id LIMIT $1 FOR SHARE";
const ENABLED: &str = "SELECT id, kind, name, content FROM catalog_items \
     WHERE admin_enabled ORDER BY id LIMIT $1";
const READ_TOOLS_GRANT_FOR_SHARE: &str =
    "SELECT user_id FROM user_capabilities WHERE user_id = $1 AND capability = $2 FOR SHARE";
const READ_TOOLS_GRANT: &str =
    "SELECT user_id FROM user_capabilities WHERE user_id = $1 AND capability = $2";
const INSERT_BLOB: &str = "INSERT INTO profile_blob (hash, content, size) VALUES ($1, $2, $3) \
     ON CONFLICT (hash) DO NOTHING";
const LOCK_PROFILE_ID: &str = "SELECT pg_advisory_xact_lock($1)";
const SELECT_VERSION_BY_HASH: &str =
    "SELECT version FROM profile_version WHERE profile_id = $1 AND hash = $2";
const MOVE_LATEST: &str = "UPDATE profile SET latest_version = $2 WHERE id = $1";
const INSERT_VERSION: &str = "INSERT INTO profile_version (profile_id, version, hash) \
     SELECT $1, COALESCE(MAX(version), 0) + 1, $2 FROM profile_version WHERE profile_id = $1 \
     RETURNING version";
const INSERT_MARKER: &str = "INSERT INTO catalog_conversion \
     (profile_id, outcome, reason, from_version, to_version, tools_dropped) \
     VALUES ($1, $2, $3, $4, $5, $6)";
const INSERT_RUN: &str = "INSERT INTO catalog_conversion_run \
     (converted, unchanged, skipped, tools_dropped) VALUES ($1, $2, $3, $4)";

/// Whether a run writes or only reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Write the new versions, the marker rows and one run row.
    Apply,
    /// Read in a read-only transaction and report what [`Mode::Apply`] would do.
    DryRun,
}

/// Why a Profile was left on its old latest version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SkipReason {
    /// A copied item has the name of an inline item of the same kind.
    ///
    /// Skill and subagent names and context file paths compare ASCII case-insensitively; tool
    /// names compare case-sensitively.
    NameClash,
    /// The converted Profile fails the local-write path guard (ADR-0077).
    PathGuard,
    /// The stored or converted Profile fails parsing, validation or the size cap.
    Invalid,
}

impl SkipReason {
    /// Every reason, in report order.
    pub const ALL: [Self; 3] = [Self::NameClash, Self::PathGuard, Self::Invalid];

    /// The value stored in `catalog_conversion.reason`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NameClash => "name_clash",
            Self::PathGuard => "path_guard",
            Self::Invalid => "invalid",
        }
    }
}

/// What a run did, or would do, to one Profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// One new version without a Selection holds the copied items.
    Converted,
    /// The converted content equals the latest version, so no version is written.
    Unchanged,
    /// The Profile keeps its old latest version.
    Skipped(SkipReason),
}

impl Outcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Converted => "converted",
            Self::Unchanged => "unchanged",
            Self::Skipped(_) => "skipped",
        }
    }
}

/// The result for one Profile stream, keyed by the server-assigned profile id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileOutcome {
    /// The `profile.id`.
    pub profile_id: i64,
    /// What happened.
    pub outcome: Outcome,
    /// Tools left out because the owner lacks `profile:tools`: Catalog tool items and tools
    /// already inline in the Profile.
    pub tools_dropped: u32,
}

/// The counts of one run and the outcome per Profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Every Profile the run looked at, ordered by id.
    pub profiles: Vec<ProfileOutcome>,
    /// Enabled Catalog rows that do not build a valid item, left out of every Profile.
    pub catalog_rows_skipped: u32,
}

impl Report {
    fn count(&self, pick: impl Fn(Outcome) -> bool) -> u32 {
        let n = self.profiles.iter().filter(|p| pick(p.outcome)).count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Profiles that got a new version.
    pub fn converted(&self) -> u32 {
        self.count(|o| o == Outcome::Converted)
    }

    /// Profiles whose content did not change.
    pub fn unchanged(&self) -> u32 {
        self.count(|o| o == Outcome::Unchanged)
    }

    /// Profiles skipped for any reason.
    pub fn skipped(&self) -> u32 {
        self.count(|o| matches!(o, Outcome::Skipped(_)))
    }

    /// Profiles skipped for `reason`.
    pub fn skipped_for(&self, reason: SkipReason) -> u32 {
        self.count(|o| o == Outcome::Skipped(reason))
    }

    /// Tool items dropped across every Profile for a missing `profile:tools`.
    pub fn tools_dropped(&self) -> u32 {
        self.profiles
            .iter()
            .fold(0_u32, |sum, p| sum.saturating_add(p.tools_dropped))
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "catalog rows skipped: {}", self.catalog_rows_skipped)?;
        writeln!(f, "profiles converted: {}", self.converted())?;
        writeln!(f, "profiles unchanged: {}", self.unchanged())?;
        writeln!(f, "profiles skipped: {}", self.skipped())?;
        for reason in SkipReason::ALL {
            writeln!(
                f,
                "profiles skipped for {}: {}",
                reason.as_str(),
                self.skipped_for(reason)
            )?;
        }
        writeln!(
            f,
            "tools dropped for missing {PROFILE_TOOLS}: {}",
            self.tools_dropped()
        )
    }
}

/// Why a run failed. Nothing is written when a run fails.
#[derive(Debug)]
pub enum ConvertError {
    /// A database error.
    Db(sqlx::Error),
    /// More than [`MAX_CATALOG`] enabled Catalog items.
    CatalogTooLarge,
    /// A converted Profile is too large to store.
    ProfileTooLarge,
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Db(_) => "catalog conversion: database error",
            Self::CatalogTooLarge => "catalog conversion: too many enabled catalog items",
            Self::ProfileTooLarge => "catalog conversion: a converted profile is too large",
        })
    }
}

impl std::error::Error for ConvertError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(err) => Some(err),
            Self::CatalogTooLarge | Self::ProfileTooLarge => None,
        }
    }
}

impl From<sqlx::Error> for ConvertError {
    fn from(err: sqlx::Error) -> Self {
        Self::Db(err)
    }
}

/// Converts every Profile stream that has no `catalog_conversion` marker yet, unless a
/// conversion run already finished.
///
/// Returns `None` without reading any Profile when a `catalog_conversion_run` row exists, so a
/// server restart never converts a Profile saved after the first run.
///
/// [`Mode::Apply`] runs in one transaction under a fixed transaction-scoped advisory lock, so two
/// server starts at once convert once: the second waits, then finds the run row. Profile rows
/// are locked `FOR UPDATE` and enabled Catalog rows `FOR SHARE`. An enabled row that does not
/// build a valid item is left out and counted in [`Report::catalog_rows_skipped`]. For each
/// latest version, every enabled item not in its Selection is copied: a skill to `skills` with
/// one `SKILL.md`, a context item to `context_files` at `<name>.md`, a subagent to `subagents`,
/// and a tool to `tools` only when the owner holds `profile:tools`. Without that grant every
/// tool, copied or already inline, is dropped and counted, and the rest converts (ADR-0078). The
/// Selection is cleared. The result runs through the save checks of [`validate_create`] and
/// [`Profile::validate`]. A clash with an inline name or a failed check skips the Profile, which
/// keeps its old latest version. A version is written only when the content changes. Each
/// Profile gets one marker row and the run one row with its counts.
///
/// [`Mode::DryRun`] reads in a read-only transaction without locks and writes nothing.
///
/// # Errors
///
/// [`ConvertError`] on a database failure, more than [`MAX_CATALOG`] enabled Catalog items or a
/// converted Profile too large to store; nothing is committed then.
pub async fn convert(pool: &PgPool, mode: Mode) -> Result<Option<Report>, ConvertError> {
    let mut tx = pool.begin().await?;
    let apply = mode == Mode::Apply;
    let lock = if apply { LOCK_CONVERSION } else { READ_ONLY };
    sqlx::query(lock).execute(&mut *tx).await?;
    let ran: bool = sqlx::query_scalar(RUN_EXISTS).fetch_one(&mut *tx).await?;
    if ran {
        tx.rollback().await?;
        return Ok(None);
    }
    let (catalog, catalog_rows_skipped) = enabled_items(&mut tx, apply).await?;
    let pending = sqlx::query(if apply { PENDING_FOR_UPDATE } else { PENDING })
        .fetch_all(&mut *tx)
        .await?;
    let mut report = Report {
        profiles: Vec::new(),
        catalog_rows_skipped,
    };
    for row in pending {
        let profile_id: i64 = row.try_get("id")?;
        let owner: i64 = row.try_get("owner_user_id")?;
        let name: String = row.try_get("name")?;
        let from_version: i32 = row.try_get("latest_version")?;
        let content: Vec<u8> = row.try_get("content")?;
        let granted = tools_granted(&mut tx, owner, apply).await?;
        let (outcome, tools_dropped, next) = match plan(&name, &content, &catalog, granted) {
            Ok(Planned::Same { tools_dropped }) => (Outcome::Unchanged, tools_dropped, None),
            Ok(Planned::Next {
                profile,
                tools_dropped,
            }) => (Outcome::Converted, tools_dropped, Some(profile)),
            Err(reason) => (Outcome::Skipped(reason), 0, None),
        };
        if apply {
            let to_version = match next {
                Some(profile) => Some(write_version(&mut tx, profile_id, &profile).await?),
                None => None,
            };
            let reason = match outcome {
                Outcome::Skipped(reason) => Some(reason.as_str()),
                Outcome::Converted | Outcome::Unchanged => None,
            };
            sqlx::query(INSERT_MARKER)
                .bind(profile_id)
                .bind(outcome.as_str())
                .bind(reason)
                .bind(from_version)
                .bind(to_version)
                .bind(i32::try_from(tools_dropped).unwrap_or(i32::MAX))
                .execute(&mut *tx)
                .await?;
        }
        report.profiles.push(ProfileOutcome {
            profile_id,
            outcome,
            tools_dropped,
        });
    }
    if apply {
        let int = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
        sqlx::query(INSERT_RUN)
            .bind(int(report.converted()))
            .bind(int(report.unchanged()))
            .bind(int(report.skipped()))
            .bind(int(report.tools_dropped()))
            .execute(&mut *tx)
            .await?;
    }
    if apply {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(Some(report))
}

async fn enabled_items(
    tx: &mut PgConnection,
    apply: bool,
) -> Result<(Vec<CatalogItem>, u32), ConvertError> {
    let cap = i64::try_from(MAX_CATALOG)
        .unwrap_or(i64::MAX)
        .saturating_add(1);
    let rows = sqlx::query(if apply { ENABLED_FOR_SHARE } else { ENABLED })
        .bind(cap)
        .fetch_all(&mut *tx)
        .await?;
    if rows.len() > MAX_CATALOG {
        return Err(ConvertError::CatalogTooLarge);
    }
    let mut items = Vec::with_capacity(rows.len());
    let mut skipped = 0_u32;
    for row in &rows {
        match catalog_item(row) {
            Some(item) => items.push(item),
            None => skipped = skipped.saturating_add(1),
        }
    }
    Ok((items, skipped))
}

fn catalog_item(row: &PgRow) -> Option<CatalogItem> {
    let kind = match row.try_get::<&str, _>("kind").ok()? {
        "skill" => CatalogKind::Skill,
        "subagent" => CatalogKind::Subagent,
        "tool" => CatalogKind::Tool,
        "context" => CatalogKind::Context,
        _ => return None,
    };
    CatalogItem::new(
        kind,
        row.try_get("id").ok()?,
        row.try_get("name").ok()?,
        row.try_get("content").ok()?,
    )
    .ok()
}

async fn tools_granted(
    tx: &mut PgConnection,
    owner: i64,
    apply: bool,
) -> Result<bool, ConvertError> {
    let query = if apply {
        READ_TOOLS_GRANT_FOR_SHARE
    } else {
        READ_TOOLS_GRANT
    };
    Ok(sqlx::query(query)
        .bind(owner)
        .bind(PROFILE_TOOLS)
        .fetch_optional(&mut *tx)
        .await?
        .is_some())
}

enum Planned {
    Same {
        tools_dropped: u32,
    },
    Next {
        profile: Box<Profile>,
        tools_dropped: u32,
    },
}

fn plan(
    name: &str,
    content: &[u8],
    catalog: &[CatalogItem],
    granted: bool,
) -> Result<Planned, SkipReason> {
    let old = Profile::from_stored_json(content).map_err(|_| SkipReason::Invalid)?;
    let (next, tools_dropped) = inline(&old, catalog, granted)?;
    if next.canonical_json() == old.canonical_json() && next.hash() == old.hash() {
        return Ok(Planned::Same { tools_dropped });
    }
    check(name, &next)?;
    Ok(Planned::Next {
        profile: Box::new(next),
        tools_dropped,
    })
}

fn inline(
    old: &Profile,
    catalog: &[CatalogItem],
    granted: bool,
) -> Result<(Profile, u32), SkipReason> {
    let off: HashSet<&str> = old
        .selection
        .ids()
        .map(fleet_core::ItemId::as_str)
        .collect();
    let mut next = old.clone();
    next.selection = Selection::default();
    let mut tools_dropped = 0_u32;
    if !granted {
        tools_dropped = u32::try_from(next.tools.len()).unwrap_or(u32::MAX);
        next.tools.clear();
    }
    for item in catalog.iter().filter(|i| !off.contains(i.id().as_str())) {
        let name = item.name();
        match item.kind() {
            CatalogKind::Skill => {
                if next
                    .skills
                    .iter()
                    .any(|s| s.name.eq_ignore_ascii_case(name))
                {
                    return Err(SkipReason::NameClash);
                }
                next.skills.push(Skill {
                    name: name.to_owned(),
                    files: vec![ContextFile {
                        path: SKILL_FILE.to_owned(),
                        text: item.body().to_owned(),
                    }],
                });
            }
            CatalogKind::Context => {
                let path = format!("{name}.md");
                if next
                    .context_files
                    .iter()
                    .any(|c| c.path.eq_ignore_ascii_case(&path))
                {
                    return Err(SkipReason::NameClash);
                }
                next.context_files.push(ContextFile {
                    path,
                    text: item.body().to_owned(),
                });
            }
            CatalogKind::Subagent => {
                if next
                    .subagents
                    .iter()
                    .any(|s| s.name().eq_ignore_ascii_case(name))
                {
                    return Err(SkipReason::NameClash);
                }
                next.subagents
                    .push(Subagent::new(name, item.body()).map_err(|_| SkipReason::Invalid)?);
            }
            CatalogKind::Tool => {
                if !granted {
                    tools_dropped = tools_dropped.saturating_add(1);
                    continue;
                }
                if next.tools.iter().any(|t| t.name().as_str() == name) {
                    return Err(SkipReason::NameClash);
                }
                next.tools
                    .push(ToolSpec::new(name, item.body()).map_err(|_| SkipReason::Invalid)?);
            }
        }
    }
    Ok((next, tools_dropped))
}

fn check(name: &str, next: &Profile) -> Result<(), SkipReason> {
    if next.canonical_json().len() > MAX_PROFILE_JSON_BYTES {
        return Err(SkipReason::Invalid);
    }
    let mut plain = next.clone();
    plain.tools.clear();
    let text = String::from_utf8(plain.canonical_json()).map_err(|_| SkipReason::Invalid)?;
    match validate_create(name, ProfileContent::Json(&text)) {
        Ok(_) => {}
        Err(ProfileFault::LocalPath(_)) => return Err(SkipReason::PathGuard),
        Err(_) => return Err(SkipReason::Invalid),
    }
    next.validate().map_err(|_| SkipReason::Invalid)
}

async fn write_version(
    tx: &mut PgConnection,
    profile_id: i64,
    profile: &Profile,
) -> Result<i32, ConvertError> {
    let canonical = profile.canonical_json();
    let hash = profile.hash();
    let size = i32::try_from(canonical.len()).map_err(|_| ConvertError::ProfileTooLarge)?;
    sqlx::query(INSERT_BLOB)
        .bind(hash.as_bytes().as_slice())
        .bind(canonical.as_slice())
        .bind(size)
        .execute(&mut *tx)
        .await?;
    sqlx::query(LOCK_PROFILE_ID)
        .bind(profile_id)
        .execute(&mut *tx)
        .await?;
    let existing: Option<i32> = sqlx::query_scalar(SELECT_VERSION_BY_HASH)
        .bind(profile_id)
        .bind(hash.as_bytes().as_slice())
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(version) = existing {
        sqlx::query(MOVE_LATEST)
            .bind(profile_id)
            .bind(version)
            .execute(&mut *tx)
            .await?;
        return Ok(version);
    }
    Ok(sqlx::query_scalar(INSERT_VERSION)
        .bind(profile_id)
        .bind(hash.as_bytes().as_slice())
        .fetch_one(&mut *tx)
        .await?)
}
