//! `fleet admin inline list` and `fleet admin inline show`: admin review of the inline content
//! of every Profile with `FleetProfiles.ListInlineContent` (ADR-0078).
//!
//! The command follows page tokens until one comes back empty, for at most
//! [`MAX_INLINE_PAGES`] requests, and a short or empty page does not end the loop. Each reply is
//! decoded under [`MAX_INLINE_REPLY_BYTES`] and checked before anything is printed: an unknown
//! item kind, a missing body or a body whose length differs from its size refuses the whole
//! reply. Output is built in memory and written only when every page passed. Every server
//! string goes through [`Scrub`] before printing: one-line fields with [`Scrub::ident`] and
//! bodies with [`Scrub::text`]. Server failures map to fixed messages that echo no server text
//! or client input.

use std::fmt::Write as _;
use std::io::Write;

use fleet_proto::v1::fleet_profiles_client::FleetProfilesClient;
use fleet_proto::v1::{
    InlineContentItem, InlineContentKind, InlineProfileContent, ListInlineContentRequest,
};
use tonic::Code;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;

use crate::profile_sync::UNAUTHENTICATED;
use crate::{Bearer, CliError, Scrub};

/// The client for the inline review RPC.
pub type InlineClient = FleetProfilesClient<InterceptedService<Channel, Bearer>>;

/// The decode cap on one reply: the server's 1 MiB message cap, which bounds its 512 KiB of
/// bodies plus the other fields.
pub const MAX_INLINE_REPLY_BYTES: usize = 1024 * 1024;

/// Most `ListInlineContent` requests one command sends.
pub const MAX_INLINE_PAGES: usize = 64;

/// Longest owner or Profile name argument `show` accepts, in bytes.
pub const MAX_ARG_BYTES: usize = 256;

/// Exit 1: the caller is not a stored admin.
pub const ADMIN_ONLY: &str = "the server refused: inline content review needs an admin";
/// Exit 1: the server holds a stored Profile it cannot read.
pub const DATA_LOSS: &str = "the server could not read a stored profile: report it to the operator";
/// Exit 1: the server could not be reached or could not read its storage.
pub const UNAVAILABLE: &str = "the server is unavailable or could not read the profiles: retry";
/// Exit 1: the server refused the request as invalid.
pub const REJECTED: &str = "the server refused the inline content request as invalid";
/// Exit 1: any other server failure.
pub const FAILED: &str = "the server failed the inline content request";
/// Exit 1: no Profile, or no item, matches the `show` selection.
pub const NOT_FOUND: &str = "no profile or item with inline content matches the selection";
/// Exit 5: a reply exceeds [`MAX_INLINE_REPLY_BYTES`].
pub const REPLY_OVERSIZED: &str = "refused: the server reply exceeds the inline content size limit";
/// Exit 5: the server still had pages after [`MAX_INLINE_PAGES`] requests.
pub const PAGE_LIMIT: &str = "refused: the server sent more pages than the inline content limit";
/// Exit 5: a reply holds an unknown kind, a missing body or a body of the wrong size.
pub const MALFORMED: &str = "refused: the server reply is not valid inline content";
/// Usage: an owner or Profile argument that is empty, too long or holds a control or format
/// character.
pub const BAD_ARGUMENT: &str =
    "the owner and profile must be non-empty, at most 256 bytes and printable";
/// The line `list` prints when no Profile has inline content.
pub const NO_CONTENT: &str = "no inline content";

/// The admin subcommands.
#[derive(Debug, clap::Subcommand)]
pub enum AdminAction {
    /// Review the inline content of every Profile.
    #[command(subcommand)]
    Inline(InlineAction),
}

/// The inline review subcommands.
#[derive(Debug, clap::Subcommand)]
pub enum InlineAction {
    /// Print one line per inline item of every Profile, without bodies.
    List,
    /// Print the bodies of one Profile's inline content.
    Show(ShowArgs),
}

/// An inline item kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind {
    /// A skill.
    Skill,
    /// A context file.
    Context,
    /// A subagent.
    Subagent,
    /// A tool.
    Tool,
}

