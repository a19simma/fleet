//! `fleet box add|status|logins` for a User's own Managed Box (ADR-0093) and `fleet box
//! create|delete|list` for admin control (ADR-0088).
//!
//! Every server-supplied field prints through [`Scrub`]. A refusal prints fixed text and never a
//! server message or an input. `add` and `status` need a per-user API token. The admin actions
//! need an admin API token. The static client token names no person and is refused by the
//! server.

use std::io::Write;

use clap::Subcommand;
use fleet_core::LoginName;
use fleet_core::stamp::utc_stamp;
use fleet_proto::v1::fleet_logins_client::FleetLoginsClient;
use fleet_proto::v1::fleet_managed_boxes_client::FleetManagedBoxesClient;
use fleet_proto::v1::fleet_my_box_client::FleetMyBoxClient;
use fleet_proto::v1::{
    AddMyBoxRequest, ClaudeLoginInfo, CreateManagedBoxRequest, DeleteManagedBoxRequest,
    GetMyBoxRequest, ListLoginsRequest, ListManagedBoxesRequest, LoginState, ManagedBoxInfo,
    MyBoxInfo,
};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::{Code, Status};

use super::{Bearer, CliError, Scrub};

/// A `FleetManagedBoxes` client carrying the bearer token.
pub(crate) type ManagedBoxesClient = FleetManagedBoxesClient<InterceptedService<Channel, Bearer>>;

/// A `FleetMyBox` client carrying the bearer token.
pub(crate) type MyBoxClient = FleetMyBoxClient<InterceptedService<Channel, Bearer>>;

/// A `FleetLogins` client carrying the bearer token.
pub(crate) type LoginsClient = FleetLoginsClient<InterceptedService<Channel, Bearer>>;

const LOGINS_HEADER: &str = "name\tstate\tchecked\texpires";

const HEADER: &str = "id\tname\tuser\tstate\tcreated\tready\tlast_activity\tretired";

/// A `fleet box` action.
#[derive(Debug, Subcommand)]
pub enum BoxAction {
    /// Add your own box. Prints its name and state. Needs a per-user API token.
    Add,
    /// Show your own box: its name and state. Needs a per-user API token.
    Status,
    /// Guided setup of your box: add it, sign in to Claude in its shell and run a smoke Job.
    /// Safe to re-run: it does only what is missing. Needs a per-user API token.
    Setup {
        /// Skip the smoke Job at the end.
        #[arg(long)]
        no_smoke: bool,
        /// Sign in to this Claude login, adding it when it does not exist.
        #[arg(long, value_name = "NAME", allow_hyphen_values = true)]
        login: Option<String>,
        /// Repository URL for the smoke Job. Without it the first registered repository is used.
        #[arg(long, value_name = "URL")]
        repo: Option<String>,
        /// Ref the smoke Job branches from.
        #[arg(
            long,
            value_name = "REF",
            default_value = "main",
            allow_hyphen_values = true
        )]
        base: String,
    },
    /// List your Claude logins: name, state, last check and expiry. Needs a per-user API token.
    Logins,
    /// Start a box for a user. Needs an admin token.
    Create {
        /// The user's numeric id.
        #[arg(long = "for", value_name = "USER", allow_hyphen_values = true)]
        user: String,
    },
    /// Stop a box and revoke its tokens. The home volume stays.
    Delete {
        /// Box id, as listed.
        #[arg(allow_hyphen_values = true)]
        id: String,
    },
    /// List the most recent boxes: id, name, user, state, times and retire reason.
    List,
}

pub(crate) fn refuse_own(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required to manage your box",
        Code::FailedPrecondition => "managed boxes are off on this server",
        Code::NotFound => "you have no box, run: fleet box add",
        Code::ResourceExhausted => "no free box slot, or too many adds, try again later",
        Code::Aborted => "another box operation is running, retry",
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server or the cluster is unavailable",
        _ => "the request failed",
    })
}

pub(crate) fn refuse_logins(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required to list your logins",
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server is unavailable",
        _ => "the request failed",
    })
}

const MANY_LOGINS: &str = "you have several Claude logins, choose one with --login <name>";
const BAD_LOGIN_NAME: &str = "login name is invalid";

