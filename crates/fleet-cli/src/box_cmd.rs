//! `fleet box add|status|logins|backup|restore` for a User's own Managed Box (ADR-0093) and `fleet box
//! create|delete|list` for admin control (ADR-0088).
//!
//! Every server-supplied field prints through [`Scrub`]. A refusal prints fixed text and never a
//! server message or an input. `add` and `status` need a per-user API token. The admin actions
//! need an admin API token. The static client token names no person and is refused by the
//! server.

use std::io::Write;

use crate::trace::TracedChannel;
use clap::Subcommand;
use fleet_core::LoginName;
use fleet_core::stamp::utc_stamp;
use fleet_proto::v1::fleet_logins_client::FleetLoginsClient;
use fleet_proto::v1::fleet_managed_boxes_client::FleetManagedBoxesClient;
use fleet_proto::v1::fleet_my_box_client::FleetMyBoxClient;
use fleet_proto::v1::{
    AddMyBoxRequest, ClaudeLoginInfo, CreateManagedBoxRequest, DeleteManagedBoxRequest, Job,
    ListLoginsReply, ListLoginsRequest, ListManagedBoxesRequest, ListMyBoxesRequest, LoginState,
    ManagedBoxInfo, MyBoxInfo, PlanLoginRemovalRequest, RemoveLoginRequest,
};
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status};

use super::{Bearer, CliError, Scrub};

/// A `FleetManagedBoxes` client carrying the bearer token.
pub(crate) type ManagedBoxesClient =
    FleetManagedBoxesClient<InterceptedService<TracedChannel, Bearer>>;

/// A `FleetMyBox` client carrying the bearer token.
pub(crate) type MyBoxClient = FleetMyBoxClient<InterceptedService<TracedChannel, Bearer>>;

/// A `FleetLogins` client carrying the bearer token.
pub(crate) type LoginsClient = FleetLoginsClient<InterceptedService<TracedChannel, Bearer>>;

const LOGINS_HEADER: &str =
    "name\tstate\tchecked\texpires\tactive\tjobs_24h\ttokens_24h\tcost_24h_usd";

const HEADER: &str = "id\tname\tuser\tstate\tcreated\tready\tlast_activity\tretired";

/// A `fleet box logins` action.
#[derive(Debug, Subcommand)]
pub enum LoginsAction {
    /// Delete one of your Claude logins: its directory on every box that holds it, then the
    /// server row. Lists the boxes and deletes only with `--yes`. A box that is offline, busy or
    /// an Own Box keeps its files, and then the login stays closed to new jobs until a re-run
    /// succeeds; `--force` removes the row anyway and leaves those files in place. Backups stay;
    /// purge them with `fleet box backup purge`. Deleting files is not a secure erase: revoke
    /// the token at the provider.
    Remove {
        /// Login name, as listed.
        #[arg(allow_hyphen_values = true)]
        name: String,
        /// Confirm the deletion.
        #[arg(long)]
        yes: bool,
        /// Remove the server row although a box could not delete its files. Needs `--yes`.
        #[arg(long, requires = "yes")]
        force: bool,
    },
    /// Set how one of your logins reaches your other boxes: `setup-token`, or
    /// `interactive-fanout` for the interactive sign-in pushed from its box (ADR-0121).
    SetMode {
        /// Login name, as listed.
        #[arg(allow_hyphen_values = true)]
        name: String,
        /// The mode to set.
        #[arg(long, value_enum)]
        mode: crate::login_fanout::LoginMode,
    },
    /// Show or manage the interactive login fan-out.
    Fanout {
        /// What to do.
        #[command(subcommand)]
        action: crate::login_fanout::FanoutAction,
    },
}