impl Kind {
    fn from_wire(raw: i32) -> Result<Self, CliError> {
        match InlineContentKind::try_from(raw) {
            Ok(InlineContentKind::Skill) => Ok(Self::Skill),
            Ok(InlineContentKind::Context) => Ok(Self::Context),
            Ok(InlineContentKind::Subagent) => Ok(Self::Subagent),
            Ok(InlineContentKind::Tool) => Ok(Self::Tool),
            _ => Err(CliError::Content(MALFORMED)),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Context => "context",
            Self::Subagent => "subagent",
            Self::Tool => "tool",
        }
    }
}

/// Arguments of `fleet admin inline show`.
#[derive(Debug, clap::Args)]
pub struct ShowArgs {
    /// The owner's username.
    pub owner: String,
    /// The Profile name.
    pub profile: String,
    /// Show only items of this kind.
    #[arg(long, value_enum)]
    pub kind: Option<Kind>,
    /// Show only the item with this name; needs `--kind`.
    #[arg(long, requires = "kind")]
    pub name: Option<String>,
}

/// Checks a `show` argument. The value is never echoed.
fn argument(raw: &str) -> Result<(), CliError> {
    if raw.is_empty() || raw.len() > MAX_ARG_BYTES || raw.chars().any(fleet_core::text::is_hostile)
    {
        return Err(CliError::Usage(BAD_ARGUMENT.into()));
    }
    Ok(())
}

/// Checks the `show` arguments before connecting.
///
/// # Errors
///
/// Returns [`CliError::Usage`] with [`BAD_ARGUMENT`] for an owner, Profile or item name that is
/// empty, longer than [`MAX_ARG_BYTES`] or holds a hostile character.
pub fn check(action: &InlineAction) -> Result<(), CliError> {
    if let InlineAction::Show(args) = action {
        argument(&args.owner)?;
        argument(&args.profile)?;
        if let Some(name) = &args.name {
            argument(name)?;
        }
    }
    Ok(())
}

fn refusal(code: Code) -> CliError {
    match code {
        Code::ResourceExhausted | Code::OutOfRange => CliError::Content(REPLY_OVERSIZED),
        Code::PermissionDenied => CliError::Refused(ADMIN_ONLY),
        Code::DataLoss => CliError::Refused(DATA_LOSS),
        Code::Unavailable => CliError::Refused(UNAVAILABLE),
        Code::Unauthenticated => CliError::Refused(UNAUTHENTICATED),
        Code::InvalidArgument => CliError::Refused(REJECTED),
        _ => CliError::Refused(FAILED),
    }
}

/// Checks one Profile entry: every kind known, and with bodies asked for and not withheld,
/// every file carries a body of exactly its size.
fn checked(entry: &InlineProfileContent, bodies: bool) -> Result<(), CliError> {
    for item in &entry.items {
        Kind::from_wire(item.kind)?;
        for file in &item.files {
            let want_body = bodies && !entry.bodies_withheld;
            match (&file.body, want_body) {
                (Some(body), true) if u64::try_from(body.len()).ok() == Some(file.size) => {}
                (None, false) => {}
                _ => return Err(CliError::Content(MALFORMED)),
            }
        }
    }
    Ok(())
}

/// Requests pages until the token is empty or `visit` returns `true`. Returns whether `visit`
/// stopped the loop.
async fn pages(
    client: &mut InlineClient,
    bodies: bool,
    mut visit: impl FnMut(&InlineProfileContent) -> bool,
) -> Result<bool, CliError> {
    let mut token = String::new();
    for _ in 0..MAX_INLINE_PAGES {
        let reply = client
            .list_inline_content(ListInlineContentRequest {
                limit: 0,
                page_token: token,
                include_bodies: bodies,
            })
            .await
            .map_err(|s| refusal(s.code()))?
            .into_inner();
        for entry in &reply.profiles {
            checked(entry, bodies)?;
            if visit(entry) {
                return Ok(true);
            }
        }
        if reply.next_page_token.is_empty() {
            return Ok(false);
        }
        token = reply.next_page_token;
    }
    Err(CliError::Content(PAGE_LIMIT))
}