/// Which Claude login a submit names, decided before any request goes out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoginChoice {
    /// The Job carries no login.
    Skip,
    /// The User's only login, found with `ListLogins`.
    Only,
    /// The login the User named, already checked against the name rule.
    Named(LoginName),
}

impl LoginChoice {
    /// Reads the `--login` and `--no-login` flags of a submit.
    ///
    /// A Job for an agent other than Claude never gets a login.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] with fixed text when the name breaks the [`LoginName`] rule.
    pub(crate) fn from_flags(
        login: Option<&str>,
        no_login: bool,
        agent: Option<&str>,
    ) -> Result<Self, CliError> {
        if no_login || agent.is_some_and(|agent| agent != "claude") {
            return Ok(Self::Skip);
        }
        login.map_or(Ok(Self::Only), |raw| {
            LoginName::new(raw)
                .map(Self::Named)
                .map_err(|_| CliError::Usage(BAD_LOGIN_NAME.into()))
        })
    }
}

fn only_login(logins: &[ClaudeLoginInfo]) -> Result<String, CliError> {
    match logins {
        [] => Ok(String::new()),
        [only] => Ok(only.name.clone()),
        _ => Err(CliError::Refused(MANY_LOGINS)),
    }
}

/// The `claude_login` field of a submit. Empty means no login.
///
/// A User with no login, and a server that cannot list logins for this token (`UNIMPLEMENTED`
/// from an older server, `PERMISSION_DENIED` for the shared client token, `NOT_FOUND` or
/// `FAILED_PRECONDITION` without a box), leave the Job with no login: the submit is the one
/// made before logins existed.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text when the User has several logins and chose
/// none, and the refusal of [`logins`] for any other server error.
pub(crate) async fn submit_login(
    client: &mut LoginsClient,
    choice: &LoginChoice,
) -> Result<String, CliError> {
    match choice {
        LoginChoice::Skip => Ok(String::new()),
        LoginChoice::Named(name) => Ok(name.as_str().to_owned()),
        LoginChoice::Only => match client.list_logins(ListLoginsRequest {}).await {
            Ok(reply) => only_login(&reply.into_inner().logins),
            Err(status)
                if matches!(
                    status.code(),
                    Code::Unimplemented
                        | Code::PermissionDenied
                        | Code::NotFound
                        | Code::FailedPrecondition
                ) =>
            {
                Ok(String::new())
            }
            Err(status) => Err(refuse_logins(&status)),
        },
    }
}

fn stamp_ms(ms: Option<u64>) -> String {
    ms.map_or_else(|| "-".to_owned(), utc_stamp)
}

fn state_name(info: &ClaudeLoginInfo) -> &'static str {
    match LoginState::try_from(info.state) {
        Ok(LoginState::Pending) => "pending",
        Ok(LoginState::Ready) => "ready",
        Ok(LoginState::AuthFailed) => "auth_failed",
        _ => "unknown",
    }
}

fn login_row(scrub: &Scrub, info: &ClaudeLoginInfo) -> String {
    format!(
        "{}\t{}\t{}\t{}",
        scrub.ident(&info.name),
        state_name(info),
        stamp_ms(info.last_checked_at_ms),
        stamp_ms(info.expires_at_ms),
    )
}

/// Prints the header and one line per Claude login of the caller. A login that is `auth_failed`
/// or past its expiry needs a new sign-in in the box shell.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn logins(
    client: &mut LoginsClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .list_logins(ListLoginsRequest {})
        .await
        .map_err(|s| refuse_logins(&s))?
        .into_inner();
    writeln!(out, "{LOGINS_HEADER}")?;
    for info in &reply.logins {
        writeln!(out, "{}", login_row(scrub, info))?;
    }
    Ok(())
}

fn refuse(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "an admin API token is required to manage boxes",
        Code::FailedPrecondition => "managed boxes are off on this server",
        Code::InvalidArgument => "the server refused the id",
        Code::NotFound => "no such user or box",
        Code::AlreadyExists => "the user already has a box",
        Code::ResourceExhausted => "no free box slot",
        Code::Aborted => "another box operation is running, retry",
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server or the cluster is unavailable",
        _ => "the request failed",
    })
}

