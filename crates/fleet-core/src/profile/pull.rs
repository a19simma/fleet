//! The shared Profile pull (ADR-0079): one fetch, bounded read and verify for Boxes and laptops.
//!
//! [`pull`] takes a [`ProfileSource`] and an optional expected [`ProfilePin`] and returns a
//! [`Pulled`] Profile or a fixed [`PullError`]. The steps run in the ADR order: fetch, bounded
//! read, canonical bytes, hash, pin, validator and strict path guard, legacy snapshot items.

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::io::Read;

use crate::catalog::{CatalogEntry, CatalogError, CatalogItem, CatalogKind};
use crate::profile::local_path::{LocalPath, LocalPathRefusal, SkillName, check_collisions};
use crate::validate::ProfileInvalid;
use crate::{Profile, ProfileHash};

/// Most bytes of Profile JSON a pull reads; one byte more is refused.
pub const MAX_PROFILE_JSON_BYTES: usize = 8 * 1024 * 1024;

/// Most items a legacy Catalog snapshot may carry.
pub const MAX_BLOB_CATALOG_ITEMS: usize = 256;

/// Most total item content bytes a legacy Catalog snapshot may carry.
pub const MAX_BLOB_CATALOG_BYTES: usize = 4 * 1024 * 1024;

/// A Profile pin: name, version and hash text as the server or the Job states them.
///
/// The hash stays raw text so the pull parses it once and refuses a malformed one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfilePin {
    /// The Profile name.
    pub name: String,
    /// The Profile version.
    pub version: u32,
    /// The Profile hash, 64 lowercase hex characters when well formed.
    pub hash: String,
}

/// One item of a legacy Catalog snapshot (ADR-0078), as the reply carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotItem {
    /// The item kind; `None` for a wire kind the core does not know.
    pub kind: Option<CatalogKind>,
    /// The item id.
    pub id: String,
    /// The item name.
    pub name: String,
    /// The item content.
    pub content: String,
    /// The digest the reply states for this item.
    pub digest: Vec<u8>,
    /// The admin switch.
    pub admin_enabled: bool,
}

/// What a source returns: the reply pin, the Profile bytes and any legacy snapshot.
#[derive(Debug)]
pub struct Fetched<B> {
    /// The pin the reply names.
    pub pin: ProfilePin,
    /// The Profile JSON; the pull reads at most [`MAX_PROFILE_JSON_BYTES`] plus one byte.
    pub body: B,
    /// The legacy Catalog snapshot; empty for a Profile with inline content only.
    pub snapshot: Vec<SnapshotItem>,
}

/// Why a source could not fetch. Every state maps to one [`PullError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceError {
    /// The Profile or Job does not exist or the caller may not read it.
    NotFound,
    /// The caller's credential does not reach this read.
    PermissionDenied,
    /// The server could not be reached or did not answer.
    Unavailable,
}

/// One read of a Profile. The CLI implements it over `GetProfile`, fleetd over `GetProfileBlob`.
pub trait ProfileSource {
    /// The reader over the Profile bytes.
    type Body: Read;

    /// Fetches the Profile bytes and the reply pin.
    fn fetch(&self) -> impl Future<Output = Result<Fetched<Self::Body>, SourceError>> + Send;
}

/// Whether a reply may carry a legacy Catalog snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotPolicy {
    /// Refuse any snapshot: the CLI pull.
    Refuse,
    /// Check caps, ids and digests: fleetd, for Jobs submitted before the Catalog removal.
    Verify,
}

/// A verified Profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pulled {
    /// The Profile.
    pub profile: Profile,
    /// The reply pin, equal to the expected pin when one was given.
    pub pin: ProfilePin,
    /// The Profile hash.
    pub hash: ProfileHash,
    /// The checked legacy snapshot, in reply order.
    pub snapshot: Vec<CatalogEntry>,
}