/// A `fleet box` action.
#[derive(Debug, Subcommand)]
pub enum BoxAction {
    /// Add one of your boxes, up to three. Prints its name and state. Needs a per-user API token.
    Add {
        /// Name the box. Without it the box is named `sbx-` and six hex digits.
        #[arg(long, value_name = "NAME", allow_hyphen_values = true)]
        name: Option<String>,
    },
    /// Show your boxes, one line each: name and state. Needs a per-user API token.
    Status,
    /// Guided setup of your box: add it, sign in to Claude in its shell and run a smoke Job.
    /// Safe to re-run: it does only what is missing. Needs a per-user API token.
    Setup {
        /// Name the box when setup has to add it. Without it the box is named `sbx-` and six
        /// hex digits.
        #[arg(long, value_name = "NAME", allow_hyphen_values = true)]
        name: Option<String>,
        /// Set up this existing box. Needed when you have more than one box.
        #[arg(long = "box", value_name = "NAME", allow_hyphen_values = true)]
        box_name: Option<String>,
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
        /// Take the Claude setup token (from `claude setup-token`) from this environment
        /// variable instead of the interactive sign-in. The token is stored on the box only.
        /// Needs --login.
        #[arg(
            long,
            value_name = "VAR",
            requires = "login",
            conflicts_with = "token_stdin"
        )]
        token_env: Option<String>,
        /// Read the Claude setup token from standard input instead of the interactive sign-in.
        /// Needs --login.
        #[arg(long, requires = "login")]
        token_stdin: bool,
        /// Refused: a token on the command line leaks into shell history and process lists.
        #[arg(long, hide = true, value_name = "TOKEN", allow_hyphen_values = true)]
        token: Option<String>,
    },
    /// Add, list or remove a box you host yourself, named `own-<n>`. Needs a per-user API token.
    Own {
        /// What to do with an own box.
        #[command(subcommand)]
        action: crate::own_box::OwnBoxAction,
    },
    /// List your Claude logins: name, state, last check, expiry and the last day of use, or remove
    /// one. Needs a per-user API token.
    Logins {
        /// Without an action, list the logins.
        #[command(subcommand)]
        action: Option<LoginsAction>,
    },
    /// Show the latest facts of a box: image, resources and installed tools. Needs a per-user API
    /// token. Without a name, your only box; with several, name one. An admin may name any box.
    Facts {
        /// Box name, as listed.
        #[arg(allow_hyphen_values = true)]
        name: Option<String>,
        /// Print one JSON object instead of the table.
        #[arg(long)]
        json: bool,
    },
    /// Show the guest log a box shipped to the server. Needs a per-user API token. Without a name,
    /// your only box; with several, name one. An admin may name any box. With `--job`, the log
    /// tail attached to that failed job.
    Logs {
        /// Box name, as listed.
        #[arg(allow_hyphen_values = true)]
        name: Option<String>,
        /// Show the log tail attached to this job id.
        #[arg(long)]
        job: Option<String>,
        /// Only lines received within this long ago, such as 45s, 90m, 24h or 7d.
        #[arg(long)]
        since: Option<String>,
        /// Only lines of this unit.
        #[arg(long, value_enum)]
        unit: Option<crate::box_log::LogUnit>,
    },
    /// Back up the Claude login files of a box to the server, or list or purge the backups. Needs
    /// a per-user API token. Without a name, your only box. A box named `list` or `purge` cannot
    /// be given by name here.
    #[command(args_conflicts_with_subcommands = true)]
    Backup {
        /// Box name, as listed.
        #[arg(allow_hyphen_values = true)]
        name: Option<String>,
        /// Without an action, take a backup.
        #[command(subcommand)]
        action: Option<crate::box_backup::BackupAction>,
    },
    /// Restore a stored backup of the Claude login files into a box. Needs a per-user API token.
    /// Without a name, your only box. The box must be ready, with no running Job and no open
    /// shell.
    Restore {
        /// Box name, as listed.
        #[arg(allow_hyphen_values = true)]
        name: Option<String>,
        /// The backup to restore: `latest` (the newest backup of this box, the default), an id
        /// from `fleet box backup list`, or `latest-any` (the newest across all your boxes).
        #[arg(
            long,
            value_name = "latest|ID|latest-any",
            default_value = "latest",
            allow_hyphen_values = true
        )]
        from: String,
        /// Confirm a restore of a backup that may come from another box.
        #[arg(long)]
        yes: bool,
    },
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

const NO_BOX: &str = "you have no box, run: fleet box add";

pub(crate) fn refuse_own(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::AlreadyExists if status.message() == fleet_core::BOX_CAP_TEXT => {
            "you already have the most boxes allowed (3)"
        }
        Code::AlreadyExists => fleet_core::NAME_TAKEN_TEXT,
        Code::PermissionDenied => "a per-user API token is required to manage your box",
        Code::FailedPrecondition => "managed boxes are off on this server",
        Code::NotFound => NO_BOX,
        Code::InvalidArgument => fleet_core::BAD_CUSTOM_NAME_TEXT,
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

const NO_READY_LOGIN: &str = "none of your Claude logins is ready, sign in with: fleet box setup";
const LOGIN_LIST_FAILED: &str = "could not read your Claude logins, try again";
const BAD_LOGIN_NAME: &str = "login name is invalid";
const LOGIN_NEEDS_CLAUDE: &str = "--login needs the claude agent";
const LOGIN_DROPPED: &str =
    "the server did not attach the login you named, the Job may run without it";

/// Which Claude login a submit names, decided before any request goes out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoginChoice {
    /// The Job carries no login.
    Skip,
    /// The login the server picks with `ListLogins` (ADR-0100).
    Default,
    /// The login the User named, already checked against the name rule.
    Named(LoginName),
}