/// Checks a user or box id before any request.
///
/// # Errors
///
/// Returns [`CliError::Usage`] naming `what` unless the text is plain digits that fit a positive
/// `i64`. The message never repeats the value.
pub(crate) fn parse_id(what: &str, text: &str) -> Result<u64, CliError> {
    Some(text)
        .filter(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .and_then(|id| u64::try_from(id).ok())
        .ok_or_else(|| CliError::Usage(format!("{what}: a positive whole number")))
}

fn own_row(scrub: &Scrub, info: &MyBoxInfo) -> String {
    format!("{}\t{}", scrub.ident(&info.name), scrub.ident(&info.state))
}

/// Adds the caller's box and prints its name and state. When the caller already has a box it
/// prints that box and succeeds, so a re-run is harmless.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn add(
    client: &mut MyBoxClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    match client.add_my_box(AddMyBoxRequest {}).await {
        Ok(reply) => writeln!(out, "{}", own_row(scrub, &reply.into_inner()))?,
        Err(status) if status.code() == Code::AlreadyExists => {
            let info = client
                .get_my_box(GetMyBoxRequest {})
                .await
                .map_err(|s| refuse_own(&s))?
                .into_inner();
            writeln!(
                out,
                "you already have box {} ({})",
                scrub.ident(&info.name),
                scrub.ident(&info.state)
            )?;
        }
        Err(status) => return Err(refuse_own(&status)),
    }
    Ok(())
}

/// Prints the caller's box name and state.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn status(
    client: &mut MyBoxClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let info = client
        .get_my_box(GetMyBoxRequest {})
        .await
        .map_err(|s| refuse_own(&s))?
        .into_inner();
    writeln!(out, "{}", own_row(scrub, &info))?;
    Ok(())
}

fn row(scrub: &Scrub, info: &ManagedBoxInfo) -> String {
    let optional = |value: &Option<String>| {
        value
            .as_deref()
            .map_or_else(|| "-".to_owned(), |v| scrub.ident(v))
    };
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        info.id,
        scrub.ident(&info.name),
        info.owner_user_id,
        scrub.ident(&info.state),
        scrub.ident(&info.created_at),
        optional(&info.ready_at),
        scrub.ident(&info.last_activity_at),
        optional(&info.retire_reason),
    )
}

/// Creates the user's box and prints its row.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn create(
    client: &mut ManagedBoxesClient,
    scrub: &Scrub,
    user_id: u64,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let info = client
        .create_managed_box(CreateManagedBoxRequest { user_id })
        .await
        .map_err(|s| refuse(&s))?
        .into_inner();
    writeln!(out, "{}", row(scrub, &info))?;
    Ok(())
}

/// Deletes the box and prints its final row.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn delete(
    client: &mut ManagedBoxesClient,
    scrub: &Scrub,
    id: u64,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let info = client
        .delete_managed_box(DeleteManagedBoxRequest { id })
        .await
        .map_err(|s| refuse(&s))?
        .into_inner();
    writeln!(out, "{}", row(scrub, &info))?;
    Ok(())
}

/// Prints the header and one line per box.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn list(
    client: &mut ManagedBoxesClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .list_managed_boxes(ListManagedBoxesRequest {})
        .await
        .map_err(|s| refuse(&s))?
        .into_inner();
    writeln!(out, "{HEADER}")?;
    for info in &reply.boxes {
        writeln!(out, "{}", row(scrub, info))?;
    }
    Ok(())
}

#[cfg(test)]
mod login_choice_tests {
    //! The default login choice on `fleet submit`.

    use super::*;

    fn info(name: &str) -> ClaudeLoginInfo {
        ClaudeLoginInfo {
            name: name.to_owned(),
            ..ClaudeLoginInfo::default()
        }
    }

    #[test]
    fn the_default_login_is_empty_with_none_and_refused_with_several() {
        assert_eq!(only_login(&[]).ok().as_deref(), Some(""));
        assert!(matches!(
            only_login(&[info("work"), info("home")]),
            Err(CliError::Refused(MANY_LOGINS))
        ));
        assert_eq!(only_login(&[info("work")]).ok().as_deref(), Some("work"));
    }
}
