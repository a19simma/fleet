//! Admin review of inline Profile content (ADR-0078).
//!
//! `FleetProfiles.ListInlineContent` lists the inline skills, context files, subagents and
//! tools of the latest version of every Profile, in Profile id order. The handler reads
//! `users.is_admin` from the database, so a [`crate::auth::Caller`] that claims admin is not
//! trusted, and every caller that is not a stored admin gets
//! [`ERR_INLINE_CONTENT_ADMIN_ONLY`]. The page token is the decimal id of the last Profile
//! read and is parsed once, after the admin check. A stored blob that does not decode comes
//! back as an entry with `unreadable` set and no items, and the listing goes on past it.

use std::fmt::Write as _;

use fleet_core::Profile;
use fleet_proto::v1::{
    InlineContentFile, InlineContentItem, InlineContentKind, InlineProfileContent,
    ListInlineContentReply, ListInlineContentRequest,
};
use fleet_proto::{ERR_INLINE_CONTENT_ADMIN_ONLY, ERR_INLINE_CONTENT_PAGE_TOKEN};
use sqlx::{PgPool, Row};
use tonic::Status;

/// Profiles per page when the request leaves `limit` at 0.
pub const DEFAULT_PAGE: u32 = 20;

/// Most Profiles per page; a larger `limit` is cut to this.
pub const MAX_PAGE: u32 = 50;

/// Most body bytes in one reply: half of [`fleet_proto::MAX_INLINE_REPLY_BYTES`], the
/// client's decode cap, which leaves the other half for the other fields.
pub const MAX_REPLY_BODY_BYTES: usize = fleet_proto::MAX_INLINE_REPLY_BYTES / 2;

/// Most Profile rows read for one reply, counting Profiles without inline content.
pub const MAX_SCAN_ROWS: u32 = 500;

const SCAN_CHUNK: u32 = 8;
const MAX_TOKEN_DIGITS: usize = 19;
const ERR_STORAGE: &str = "storage unavailable";
const ERR_BLOB: &str = "profile blob unreadable";

const IS_ADMIN: &str = "SELECT is_admin FROM users WHERE id = $1";
const SCAN: &str = "SELECT p.id, p.name, u.username AS owner, v.version, v.hash, b.content \
     FROM profile p \
     JOIN users u ON u.id = p.owner_user_id \
     JOIN profile_version v ON v.profile_id = p.id AND v.version = p.latest_version \
     JOIN profile_blob b ON b.hash = v.hash \
     WHERE p.id > $1 ORDER BY p.id LIMIT $2";

/// The bounds on one reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Most Profiles per page.
    pub max_page: u32,
    /// Most body bytes per reply.
    pub max_body_bytes: usize,
    /// Most Profile rows read per reply.
    pub max_scan_rows: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_page: MAX_PAGE,
            max_body_bytes: MAX_REPLY_BODY_BYTES,
            max_scan_rows: MAX_SCAN_ROWS,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PageToken(i64);

impl PageToken {
    fn parse(raw: &str) -> Result<Option<Self>, Status> {
        if raw.is_empty() {
            return Ok(None);
        }
        let refused = || Status::invalid_argument(ERR_INLINE_CONTENT_PAGE_TOKEN);
        if raw.len() > MAX_TOKEN_DIGITS
            || raw.starts_with('0')
            || !raw.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(refused());
        }
        raw.parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .map(|id| Some(Self(id)))
            .ok_or_else(refused)
    }
}

/// Lists inline content under the default [`Limits`].
///
/// # Errors
///
/// See [`list_with`].
pub async fn list(
    pool: &PgPool,
    caller: Option<i64>,
    request: &ListInlineContentRequest,
) -> Result<ListInlineContentReply, Status> {
    list_with(pool, caller, request, Limits::default()).await
}

