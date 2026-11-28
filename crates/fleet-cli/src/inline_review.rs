//! `fleet admin inline list` and `fleet admin inline show`: admin review of the inline content
//! of every Profile with `FleetProfiles.ListInlineContent` (ADR-0078).
//!
//! Each request asks for [`PAGE_SIZE`] Profiles and the command follows page tokens until one
//! comes back empty, for at most [`MAX_INLINE_PAGES`] requests per pass; a short or empty page
//! does not end the loop. Each reply is decoded under [`fleet_proto::MAX_INLINE_REPLY_BYTES`].
//! Only an entry the command prints is checked: an unknown item kind, a missing body, a body
//! whose length differs from its size, or items on an entry flagged unreadable refuse it.
//! `list` streams: it writes each page once that page passed, and at the page cap it writes
//! [`TRUNCATED`] and exits with [`PAGE_LIMIT`]. `show` takes two passes: one without bodies to
//! find the page holding the Profile, then one with bodies from that page's token. Every
//! server string goes through [`Scrub`] before printing: one-line fields with
//! [`Scrub::ident`] and bodies with [`Scrub::text`]. Server failures map to fixed messages
//! that echo no server text or client input.

use std::fmt::Write as _;
use std::io::Write;

use crate::trace::TracedChannel;
use fleet_proto::v1::fleet_profiles_client::FleetProfilesClient;
use fleet_proto::v1::{
    InlineContentItem, InlineContentKind, InlineProfileContent, ListInlineContentReply,
    ListInlineContentRequest,
};
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status};

use crate::profile_sync::UNAUTHENTICATED;
use crate::{Bearer, CliError, Scrub};

/// The client for the inline review RPC.
pub type InlineClient = FleetProfilesClient<InterceptedService<TracedChannel, Bearer>>;

/// Most `ListInlineContent` requests one pass sends.
pub const MAX_INLINE_PAGES: usize = 64;

/// Profiles asked for per `ListInlineContent` request: the server's page cap.
pub const PAGE_SIZE: u32 = 50;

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
/// Exit 5: a reply exceeds [`fleet_proto::MAX_INLINE_REPLY_BYTES`].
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
/// The line `list` prints after the rows it read when the server still had pages at the cap.
pub const TRUNCATED: &str = "(truncated: the server has more pages than the inline content limit)";
/// Printed for a Profile whose stored content the server could not decode.
pub const UNREADABLE: &str = "unreadable on the server";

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

