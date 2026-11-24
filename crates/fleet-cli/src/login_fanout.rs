//! `fleet box logins mode` and `fleet box logins fanout status` for the interactive login
//! fan-out (ADR-0121).
//!
//! Both need a per-user API token. Every server-supplied field prints through [`Scrub`] and a
//! refusal prints fixed text. The commands show modes, expiries and counts. The server holds no
//! credential to show, so none can print.

use std::io::Write;

use clap::{Subcommand, ValueEnum};
use fleet_core::LoginName;
use fleet_core::stamp::utc_stamp;
use fleet_proto::v1::{FanoutMode, ListLoginFanoutRequest, LoginFanoutInfo, SetLoginModeRequest};
use tonic::{Code, Status};

use super::box_cmd::{LoginsClient, refuse_logins};
use super::{CliError, Scrub};

const STATUS_HEADER: &str = "login\tmode\tlogin_box\texpires\tfailures";
const TARGET_HEADER: &str = "  box\texpires\tlast_push";
const BAD_NAME: &str = "login name: a-z, 0-9 and hyphen, at most 32 characters";

/// How a login's credential reaches the owner's other boxes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LoginMode {
    /// A setup token in each box.
    SetupToken,
    /// The interactive sign-in, derived on the login box and pushed to the others.
    InteractiveFanout,
}

impl LoginMode {
    const fn wire(self) -> FanoutMode {
        match self {
            Self::SetupToken => FanoutMode::SetupToken,
            Self::InteractiveFanout => FanoutMode::InteractiveFanout,
        }
    }
}

/// A `fleet box logins fanout` action.
#[derive(Debug, Subcommand)]
pub enum FanoutAction {
    /// Show each login's mode, the expiry of its token on each box, the last push and the
    /// failure count.
    Status,
}

fn refuse_mode(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required to set a login mode",
        Code::NotFound => "you have no login of that name, list yours with: fleet box logins",
        Code::InvalidArgument => "the server refused the login name or mode",
        Code::FailedPrecondition => {
            "interactive fan-out is off on this server, or the login is not on a managed box"
        }
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server is unavailable",
        _ => "the request failed",
    })
}

fn mode_name(info: &LoginFanoutInfo) -> &'static str {
    match FanoutMode::try_from(info.mode) {
        Ok(FanoutMode::InteractiveFanout) => "interactive-fanout",
        _ => "setup-token",
    }
}

fn stamp_ms(ms: Option<u64>) -> String {
    ms.map_or_else(|| "-".to_owned(), utc_stamp)
}

/// Sets the mode of the caller's login `name` and prints the result.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a name that is not a [`LoginName`], [`CliError::Refused`] with
/// fixed text for a server refusal, and [`CliError::Io`] when writing fails.
pub(crate) async fn set_mode(
    client: &mut LoginsClient,
    scrub: &Scrub,
    name: &str,
    mode: LoginMode,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let name = LoginName::new(name).map_err(|_| CliError::Usage(BAD_NAME.to_owned()))?;
    client
        .set_login_mode(SetLoginModeRequest {
            name: name.as_str().to_owned(),
            mode: mode.wire().into(),
        })
        .await
        .map_err(|s| refuse_mode(&s))?;
    writeln!(
        out,
        "login {} is in {} mode",
        scrub.ident(name.as_str()),
        match mode {
            LoginMode::SetupToken => "setup-token",
            LoginMode::InteractiveFanout => "interactive-fanout",
        }
    )?;
    Ok(())
}

/// Prints one line per login, and under an interactive-fanout login one line per box it reached.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn status(
    client: &mut LoginsClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .list_login_fanout(ListLoginFanoutRequest {})
        .await
        .map_err(|s| refuse_logins(&s))?
        .into_inner();
    writeln!(out, "{STATUS_HEADER}")?;
    for info in &reply.logins {
        let login_box = Some(&info.login_box).filter(|name| !name.is_empty());
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            scrub.ident(&info.name),
            mode_name(info),
            login_box.map_or_else(|| "-".to_owned(), |name| scrub.ident(name)),
            stamp_ms(info.expires_at_ms),
            info.derive_failures,
        )?;
        if !info.targets.is_empty() {
            writeln!(out, "{TARGET_HEADER}")?;
        }
        for target in &info.targets {
            writeln!(
                out,
                "  {}\t{}\t{}",
                scrub.ident(&target.r#box),
                stamp_ms(Some(target.expires_at_ms)),
                stamp_ms(Some(target.pushed_at_ms)),
            )?;
        }
    }
    Ok(())
}