/// Why a pull was refused. Each variant has one fixed message that echoes no reply value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PullError {
    /// The source reported the Profile absent or unreadable.
    NotFound,
    /// The source reported the credential does not reach the read.
    PermissionDenied,
    /// The source could not reach the server.
    Unavailable,
    /// Reading the Profile bytes failed.
    Read,
    /// The Profile bytes exceed [`MAX_PROFILE_JSON_BYTES`].
    TooLarge,
    /// A pin hash is not 64 lowercase hex characters.
    RefHash,
    /// The bytes are not a Profile.
    Malformed,
    /// The bytes are not the canonical JSON of the Profile they encode.
    NotCanonical,
    /// The Profile hash differs from the reply pin hash.
    HashMismatch,
    /// The reply pin differs from the expected pin.
    PinMismatch,
    /// The shared validator refused the Profile.
    Invalid(ProfileInvalid),
    /// The strict path guard refused a path or name.
    Path(LocalPathRefusal),
    /// The reply carries a Catalog snapshot where none is allowed.
    SnapshotNotAllowed,
    /// The snapshot exceeds the item or byte cap.
    CatalogTooLarge,
    /// The snapshot repeats an item id.
    CatalogDuplicate,
    /// An item digest differs from the digest of its fields.
    CatalogDigest,
    /// An item name is refused.
    CatalogName,
    /// An item body is refused.
    CatalogBody,
    /// An item is refused for another reason.
    Catalog,
}

impl fmt::Display for PullError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("profile not found"),
            Self::PermissionDenied => f.write_str("profile read not permitted"),
            Self::Unavailable => f.write_str("profile server unavailable"),
            Self::Read => f.write_str("profile read failed"),
            Self::TooLarge => f.write_str("profile is too large"),
            Self::RefHash => f.write_str("profile pin hash is malformed"),
            Self::Malformed => f.write_str("profile is not valid profile JSON"),
            Self::NotCanonical => f.write_str("profile bytes are not canonical"),
            Self::HashMismatch => f.write_str("profile hash does not match its pin"),
            Self::PinMismatch => f.write_str("profile pin does not match the expected pin"),
            Self::Invalid(err) => write!(f, "profile invalid: {err}"),
            Self::Path(err) => write!(f, "profile path refused: {err}"),
            Self::SnapshotNotAllowed => f.write_str("profile reply carries a catalog snapshot"),
            Self::CatalogTooLarge => f.write_str("the catalog snapshot is too large"),
            Self::CatalogDuplicate => f.write_str("the catalog snapshot repeats an item id"),
            Self::CatalogDigest => f.write_str("a catalog item digest does not match"),
            Self::CatalogName => f.write_str("a catalog item name is invalid"),
            Self::CatalogBody => f.write_str("a catalog item body is invalid"),
            Self::Catalog => f.write_str("a catalog item is invalid"),
        }
    }
}

impl std::error::Error for PullError {}

impl From<SourceError> for PullError {
    fn from(err: SourceError) -> Self {
        match err {
            SourceError::NotFound => Self::NotFound,
            SourceError::PermissionDenied => Self::PermissionDenied,
            SourceError::Unavailable => Self::Unavailable,
        }
    }
}

/// Fetches a Profile from `source` and verifies it.
///
/// `expected` is the Job's `ProfileRef` on a Box or the Job pin for `pull --from-batch`; the
/// reply pin must equal it. `policy` says whether a legacy Catalog snapshot is refused or checked.
///
/// # Errors
///
/// Returns the [`PullError`] of the first step that refuses.
pub async fn pull<S>(
    source: &S,
    expected: Option<&ProfilePin>,
    policy: SnapshotPolicy,
) -> Result<Pulled, PullError>
where
    S: ProfileSource + Sync,
{
    if let Some(pin) = expected {
        ProfileHash::from_hex(&pin.hash).map_err(|_| PullError::RefHash)?;
    }
    let fetched = source.fetch().await?;
    let reply_hash = ProfileHash::from_hex(&fetched.pin.hash).map_err(|_| PullError::RefHash)?;
    let bytes = read_bounded(fetched.body)?;
    let profile = Profile::from_stored_json(&bytes).map_err(|_| PullError::Malformed)?;
    if profile.canonical_json() != bytes {
        return Err(PullError::NotCanonical);
    }
    let hash = profile.hash();
    if hash != reply_hash {
        return Err(PullError::HashMismatch);
    }
    if expected.is_some_and(|pin| *pin != fetched.pin) {
        return Err(PullError::PinMismatch);
    }
    profile.validate().map_err(PullError::Invalid)?;
    guard_paths(&profile).map_err(PullError::Path)?;
    let snapshot = match policy {
        SnapshotPolicy::Refuse if !fetched.snapshot.is_empty() => {
            return Err(PullError::SnapshotNotAllowed);
        }
        SnapshotPolicy::Refuse => Vec::new(),
        SnapshotPolicy::Verify => verify_snapshot(&fetched.snapshot)?,
    };
    Ok(Pulled {
        profile,
        pin: fetched.pin,
        hash,
        snapshot,
    })
}