impl LoginChoice {
    /// Reads the `--login` flag of a submit.
    ///
    /// A Job for an agent other than Claude never gets a login.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] with fixed text when the name breaks the [`LoginName`] rule,
    /// checked first, or when a login is named for an agent other than Claude.
    pub(crate) fn from_flags(login: Option<&str>, agent: Option<&str>) -> Result<Self, CliError> {
        let named = login
            .map(|raw| LoginName::new(raw).map_err(|_| CliError::Usage(BAD_LOGIN_NAME.into())))
            .transpose()?;
        let other_agent = agent.is_some_and(|agent| agent != "claude");
        if named.is_some() && other_agent {
            return Err(CliError::Usage(LOGIN_NEEDS_CLAUDE.into()));
        }
        if other_agent {
            return Ok(Self::Skip);
        }
        Ok(named.map_or(Self::Default, Self::Named))
    }
}

fn default_login(reply: &ListLoginsReply) -> Result<String, CliError> {
    match (&reply.default_login, reply.logins.is_empty()) {
        (_, true) => Ok(String::new()),
        (name, false) if name.is_empty() => Err(CliError::Refused(NO_READY_LOGIN)),
        (name, false) => Ok(name.clone()),
    }
}

fn login_list_failed(status: &Status) -> Result<String, CliError> {
    if status.code() == Code::Unimplemented {
        Ok(String::new())
    } else {
        Err(CliError::Refused(LOGIN_LIST_FAILED))
    }
}

/// Compares the login a submit named with the one the server recorded on the Job.
///
/// On a mismatch it writes the Job id and the cancel command to `warn` and refuses, because the
/// Job is already queued.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text when the Job's login differs from `requested`,
/// and [`CliError::Io`] when writing fails.
pub(crate) fn check_job_login(
    requested: &str,
    job: &Job,
    scrub: &Scrub,
    warn: &mut impl Write,
) -> Result<(), CliError> {
    if requested.is_empty() || job.claude_login == requested {
        return Ok(());
    }
    let id = scrub.job_id(&job.job_id);
    writeln!(warn, "{LOGIN_DROPPED}")?;
    writeln!(warn, "job: {id}")?;
    writeln!(warn, "cancel it with: fleet cancel {id}")?;
    Err(CliError::Refused(LOGIN_DROPPED))
}

/// The `claude_login` field of a submit. Empty means no login.
///
/// Only a server that does not know logins (`UNIMPLEMENTED` from an older server) leaves the Job
/// with no login: the submit is the one made before logins existed. Any other failure to list
/// refuses.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text when logins exist and none is ready, and when
/// the list fails for any reason but `UNIMPLEMENTED`.
pub(crate) async fn submit_login(
    client: &mut LoginsClient,
    choice: &LoginChoice,
) -> Result<String, CliError> {
    match choice {
        LoginChoice::Skip => Ok(String::new()),
        LoginChoice::Named(name) => Ok(name.as_str().to_owned()),
        LoginChoice::Default => match client.list_logins(ListLoginsRequest {}).await {
            Ok(reply) => default_login(&reply.into_inner()),
            Err(status) => login_list_failed(&status),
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
        Ok(LoginState::Unreadable) => "unreadable",
        _ => "unknown",
    }
}

fn login_row(scrub: &Scrub, info: &ClaudeLoginInfo) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.2}",
        scrub.ident(&info.name),
        state_name(info),
        stamp_ms(info.last_checked_at_ms),
        stamp_ms(info.expires_at_ms),
        info.active_jobs,
        info.jobs_24h,
        info.tokens_24h,
        info.cost_24h_usd,
    )
}

/// Prints the header and one line per Claude login of the caller. A login that is `auth_failed`,
/// `unreadable` or past its expiry needs a new sign-in in the box shell.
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

const BAD_REMOVE_NAME: &str = "login name: a-z, 0-9 and hyphen, at most 32 characters";

const OLD_CLI: &str = "this CLI is older than the server and sent no confirmation: upgrade the \
CLI, nothing was changed";

const NEEDS_YES_REMOVE: &str =
    "remove refused: this deletes the login files on the boxes listed above, run again with --yes";