/// Lists inline content under `limits`.
///
/// A reply ends early at `limits.max_page` Profiles, before a Profile whose bodies would
/// take the reply over `limits.max_body_bytes`, or after `limits.max_scan_rows` rows, and
/// then carries a `next_page_token`. A first Profile whose bodies alone exceed the bound
/// comes back with `bodies_withheld` set and no bodies.
///
/// # Errors
///
/// `PERMISSION_DENIED` with [`ERR_INLINE_CONTENT_ADMIN_ONLY`] unless `caller` is a stored
/// admin, `INVALID_ARGUMENT` with [`ERR_INLINE_CONTENT_PAGE_TOKEN`] for a malformed token,
/// `DATA_LOSS` for a row whose columns do not decode and `UNAVAILABLE` on a database error.
/// A blob that does not parse is listed with `unreadable` set and counts as one Profile.
pub async fn list_with(
    pool: &PgPool,
    caller: Option<i64>,
    request: &ListInlineContentRequest,
    limits: Limits,
) -> Result<ListInlineContentReply, Status> {
    require_admin(pool, caller).await?;
    let token = PageToken::parse(&request.page_token)?;
    let page = match request.limit {
        0 => DEFAULT_PAGE,
        n => n,
    }
    .min(limits.max_page)
    .max(1);
    let page = usize::try_from(page).map_err(|_| Status::internal(ERR_STORAGE))?;
    let mut after = token.map_or(0, |token| token.0);
    let mut scanned = 0_u32;
    let mut body_bytes = 0_usize;
    let mut profiles = Vec::new();
    let more = 'scan: loop {
        if scanned >= limits.max_scan_rows {
            break true;
        }
        let chunk = SCAN_CHUNK.min(limits.max_scan_rows - scanned);
        let rows = sqlx::query(SCAN)
            .bind(after)
            .bind(i64::from(chunk))
            .fetch_all(pool)
            .await
            .map_err(|_| Status::unavailable(ERR_STORAGE))?;
        let fetched = rows.len();
        for row in rows {
            let id: i64 = row.try_get("id").map_err(|_| Status::data_loss(ERR_BLOB))?;
            after = id;
            scanned += 1;
            let Some((mut entry, size)) = entry(&row, request.include_bodies)? else {
                continue;
            };
            if request.include_bodies && body_bytes + size > limits.max_body_bytes {
                if let Some((last, _)) = profiles.last() {
                    after = *last;
                    break 'scan true;
                }
                withhold(&mut entry);
            } else {
                body_bytes += size;
            }
            profiles.push((id, entry));
            if profiles.len() >= page {
                break 'scan true;
            }
        }
        if fetched < usize::try_from(chunk).unwrap_or(usize::MAX) {
            break false;
        }
    };
    Ok(ListInlineContentReply {
        profiles: profiles.into_iter().map(|(_, entry)| entry).collect(),
        next_page_token: if more {
            after.to_string()
        } else {
            String::new()
        },
    })
}

async fn require_admin(pool: &PgPool, caller: Option<i64>) -> Result<(), Status> {
    let refused = || Status::permission_denied(ERR_INLINE_CONTENT_ADMIN_ONLY);
    let caller = caller.ok_or_else(refused)?;
    let is_admin: Option<bool> = sqlx::query_scalar(IS_ADMIN)
        .bind(caller)
        .fetch_optional(pool)
        .await
        .map_err(|_| Status::unavailable(ERR_STORAGE))?;
    if is_admin == Some(true) {
        Ok(())
    } else {
        Err(refused())
    }
}

fn withhold(entry: &mut InlineProfileContent) {
    entry.bodies_withheld = true;
    for file in entry
        .items
        .iter_mut()
        .flat_map(|item| item.files.iter_mut())
    {
        file.body = None;
    }
}

fn entry(
    row: &sqlx::postgres::PgRow,
    with_bodies: bool,
) -> Result<Option<(InlineProfileContent, usize)>, Status> {
    let lost = || Status::data_loss(ERR_BLOB);
    let content: Vec<u8> = row.try_get("content").map_err(|_| lost())?;
    let (items, size, unreadable) = match Profile::from_stored_json(&content) {
        Ok(profile) => {
            let (items, size) = items(&profile, with_bodies);
            if items.is_empty() {
                return Ok(None);
            }
            (items, size, false)
        }
        Err(_) => (Vec::new(), 0, true),
    };
    let version: i32 = row.try_get("version").map_err(|_| lost())?;
    let hash: Vec<u8> = row.try_get("hash").map_err(|_| lost())?;
    Ok(Some((
        InlineProfileContent {
            owner: row.try_get("owner").map_err(|_| lost())?,
            profile: row.try_get("name").map_err(|_| lost())?,
            version: u32::try_from(version).map_err(|_| lost())?,
            hash: hex(&hash),
            items,
            bodies_withheld: false,
            unreadable,
        },
        size,
    )))
}

fn items(profile: &Profile, with_bodies: bool) -> (Vec<InlineContentItem>, usize) {
    let mut size = 0_usize;
    let mut file = |path: String, body: &str| {
        size += body.len();
        InlineContentFile {
            path,
            size: u64::try_from(body.len()).unwrap_or(u64::MAX),
            body: with_bodies.then(|| body.to_owned()),
        }
    };
    let mut items = Vec::new();
    for skill in &profile.skills {
        let files = skill
            .files
            .iter()
            .map(|f| file(f.path.clone(), &f.text))
            .collect();
        items.push(item(InlineContentKind::Skill, &skill.name, files, ""));
    }
    for context in &profile.context_files {
        let files = vec![file(context.path.clone(), &context.text)];
        items.push(item(InlineContentKind::Context, &context.path, files, ""));
    }
    for agent in &profile.subagents {
        let files = vec![file(format!("agents/{}.md", agent.name()), agent.body())];
        items.push(item(InlineContentKind::Subagent, agent.name(), files, ""));
    }
    for tool in &profile.tools {
        let version = tool.version().to_string();
        let name = tool.name().to_string();
        items.push(item(InlineContentKind::Tool, &name, Vec::new(), &version));
    }
    (items, size)
}

fn item(
    kind: InlineContentKind,
    name: &str,
    files: Vec<InlineContentFile>,
    version: &str,
) -> InlineContentItem {
    InlineContentItem {
        kind: kind.into(),
        name: name.to_owned(),
        files,
        version: version.to_owned(),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