fn read_bounded<R: Read>(body: R) -> Result<Vec<u8>, PullError> {
    let cap = u64::try_from(MAX_PROFILE_JSON_BYTES).map_err(|_| PullError::TooLarge)?;
    let mut bytes = Vec::new();
    body.take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PullError::Read)?;
    if bytes.len() > MAX_PROFILE_JSON_BYTES {
        return Err(PullError::TooLarge);
    }
    Ok(bytes)
}

fn guard_paths(profile: &Profile) -> Result<(), LocalPathRefusal> {
    let mut paths = Vec::new();
    for file in &profile.context_files {
        paths.push(LocalPath::new(&file.path)?);
    }
    for skill in &profile.skills {
        let name = SkillName::new(&skill.name)?;
        for file in &skill.files {
            LocalPath::new(&file.path)?;
            paths.push(LocalPath::new(&format!(
                "skills/{}/{}",
                name.as_str(),
                file.path
            ))?);
        }
    }
    for subagent in &profile.subagents {
        paths.push(LocalPath::new(&format!("agents/{}.md", subagent.name()))?);
    }
    check_collisions(&paths)
}

/// Checks a legacy Catalog snapshot and returns its entries in reply order.
///
/// The snapshot must fit [`MAX_BLOB_CATALOG_ITEMS`] items and [`MAX_BLOB_CATALOG_BYTES`] content
/// bytes, checked before any item is read. Every item goes through the core rules, its digest
/// must equal the digest of its fields, and no id may repeat.
///
/// # Errors
///
/// Returns [`PullError::CatalogTooLarge`] over either cap, [`PullError::CatalogName`] and
/// [`PullError::CatalogBody`] for a refused name or body, [`PullError::CatalogDigest`] for a
/// digest that does not match, [`PullError::CatalogDuplicate`] for a repeated id and
/// [`PullError::Catalog`] for any other refused item.
pub fn verify_snapshot(items: &[SnapshotItem]) -> Result<Vec<CatalogEntry>, PullError> {
    let within = items.len() <= MAX_BLOB_CATALOG_ITEMS
        && items
            .iter()
            .try_fold(0usize, |sum, item| sum.checked_add(item.content.len()))
            .is_some_and(|total| total <= MAX_BLOB_CATALOG_BYTES);
    if !within {
        return Err(PullError::CatalogTooLarge);
    }
    let mut seen = BTreeSet::new();
    let mut entries = Vec::with_capacity(items.len());
    for raw in items {
        let kind = raw.kind.ok_or(PullError::Catalog)?;
        let item =
            CatalogItem::new(kind, &raw.id, &raw.name, &raw.content).map_err(|err| match err {
                CatalogError::InvalidName => PullError::CatalogName,
                CatalogError::InvalidBody => PullError::CatalogBody,
                _ => PullError::Catalog,
            })?;
        if raw.digest.as_slice() != item.digest().as_slice() {
            return Err(PullError::CatalogDigest);
        }
        if !seen.insert(item.id().clone()) {
            return Err(PullError::CatalogDuplicate);
        }
        entries.push(CatalogEntry::new(item, raw.admin_enabled));
    }
    Ok(entries)
}