fn summary(
    text: &mut String,
    scrub: &Scrub,
    entry: &InlineProfileContent,
    item: &InlineContentItem,
) {
    let Ok(kind) = Kind::from_wire(item.kind) else {
        return;
    };
    let _ = write!(
        text,
        "{}/{} v{} {} {}",
        scrub.ident(&entry.owner),
        scrub.ident(&entry.profile),
        entry.version,
        kind.as_str(),
        scrub.ident(&item.name),
    );
    if kind == Kind::Tool {
        let _ = write!(text, " version={}", scrub.ident(&item.version));
    } else {
        let bytes = item
            .files
            .iter()
            .fold(0_u64, |sum, file| sum.saturating_add(file.size));
        let _ = write!(text, " files={} bytes={bytes}", item.files.len());
    }
    if entry.bodies_withheld {
        text.push_str(" bodies-withheld");
    }
    text.push('\n');
}

/// `fleet admin inline list`: one line per inline item of every Profile, no bodies. Prints
/// [`NO_CONTENT`] when there is none and nothing on a refusal.
pub(crate) async fn list(
    client: &mut InlineClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let mut text = String::new();
    pages(client, false, |entry| {
        for item in &entry.items {
            summary(&mut text, scrub, entry, item);
        }
        false
    })
    .await?;
    if text.is_empty() {
        text = format!("{NO_CONTENT}\n");
    }
    out.write_all(text.as_bytes())?;
    Ok(())
}

fn selected(args: &ShowArgs, item: &InlineContentItem) -> bool {
    let Ok(kind) = Kind::from_wire(item.kind) else {
        return false;
    };
    args.kind.is_none_or(|want| want == kind)
        && args.name.as_deref().is_none_or(|want| want == item.name)
}

fn render(text: &mut String, scrub: &Scrub, entry: &InlineProfileContent, args: &ShowArgs) {
    let _ = writeln!(text, "owner: {}", scrub.ident(&entry.owner));
    let _ = writeln!(text, "profile: {}", scrub.ident(&entry.profile));
    let _ = writeln!(text, "version: {}", entry.version);
    let _ = writeln!(text, "hash: {}", scrub.ident(&entry.hash));
    if entry.bodies_withheld {
        text.push_str("bodies: withheld by the server, over its reply size cap\n");
    }
    text.push('\n');
    for item in entry.items.iter().filter(|item| selected(args, item)) {
        let Ok(kind) = Kind::from_wire(item.kind) else {
            continue;
        };
        let _ = write!(text, "[{}] {}", kind.as_str(), scrub.ident(&item.name));
        if kind == Kind::Tool {
            let _ = write!(text, " {}", scrub.ident(&item.version));
        }
        text.push('\n');
        for file in &item.files {
            let _ = writeln!(
                text,
                "--- {} ({} bytes)",
                scrub.ident(&file.path),
                file.size
            );
            match &file.body {
                Some(body) => {
                    text.push_str(&scrub.text(body));
                    if !text.ends_with('\n') {
                        text.push('\n');
                    }
                }
                None => text.push_str("(body withheld)\n"),
            }
        }
    }
}

/// `fleet admin inline show`: finds the Profile whose raw owner and name equal the arguments,
/// with bodies, and prints a header and the selected items with scrubbed bodies. Prints
/// nothing on a refusal.
pub(crate) async fn show(
    client: &mut InlineClient,
    scrub: &Scrub,
    args: &ShowArgs,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let mut found = None;
    pages(client, true, |entry| {
        let hit = entry.owner == args.owner && entry.profile == args.profile;
        if hit {
            found = Some(entry.clone());
        }
        hit
    })
    .await?;
    let entry = found.ok_or(CliError::Refused(NOT_FOUND))?;
    if !entry.items.iter().any(|item| selected(args, item)) {
        return Err(CliError::Refused(NOT_FOUND));
    }
    let mut text = String::new();
    render(&mut text, scrub, &entry, args);
    out.write_all(text.as_bytes())?;
    Ok(())
}