/// Checks one Profile entry: every kind known, an unreadable entry without items, and with
/// bodies asked for and not withheld, every file carries a body of exactly its size.
fn checked(entry: &InlineProfileContent, bodies: bool) -> Result<(), CliError> {
    if entry.unreadable && !entry.items.is_empty() {
        return Err(CliError::Content(MALFORMED));
    }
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

/// One page of `ListInlineContent`: the seam between the commands and the RPC.
pub trait InlinePages {
    /// Sends one request and returns the reply.
    fn page(
        &mut self,
        request: ListInlineContentRequest,
    ) -> impl Future<Output = Result<ListInlineContentReply, Status>>;
}

impl InlinePages for InlineClient {
    async fn page(
        &mut self,
        request: ListInlineContentRequest,
    ) -> Result<ListInlineContentReply, Status> {
        self.list_inline_content(request)
            .await
            .map(tonic::Response::into_inner)
    }
}

async fn fetch(
    source: &mut impl InlinePages,
    token: &str,
    bodies: bool,
) -> Result<ListInlineContentReply, CliError> {
    source
        .page(ListInlineContentRequest {
            limit: PAGE_SIZE,
            page_token: token.to_owned(),
            include_bodies: bodies,
        })
        .await
        .map_err(|s| refusal(s.code()))
}

/// Requests pages from `token` until one holds the Profile `args` names, for at most
/// `max_pages` requests. Returns the token of that page and the checked entry.
async fn find(
    source: &mut impl InlinePages,
    args: &ShowArgs,
    bodies: bool,
    mut token: String,
    max_pages: usize,
) -> Result<(String, InlineProfileContent), CliError> {
    for _ in 0..max_pages {
        let reply = fetch(source, &token, bodies).await?;
        if let Some(entry) = reply
            .profiles
            .into_iter()
            .find(|entry| entry.owner == args.owner && entry.profile == args.profile)
        {
            checked(&entry, bodies)?;
            return Ok((token, entry));
        }
        if reply.next_page_token.is_empty() {
            return Err(CliError::Refused(NOT_FOUND));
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

/// `fleet admin inline list` under [`MAX_INLINE_PAGES`].
pub(crate) async fn list(
    client: &mut InlineClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    list_with(client, scrub, out, MAX_INLINE_PAGES).await
}

/// `fleet admin inline list` under a page cap.
///
/// Prints one line per inline item of every Profile, no bodies, and one [`UNREADABLE`] line
/// per Profile the server could not decode. Writes each page once it passed, [`NO_CONTENT`] when there is none, and [`TRUNCATED`] after `max_pages` pages that
/// still had a next token.
///
/// # Errors
///
/// [`CliError::Content`] with [`PAGE_LIMIT`] at the page cap, after the rows and
/// [`TRUNCATED`]; a refusal of a page after the pages before it were written.
pub async fn list_with(
    source: &mut impl InlinePages,
    scrub: &Scrub,
    out: &mut impl Write,
    max_pages: usize,
) -> Result<(), CliError> {
    let mut token = String::new();
    let mut written = false;
    for _ in 0..max_pages {
        let reply = fetch(source, &token, false).await?;
        let mut text = String::new();
        for entry in &reply.profiles {
            checked(entry, false)?;
            if entry.unreadable {
                let _ = writeln!(
                    text,
                    "{}/{} v{} {UNREADABLE}",
                    scrub.ident(&entry.owner),
                    scrub.ident(&entry.profile),
                    entry.version,
                );
            }
            for item in &entry.items {
                summary(&mut text, scrub, entry, item);
            }
        }
        written |= !text.is_empty();
        out.write_all(text.as_bytes())?;
        if reply.next_page_token.is_empty() {
            if !written {
                writeln!(out, "{NO_CONTENT}")?;
            }
            return Ok(());
        }
        token = reply.next_page_token;
    }
    writeln!(out, "{TRUNCATED}")?;
    Err(CliError::Content(PAGE_LIMIT))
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
    if entry.unreadable {
        let _ = writeln!(text, "content: {UNREADABLE}");
    }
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

/// `fleet admin inline show` under [`MAX_INLINE_PAGES`] per pass.
pub(crate) async fn show(
    client: &mut InlineClient,
    scrub: &Scrub,
    args: &ShowArgs,
    out: &mut impl Write,
) -> Result<(), CliError> {
    show_with(client, scrub, args, out, MAX_INLINE_PAGES).await
}

/// `fleet admin inline show` under a page cap per pass.
///
/// Finds the Profile whose raw owner and name equal the arguments, first without bodies and then with bodies from the page that held it, and prints a header
/// and the selected items with scrubbed bodies. A Profile the server could not decode prints
/// its header and [`UNREADABLE`]. Prints nothing on a refusal.
///
/// # Errors
///
/// [`CliError::Refused`] with [`NOT_FOUND`] when no Profile or item matches,
/// [`CliError::Content`] with [`PAGE_LIMIT`] when a pass runs past `max_pages`, and the fixed
/// refusals of the RPC.
pub async fn show_with(
    source: &mut impl InlinePages,
    scrub: &Scrub,
    args: &ShowArgs,
    out: &mut impl Write,
    max_pages: usize,
) -> Result<(), CliError> {
    let (start, _) = find(source, args, false, String::new(), max_pages).await?;
    let (_, entry) = find(source, args, true, start, max_pages).await?;
    if !entry.unreadable && !entry.items.iter().any(|item| selected(args, item)) {
        return Err(CliError::Refused(NOT_FOUND));
    }
    let mut text = String::new();
    render(&mut text, scrub, &entry, args);
    out.write_all(text.as_bytes())?;
    Ok(())
}