const KEPT_BOXES: &str = "login kept and closed to new jobs: the boxes above could not delete \
it, run the command again when they are ready, or add --force to remove the row and leave their files";
const OLD_SERVER: &str = "server too old, upgrade it: it cannot plan a login removal, so nothing \
was changed";
const REMOVE_ABORTED: &str = "a job started during the removal, or another removal of this login \
is running: files may already be deleted on some boxes and the login stays, check it with: fleet \
box logins";
const REMOVE_STORE_LATE: &str = "the server store failed during the removal: files may already be \
deleted on some boxes, run the command again";
const FORCED_LEFTOVER: &str = "the login row is gone but the files stay on the boxes listed \
above: delete ~/.claude-logins/<name> there, or a sweep that still finds the directory lists the \
login again";
const AFTER_REMOVE: &str = "revoke the token at the provider: deleting files is not a secure \
erase, and per-box backups still hold the login until you purge them (fleet box backup list, \
fleet box backup purge)";

fn refuse_remove(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required to remove a login",
        Code::NotFound => "you have no login of that name, list yours with: fleet box logins",
        Code::InvalidArgument if status.message() == fleet_proto::ERR_LOGIN_CONFIRM_NEEDED => {
            OLD_CLI
        }
        Code::InvalidArgument => "the server refused the login name",
        Code::FailedPrecondition => "the login has queued or running jobs, remove nothing",
        Code::Aborted => REMOVE_ABORTED,
        Code::DataLoss => REMOVE_STORE_LATE,
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server is unavailable",
        _ => "the request failed",
    })
}

