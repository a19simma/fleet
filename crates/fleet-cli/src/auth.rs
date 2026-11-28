//! `fleet auth status`: which fleet user the configured token belongs to.
//!
//! Prints the server URL, the user, the capabilities, the credential kind, the token source
//! (`env`, `keychain` or `file`), the token expiry and the server version as `key<TAB>value`
//! lines, or one JSON object with `--json`. Every failure is a fixed
//! [`CliError::Refused`] text: no server message, no transport detail and no token reaches the
//! terminal.

use std::io::Write;

use crate::trace::TracedChannel;
use clap::Subcommand;
use fleet_proto::v1::fleet_identity_client::FleetIdentityClient;
use fleet_proto::v1::{AuthKind, WhoAmIReply, WhoAmIRequest};
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status};

use super::{Bearer, CliError, Scrub};
use crate::token_store::TokenSource;

/// A `FleetIdentity` client carrying the bearer token.
pub(crate) type IdentityClient = FleetIdentityClient<InterceptedService<TracedChannel, Bearer>>;

/// The note `fleet auth status` prints on stderr when the keychain is opted out.
pub const KEYCHAIN_IGNORED: &str =
    "fleet: note: FLEET_NO_KEYCHAIN is set, so the keychain is ignored";

/// The text for a missing, invalid or revoked token.
pub const NOT_SIGNED_IN: &str = "the server refused the token: it is invalid or revoked";

/// The text for a token the identity service does not accept.
pub const NOT_ACCEPTED: &str = "the server does not accept this kind of token here";

/// The text for a server that cannot be reached or that failed.
pub const UNREACHABLE: &str = "the server could not be reached or failed";

/// A `fleet auth` action.
#[derive(Debug, Subcommand)]
pub enum AuthAction {
    /// Show the user, capabilities and credential kind of the configured token.
    Status {
        /// Print one JSON object instead of the key and value lines.
        #[arg(long)]
        json: bool,
    },
    /// Sign in through your browser and store the token in the keychain or the token file.
    Login {
        /// Store the token in the token file only, with no keychain call. The variable
        /// `FLEET_NO_KEYCHAIN` (1, true or yes; 0, false, no or empty to opt in; any other
        /// value is an error) also makes every other command skip the keychain on reads.
        #[arg(long)]
        no_keychain: bool,
        /// Print a code to enter in a browser on any machine instead of opening one here.
        #[arg(long, conflicts_with = "loopback")]
        device: bool,
        /// Open a browser on this machine and fail when none opens.
        #[arg(long)]
        loopback: bool,
    },
    /// Revoke the stored token on the server and delete the keychain entry and the token file.
    Logout,
}

/// Maps a failed call to its fixed text.
pub(crate) fn refusal(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::Unauthenticated => NOT_SIGNED_IN,
        Code::PermissionDenied => NOT_ACCEPTED,
        _ => UNREACHABLE,
    })
}

const fn kind_name(kind: AuthKind) -> &'static str {
    match kind {
        AuthKind::SharedClientToken => "shared-client-token",
        AuthKind::ApiToken => "api-token",
        AuthKind::Session => "session",
        AuthKind::Unspecified => "unknown",
    }
}

/// Calls `WhoAmI` and prints the reply.
///
/// # Errors
/// [`CliError::Refused`] with a fixed text for any failed call; [`CliError::Io`] when writing
/// fails.
pub(crate) async fn status(
    client: &mut IdentityClient,
    server: &str,
    scrub: &Scrub,
    json: bool,
    source: TokenSource,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .who_am_i(WhoAmIRequest {})
        .await
        .map_err(|status| refusal(&status))?
        .into_inner();
    render(&reply, server, scrub, (json, source), out)
}

fn render(
    reply: &WhoAmIReply,
    server: &str,
    scrub: &Scrub,
    (json, source): (bool, TokenSource),
    out: &mut impl Write,
) -> Result<(), CliError> {
    let kind = kind_name(reply.auth_kind());
    let capabilities: Vec<String> = reply
        .capabilities
        .iter()
        .map(|name| scrub.ident(name))
        .collect();
    let username = scrub.ident(&reply.username);
    let version = scrub.ident(&reply.server_version);
    let server = scrub.ident(server);
    let token = (reply.auth_kind() == AuthKind::ApiToken).then(|| {
        (
            reply.token_id,
            scrub.ident(&reply.token_label),
            scrub.ident(&reply.token_created_at),
            Some(scrub.ident(&reply.token_expires_at)).filter(|expires| !expires.is_empty()),
        )
    });
    if json {
        let value = serde_json::json!({
            "server": server,
            "user_id": reply.user_id,
            "username": username,
            "admin": reply.is_admin,
            "capabilities": capabilities,
            "credential": kind,
            "token_source": source.name(),
            "token": token.as_ref().map(|(id, label, created, expires)| serde_json::json!({
                "id": id,
                "label": label,
                "created_at": created,
                "expires_at": expires,
            })),
            "server_version": version,
        });
        writeln!(out, "{value}")?;
        return Ok(());
    }
    writeln!(out, "server\t{server}")?;
    writeln!(out, "user_id\t{}", reply.user_id)?;
    writeln!(out, "username\t{username}")?;
    writeln!(out, "admin\t{}", if reply.is_admin { "yes" } else { "no" })?;
    writeln!(out, "capabilities\t{}", capabilities.join(","))?;
    writeln!(out, "credential\t{kind}")?;
    writeln!(out, "token_source\t{source}")?;
    if let Some((id, label, created, expires)) = token {
        writeln!(out, "token_id\t{id}")?;
        writeln!(out, "token_label\t{label}")?;
        writeln!(out, "token_created\t{created}")?;
        writeln!(
            out,
            "token_expires\t{}",
            expires.as_deref().unwrap_or("never")
        )?;
    }
    writeln!(out, "server_version\t{version}")?;
    Ok(())
}