fn box_list(scrub: &Scrub, boxes: &[String]) -> String {
    if boxes.is_empty() {
        return "no box".to_owned();
    }
    boxes
        .iter()
        .map(|name| scrub.ident(name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Deletes the caller's login `name` on every box that holds it, then on the server.
///
/// The plan is its own read-only RPC: it names the boxes and changes nothing. A server that
/// answers it `UNIMPLEMENTED` predates the plan and is refused before any removal call. Without `yes`
/// the command prints the plan and refuses. With `yes` it sends `confirm`: the server closes the
/// login to new Jobs, deletes the directory on each ready managed box, then removes the row and
/// the fan-out state. A box that cannot delete (an Own Box, offline, busy) keeps its files and
/// the login stays closed until a re-run succeeds, or until `force` removes the row anyway.
/// Backups of the box stay.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a name that is not a [`LoginName`], [`CliError::Refused`] with
/// fixed text for a server refusal, an old server, a missing `yes` and a login some box kept, and
/// [`CliError::Io`] when writing fails.
pub(crate) async fn remove_login(
    client: &mut LoginsClient,
    scrub: &Scrub,
    name: &str,
    yes: bool,
    force: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let name = LoginName::new(name).map_err(|_| CliError::Usage(BAD_REMOVE_NAME.to_owned()))?;
    let shown = scrub.ident(name.as_str());
    let plan = client
        .plan_login_removal(PlanLoginRemovalRequest {
            name: name.as_str().to_owned(),
        })
        .await
        .map_err(|s| match s.code() {
            Code::Unimplemented => CliError::Refused(OLD_SERVER),
            _ => refuse_remove(&s),
        })?
        .into_inner();
    writeln!(
        out,
        "login {shown}: delete ~/.claude-logins/{shown} on {}",
        box_list(scrub, &plan.boxes)
    )?;
    if !yes {
        return Err(CliError::Refused(NEEDS_YES_REMOVE));
    }
    let done = client
        .remove_login(RemoveLoginRequest {
            name: name.as_str().to_owned(),
            confirm: true,
            force,
        })
        .await
        .map_err(|s| refuse_remove(&s))?
        .into_inner();
    if !done.boxes.is_empty() {
        writeln!(out, "deleted the files on {}", box_list(scrub, &done.boxes))?;
    }
    if !done.kept.is_empty() {
        writeln!(out, "kept the files on {}", box_list(scrub, &done.kept))?;
    }
    if !done.removed {
        return Err(CliError::Refused(KEPT_BOXES));
    }
    writeln!(out, "removed login {shown}")?;
    if !done.kept.is_empty() {
        writeln!(out, "{FORCED_LEFTOVER}")?;
    }
    writeln!(out, "{AFTER_REMOVE}")?;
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

const IMAGE_PENDING: &str = "\tnewer image waits for the box to be idle";

fn own_row(scrub: &Scrub, info: &MyBoxInfo) -> String {
    format!("{}\t{}", scrub.ident(&info.name), scrub.ident(&info.state))
}

/// The refusal for a request that named no box while the caller has several: the server's own
/// text, with the box names it lists scrubbed. `None` for any other status.
pub(crate) fn name_required(status: &Status, scrub: &Scrub) -> Option<CliError> {
    (status.code() == Code::InvalidArgument
        && status
            .message()
            .starts_with(fleet_core::BOX_NAME_REQUIRED_PREFIX))
    .then(|| CliError::Usage(scrub.ident(status.message())))
}

/// Adds one of the caller's boxes and prints its name and state.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn add(
    client: &mut MyBoxClient,
    scrub: &Scrub,
    name: Option<String>,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .add_my_box(AddMyBoxRequest { name })
        .await
        .map_err(|status| refuse_own(&status))?;
    writeln!(out, "{}", own_row(scrub, &reply.into_inner()))?;
    Ok(())
}

/// Prints one line per live box of the caller: name and state.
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
    let reply = client
        .list_my_boxes(ListMyBoxesRequest {})
        .await
        .map_err(|s| refuse_own(&s))?
        .into_inner();
    if reply.boxes.is_empty() {
        return Err(CliError::Refused(NO_BOX));
    }
    for info in &reply.boxes {
        let pending = if info.image_pending {
            IMAGE_PENDING
        } else {
            ""
        };
        writeln!(out, "{}{pending}", own_row(scrub, info))?;
    }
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

    fn info(name: &str, state: LoginState) -> ClaudeLoginInfo {
        ClaudeLoginInfo {
            name: name.to_owned(),
            state: state as i32,
            ..ClaudeLoginInfo::default()
        }
    }

    #[test]
    fn the_default_login_is_the_servers_pick_and_needs_a_ready_login() {
        let reply = |default: &str, logins: Vec<ClaudeLoginInfo>| ListLoginsReply {
            logins,
            default_login: default.to_owned(),
        };
        assert_eq!(default_login(&reply("", vec![])).ok().as_deref(), Some(""));
        assert_eq!(
            default_login(&reply(
                "home",
                vec![
                    info("work", LoginState::Ready),
                    info("home", LoginState::Ready)
                ]
            ))
            .ok()
            .as_deref(),
            Some("home")
        );
        assert!(matches!(
            default_login(&reply("", vec![info("work", LoginState::Pending)])),
            Err(CliError::Refused(NO_READY_LOGIN))
        ));
    }

    #[test]
    fn an_unreadable_login_is_listed_as_unreadable() {
        assert_eq!(
            state_name(&info("work", LoginState::Unreadable)),
            "unreadable"
        );
    }

    #[test]
    fn only_an_unimplemented_login_list_fails_open() {
        assert_eq!(
            login_list_failed(&Status::new(Code::Unimplemented, "x"))
                .ok()
                .as_deref(),
            Some("")
        );
        for code in [
            Code::PermissionDenied,
            Code::NotFound,
            Code::FailedPrecondition,
            Code::Unavailable,
            Code::Internal,
        ] {
            assert!(
                matches!(
                    login_list_failed(&Status::new(code, "x")),
                    Err(CliError::Refused(text)) if text == LOGIN_LIST_FAILED
                ),
                "{code:?} must refuse"
            );
        }
    }

    #[test]
    fn a_named_login_is_checked_before_the_agent() {
        assert!(matches!(
            LoginChoice::from_flags(Some("bad name"), Some("codex")),
            Err(CliError::Usage(text)) if text == BAD_LOGIN_NAME
        ));
        assert!(matches!(
            LoginChoice::from_flags(Some("work"), Some("codex")),
            Err(CliError::Usage(text)) if text == LOGIN_NEEDS_CLAUDE
        ));
        assert_eq!(
            LoginChoice::from_flags(None, Some("codex")).ok(),
            Some(LoginChoice::Skip)
        );
        assert!(matches!(
            LoginChoice::from_flags(Some("work"), Some("claude")),
            Ok(LoginChoice::Named(_))
        ));
    }

    #[test]
    fn a_job_that_dropped_the_login_is_flagged() {
        let mut job = Job {
            job_id: "job-9".into(),
            ..Job::default()
        };
        let mut warning = Vec::new();
        let result = check_job_login("work", &job, &Scrub::default(), &mut warning);
        assert!(matches!(result, Err(CliError::Refused(LOGIN_DROPPED))));
        let text = String::from_utf8_lossy(&warning).into_owned();
        assert!(text.contains("job-9"), "{text}");
        assert!(text.contains("fleet cancel job-9"), "{text}");

        job.claude_login = "work".into();
        let mut quiet = Vec::new();
        assert!(check_job_login("work", &job, &Scrub::default(), &mut quiet).is_ok());
        assert!(check_job_login("", &Job::default(), &Scrub::default(), &mut quiet).is_ok());
        assert_eq!(quiet.len(), 0);
    }
}
