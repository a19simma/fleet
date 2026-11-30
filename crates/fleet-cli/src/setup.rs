//! `fleet box setup`: the guided, repeatable setup of a User's Managed Box (ADR-0087, ADR-0093).
//!
//! The wizard is four check-then-act steps, so a re-run does only what is missing: the box, one
//! Claude login, a pointer to the Git and secrets commands, and a smoke Job. Before the Job, a login the
//! job account cannot read ends the run (ADR-0135). [`decide`] and
//! [`box_phase`] are the pure checks. The acts run behind the [`BoxApi`], [`LoginApi`],
//! [`ShellApi`], [`JobApi`] and [`Prompt`] traits, so the whole flow runs against fakes.
//!
//! The wizard types one command into the Box shell: it makes the login directory shared with the
//! group `fleet-login`, runs `claude auth login` with a `CLAUDE_CONFIG_DIR`, and opens the written
//! files to the group (ADR-0095). Then it hands the terminal to the User, who signs in with their own
//! browser and pastes the code themselves. It never types a code or a token and never reads a
//! credential file. With a [`SetupToken`] the step sends the token through the shell relay to a
//! fixed prompt on the box instead (ADR-0115). The step ends when fleetd reports the login `ready`, seen through
//! `ListLogins`. Every server field prints through [`Scrub`]. A refusal is fixed text and holds
//! no value the User typed.

use std::future::Future;
use std::io::{Read, Write};
use std::time::Duration;

use fleet_core::{LoginName, MAX_LOGINS_PER_USER};
use fleet_proto::v1::{
    AddMyBoxRequest, GetJobRequest, GetMyBoxRequest, JobState, ListLoginsRequest, ListReposRequest,
    LoginState, SubmitJobRequest,
};
use tokio::time::{sleep, timeout};

use crate::trace::Timer;
use tonic::Code;

use super::box_cmd::{LoginsClient, MyBoxClient, name_required, refuse_logins, refuse_own};
use super::exec::bounded;
use super::setup_token::{self, SetupToken};
use super::{CliError, Client, Scrub, Session, batch, exec, repo, state_name};

const DEFAULT_LOGIN: &str = "personal";
const SMOKE_PROMPT: &str =
    "Reply with the single word ok. Do not read or change any file and do not run any command.";
const MAX_ANSWER_BYTES: usize = 64;
const LOGIN_PROMPT: &str = "name for your Claude login [personal]: ";
const ANOTHER_PROMPT: &str = "add another Claude login? [y/N]: ";

const BOX_STARTING_LATE: &str = "box is still starting, re-run: fleet box setup";
const NO_SUCH_BOX: &str = "you have no box of that name";
const BOX_FAILED: &str = "your box failed to start, re-run: fleet box setup to add a new one";
const BOX_LOST: &str = "your box was lost, re-run: fleet box setup to add a new one";
const BOX_GONE: &str = "your box is being removed, re-run: fleet box setup to add a new one";
const LOGIN_CAP: &str =
    "you already have the most Claude logins allowed, use one of them with --login <name>";
const LOGIN_NOT_READY: &str = "the Claude login is not ready, re-run: fleet box setup";
const LOGIN_UNREADABLE: &str =
    "the job account cannot read the Claude login, re-run: fleet box setup --login <name>";
const LOGIN_RECORD: &str = "the server listed a login this client cannot use";
const NEEDS_TERMINAL: &str = "Claude sign-in needs a terminal on standard input";
const NO_LOGIN_NAME: &str = "name a Claude login with --login <name>";
const ANSWER_TOO_LONG: &str = "the answer is too long";
const LOGIN_EXPIRED: &str =
    "the Claude login token expired, re-run: fleet box setup --login <name>";
const TOKEN_EXPIRED: &str =
    "the Claude setup token was rejected as expired, make a new one with: claude setup-token";
const RESIGN_PROMPT: &str = "sign in to this login again? [y/N]: ";
const EXPIRED_TOKEN: &str = "OAuth access token has expired";
const SMOKE_LATE: &str = "smoke job is still running, follow it with: fleet watch <id>";
const REQUEST_FAILED: &str = "the setup request failed";
const UNAVAILABLE: &str = "the server is unavailable";

/// How far a box has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoxPhase {
    /// The box serves Jobs and shells.
    Ready,
    /// The box is on its way up. Also any state this client does not know.
    Waiting,
    /// The box did not start.
    FailedStart,
    /// The box stopped answering.
    Lost,
    /// The box is draining or removed.
    Gone,
}

/// Maps a server box state to a [`BoxPhase`].
pub(crate) fn box_phase(state: &str) -> BoxPhase {
    match state {
        "ready" => BoxPhase::Ready,
        "failed_start" => BoxPhase::FailedStart,
        "lost" => BoxPhase::Lost,
        "draining" | "gone" => BoxPhase::Gone,
        _ => BoxPhase::Waiting,
    }
}

/// The caller's box as the wizard sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoxView {
    pub(crate) name: String,
    pub(crate) phase: BoxPhase,
}

/// The state of one Claude login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginPhase {
    /// Named, no successful report yet.
    Pending,
    /// The last `claude auth status` succeeded.
    Ready,
    /// The last check failed.
    AuthFailed,
    /// The box user can use the login and the job account cannot read or load it.
    Unreadable,
    /// A state this client does not know.
    Unknown,
}

/// One Claude login as the wizard sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoginView {
    pub(crate) name: String,
    pub(crate) phase: LoginPhase,
}

/// How far the smoke Job has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobPhase {
    /// Waiting for a box to claim it.
    Queued,
    /// A box runs it.
    Running,
    /// Ended well.
    Succeeded,
    /// Ended otherwise, with the state name.
    Ended(&'static str),
}

/// The smoke Job as the wizard sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JobView {
    pub(crate) phase: JobPhase,
    pub(crate) box_name: String,
    pub(crate) progress: String,
    pub(crate) error: String,
}

/// How the smoke Job ended when it did not fail outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Smoke {
    /// The Job succeeded or the step was skipped.
    Done,
    /// The Job failed because the login's OAuth access token had expired.
    TokenExpired,
}

/// Reads and creates the caller's box.
pub(crate) trait BoxApi {
    /// The live box, or `None` when the caller has none.
    fn get(&mut self) -> impl Future<Output = Result<Option<BoxView>, CliError>> + Send;
    /// Adds the caller's box.
    fn add(&mut self, name: Option<&str>)
    -> impl Future<Output = Result<BoxView, CliError>> + Send;
}

/// Lists the caller's Claude logins.
pub(crate) trait LoginApi {
    /// Every login of the caller.
    fn list(&mut self) -> impl Future<Output = Result<Vec<LoginView>, CliError>> + Send;
}

/// Opens the box shell for a sign-in.
pub(crate) trait ShellApi {
    /// Types the sign-in command into the box shell, hands the terminal to the User and returns
    /// when the shell ends.
    fn sign_in(&mut self, name: &LoginName) -> impl Future<Output = Result<(), CliError>> + Send;
    /// Stores the setup token in the login directory `name` on the box through the shell relay
    /// and returns when the box's prompt has exited.
    fn store_token(
        &mut self,
        name: &LoginName,
        token: &SetupToken,
    ) -> impl Future<Output = Result<(), CliError>> + Send;
}

/// Submits and reads the smoke Job.
pub(crate) trait JobApi {
    /// The first runnable registered repository as a URL, or `None`.
    fn default_repo(&mut self) -> impl Future<Output = Result<Option<String>, CliError>> + Send;
    /// Submits a read-only Job on `repo`, branching from `base`, with `login` and returns its id.
    fn submit(
        &mut self,
        repo: &str,
        base: &str,
        login: &LoginName,
    ) -> impl Future<Output = Result<String, CliError>> + Send;
    /// Reads the Job.
    fn get(&mut self, id: &str) -> impl Future<Output = Result<JobView, CliError>> + Send;
}

/// Asks the User a question.
pub(crate) trait Prompt {
    /// The answer line without its newline, or `None` when nobody can answer.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] for an over-long answer and [`CliError::Io`] when reading
    /// fails.
    fn ask(&mut self, question: &str) -> Result<Option<String>, CliError>;
}

/// The dependencies of one wizard run.
pub(crate) struct Deps<B, L, S, J, P> {
    pub(crate) boxes: B,
    pub(crate) logins: L,
    pub(crate) shell: S,
    pub(crate) jobs: J,
    pub(crate) prompt: P,
}

/// What the User asked for.
#[derive(Debug, Clone)]
pub(crate) struct Options {
    pub(crate) name: Option<String>,
    pub(crate) box_name: Option<String>,
    pub(crate) smoke: bool,
    pub(crate) login: Option<LoginName>,
    pub(crate) repo: Option<String>,
    pub(crate) base: String,
    pub(crate) interactive: bool,
    pub(crate) token: Option<SetupToken>,
}

/// Every wait of the wizard. Each is a deadline with a fixed message when it runs out. `job_poll`
/// is the shorter gap between reads of the smoke Job, so its end shows within half a second.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) poll: Duration,
    pub(crate) job_poll: Duration,
    pub(crate) box_wait: Duration,
    pub(crate) login_wait: Duration,
    pub(crate) login_grace: Duration,
    pub(crate) job_wait: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            job_poll: Duration::from_millis(500),
            box_wait: Duration::from_mins(10),
            login_wait: Duration::from_mins(20),
            login_grace: Duration::from_mins(1),
            job_wait: Duration::from_mins(15),
        }
    }
}

/// What the login step does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The named login is ready.
    Done,
    /// Sign in to this login.
    SignIn(LoginName),
    /// The User has no login and gave no name.
    AskFirst,
    /// Every login is ready. The User may add one.
    AskAnother,
}

/// Decides the login step from the listed logins and the `--login` flag.
///
/// A named login that is ready is done, one that is not ready signs in again, and an absent one
/// is added unless the cap is reached. Without a name a User with none is asked for one, a User
/// with at least one ready login is offered another, and a User whose logins are all not ready
/// signs in again to the first.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text when adding the named login would pass
/// [`MAX_LOGINS_PER_USER`], or when the server lists a name that breaks the [`LoginName`] rule.
pub(crate) fn decide(
    logins: &[LoginView],
    requested: Option<&LoginName>,
) -> Result<Decision, CliError> {
    requested.map_or_else(|| decide_unnamed(logins), |name| decide_named(logins, name))
}

fn decide_named(logins: &[LoginView], name: &LoginName) -> Result<Decision, CliError> {
    match logins.iter().find(|login| login.name == name.as_str()) {
        Some(login) if login.phase == LoginPhase::Ready => Ok(Decision::Done),
        None if logins.len() >= MAX_LOGINS_PER_USER => Err(CliError::Refused(LOGIN_CAP)),
        Some(_) | None => Ok(Decision::SignIn(name.clone())),
    }
}

fn decide_unnamed(logins: &[LoginView]) -> Result<Decision, CliError> {
    if logins.is_empty() {
        return Ok(Decision::AskFirst);
    }
    if logins.iter().any(|login| login.phase == LoginPhase::Ready) {
        return Ok(Decision::AskAnother);
    }
    logins.first().map_or(Ok(Decision::AskFirst), |login| {
        LoginName::new(&login.name)
            .map(Decision::SignIn)
            .map_err(|_| CliError::Refused(LOGIN_RECORD))
    })
}

fn login_count(logins: &[LoginView]) -> String {
    format!("{} of {MAX_LOGINS_PER_USER}", logins.len())
}

async fn wait_for_box<B: BoxApi>(api: &mut B, limits: Limits) -> Result<BoxView, CliError> {
    let polling = async {
        loop {
            sleep(limits.poll).await;
            match api.get().await? {
                Some(view) => match view.phase {
                    BoxPhase::Ready => return Ok(view),
                    BoxPhase::Waiting => {}
                    BoxPhase::FailedStart => return Err(CliError::Refused(BOX_FAILED)),
                    BoxPhase::Lost => return Err(CliError::Refused(BOX_LOST)),
                    BoxPhase::Gone => return Err(CliError::Refused(BOX_GONE)),
                },
                None => return Err(CliError::Refused(BOX_FAILED)),
            }
        }
    };
    timeout(limits.box_wait, polling)
        .await
        .map_err(|_| CliError::Refused(BOX_STARTING_LATE))?
}

async fn box_step<B: BoxApi>(
    api: &mut B,
    name: Option<&str>,
    limits: Limits,
    scrub: &Scrub,
    (timer, out): (&mut Timer, &mut impl Write),
) -> Result<(), CliError> {
    let view = if let Some(view) = api.get().await? {
        view
    } else {
        writeln!(out, "no box yet, adding one")?;
        let added = api.add(name).await?;
        timer.mark("add box", out)?;
        added
    };
    let name = scrub.ident(&view.name);
    match view.phase {
        BoxPhase::Ready => {
            writeln!(out, "box {name} ok")?;
            timer.mark("box ready", out)?;
        }
        BoxPhase::Waiting => {
            writeln!(out, "box {name} starting")?;
            let ready = wait_for_box(api, limits).await?;
            writeln!(out, "box {} ready", scrub.ident(&ready.name))?;
            timer.mark("box ready", out)?;
        }
        BoxPhase::FailedStart => return Err(CliError::Refused(BOX_FAILED)),
        BoxPhase::Lost => return Err(CliError::Refused(BOX_LOST)),
        BoxPhase::Gone => return Err(CliError::Refused(BOX_GONE)),
    }
    Ok(())
}

fn login_name_from(answer: Option<String>) -> Result<LoginName, CliError> {
    let answer = answer.ok_or_else(|| CliError::Usage(NO_LOGIN_NAME.to_owned()))?;
    let answer = answer.trim();
    let raw = if answer.is_empty() {
        DEFAULT_LOGIN
    } else {
        answer
    };
    LoginName::new(raw).map_err(|err| CliError::Usage(err.to_string()))
}

fn is_yes(answer: Option<&str>) -> bool {
    answer.is_some_and(|text| matches!(text.trim(), "y" | "Y" | "yes" | "YES" | "Yes"))
}

async fn wait_for_login<L: LoginApi>(
    api: &mut L,
    name: &LoginName,
    poll: Duration,
) -> Result<usize, CliError> {
    loop {
        match api.list().await {
            Ok(logins) => {
                if logins
                    .iter()
                    .any(|login| login.name == name.as_str() && login.phase == LoginPhase::Ready)
                {
                    return Ok(logins.len());
                }
            }
            Err(err) if is_transient(&err) => {}
            Err(err) => return Err(err),
        }
        sleep(poll).await;
    }
}

enum SignedIn {
    Ready(usize),
    ShellEnded,
}

async fn sign_in<L: LoginApi, S: ShellApi>(
    logins: &mut L,
    shell: &mut S,
    name: &LoginName,
    limits: Limits,
) -> Result<usize, CliError> {
    let first = {
        let waiting = timeout(
            limits.login_wait,
            wait_for_login(&mut *logins, name, limits.poll),
        );
        let session = shell.sign_in(name);
        tokio::pin!(waiting, session);
        tokio::select! {
            found = &mut waiting => SignedIn::Ready(
                found.map_err(|_| CliError::Refused(LOGIN_NOT_READY))??,
            ),
            ended = &mut session => match ended {
                Ok(()) | Err(CliError::ShellExit(_)) => SignedIn::ShellEnded,
                Err(err) => return Err(err),
            },
        }
    };
    match first {
        SignedIn::Ready(count) => Ok(count),
        SignedIn::ShellEnded => timeout(
            limits.login_grace,
            wait_for_login(logins, name, limits.poll),
        )
        .await
        .map_err(|_| CliError::Refused(LOGIN_NOT_READY))?,
    }
}

async fn resign_in<S: ShellApi>(shell: &mut S, name: &LoginName) -> Result<(), CliError> {
    match shell.sign_in(name).await {
        Ok(()) | Err(CliError::ShellExit(_)) => Ok(()),
        Err(err) => Err(err),
    }
}

async fn token_login<L: LoginApi, S: ShellApi>(
    (api, shell): (&mut L, &mut S),
    (name, token): (&LoginName, &SetupToken),
    exists: bool,
    limits: Limits,
    (timer, out): (&mut Timer, &mut impl Write),
) -> Result<LoginName, CliError> {
    if exists {
        writeln!(
            out,
            "login {name} already exists: its setup token wins over its Claude sign-in"
        )?;
    }
    writeln!(out, "storing the setup token in your box")?;
    shell.store_token(name, token).await?;
    timer.mark("token stored", out)?;
    let count = timeout(limits.login_wait, wait_for_login(api, name, limits.poll))
        .await
        .map_err(|_| CliError::Refused(LOGIN_NOT_READY))??;
    writeln!(out, "login {name} ready ({count} of {MAX_LOGINS_PER_USER})")?;
    timer.mark("login ready", out)?;
    Ok(name.clone())
}

async fn login_step<L: LoginApi, S: ShellApi, P: Prompt>(
    parts: (&mut L, &mut S, &mut P),
    options: &Options,
    limits: Limits,
    (timer, out): (&mut Timer, &mut impl Write),
) -> Result<Option<LoginName>, CliError> {
    let (api, shell, prompt) = parts;
    let listed = api.list().await?;
    let mut decision = decide(&listed, options.login.as_ref())?;
    let mut typed = None;
    let wants_name = decision == Decision::AskFirst
        || (decision == Decision::AskAnother
            && listed.len() < MAX_LOGINS_PER_USER
            && is_yes(prompt.ask(ANOTHER_PROMPT)?.as_deref()));
    if wants_name {
        let name = login_name_from(prompt.ask(LOGIN_PROMPT)?)?;
        decision = decide(&listed, Some(&name))?;
        typed = Some(name);
    }
    match decision {
        Decision::SignIn(name) => {
            if let Some(token) = options.token.as_ref() {
                let exists = listed.iter().any(|login| login.name == name.as_str());
                return token_login((api, shell), (&name, token), exists, limits, (timer, out))
                    .await
                    .map(Some);
            }
            if !options.interactive {
                return Err(CliError::Refused(NEEDS_TERMINAL));
            }
            if listed
                .iter()
                .any(|login| login.name == name.as_str() && login.phase == LoginPhase::AuthFailed)
            {
                writeln!(out, "login {name} failed its status check")?;
            }
            writeln!(out, "starting Claude sign-in in your box")?;
            let count = sign_in(api, shell, &name, limits).await?;
            writeln!(out, "login {name} ready ({count} of {MAX_LOGINS_PER_USER})")?;
            timer.mark("login ready", out)?;
            Ok(Some(name))
        }
        Decision::Done | Decision::AskFirst | Decision::AskAnother => {
            if decision == Decision::Done
                && let (Some(token), Some(name)) = (options.token.as_ref(), options.login.as_ref())
            {
                return token_login((api, shell), (name, token), true, limits, (timer, out))
                    .await
                    .map(Some);
            }
            let ready = listed.iter().find(|login| login.phase == LoginPhase::Ready);
            let chosen = options
                .login
                .clone()
                .or(typed)
                .or_else(|| ready.and_then(|login| LoginName::new(&login.name).ok()));
            writeln!(out, "logins ok ({})", login_count(&listed))?;
            timer.mark("logins checked", out)?;
            Ok(chosen)
        }
    }
}

fn git_and_secrets_step(out: &mut impl Write) -> std::io::Result<()> {
    writeln!(
        out,
        "git access and secrets: skipped, add later with: fleet repo add <url>, fleet env --help"
    )
}

/// Refuses before the smoke Job when the login is listed `unreadable`, the state fleetd reports
/// when the probe as the job account fails (ADR-0135). The step prints nothing otherwise.
async fn login_check_step<L: LoginApi>(
    api: &mut L,
    login: Option<&LoginName>,
    timer: &mut Timer,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let Some(login) = login else {
        return Ok(());
    };
    let listed = match api.list().await {
        Ok(listed) => listed,
        Err(err) if is_transient(&err) => return Ok(()),
        Err(err) => return Err(err),
    };
    if listed
        .iter()
        .any(|view| view.name == login.as_str() && view.phase == LoginPhase::Unreadable)
    {
        return Err(CliError::Refused(LOGIN_UNREADABLE));
    }
    timer.mark("login checked as the job account", out)?;
    Ok(())
}

async fn smoke_step<J: JobApi>(
    api: &mut J,
    login: Option<&LoginName>,
    options: &Options,
    limits: Limits,
    scrub: &Scrub,
    (timer, out): (&mut Timer, &mut impl Write),
) -> Result<Smoke, CliError> {
    if !options.smoke {
        writeln!(out, "smoke job skipped (--no-smoke)")?;
        return Ok(Smoke::Done);
    }
    let Some(login) = login else {
        writeln!(out, "smoke job skipped: no ready login")?;
        return Ok(Smoke::Done);
    };
    let repo = match &options.repo {
        Some(repo) => Some(repo.clone()),
        None => api.default_repo().await?,
    };
    let Some(repo) = repo else {
        writeln!(
            out,
            "smoke job skipped: no repository, add one with: fleet repo add <url>, then re-run"
        )?;
        return Ok(Smoke::Done);
    };
    let id = api.submit(&repo, &options.base, login).await?;
    let shown = scrub.ident(&id);
    writeln!(out, "smoke job {shown} queued")?;
    timer.mark("smoke job queued", out)?;
    let following = async {
        let mut announced = false;
        loop {
            let job = match api.get(&id).await {
                Ok(job) => job,
                Err(err) if is_transient(&err) => {
                    sleep(limits.poll).await;
                    continue;
                }
                Err(err) => return Err(err),
            };
            match job.phase {
                JobPhase::Queued => {}
                JobPhase::Running => {
                    if !announced {
                        announced = true;
                        writeln!(
                            out,
                            "running in {} with login {login}",
                            scrub.ident(&job.box_name)
                        )?;
                    }
                }
                JobPhase::Succeeded => {
                    writeln!(out, "succeeded")?;
                    let last = scrub.free(&job.progress);
                    if !last.is_empty() {
                        writeln!(out, "{last}")?;
                    }
                    return Ok(Smoke::Done);
                }
                JobPhase::Ended(state) => {
                    let expired = [&job.error, &job.progress]
                        .iter()
                        .any(|text| text.contains(EXPIRED_TOKEN));
                    return if expired {
                        Ok(Smoke::TokenExpired)
                    } else {
                        Err(CliError::JobEnded(state))
                    };
                }
            }
            sleep(limits.job_poll).await;
        }
    };
    if let Ok(result) = timeout(limits.job_wait, following).await {
        timer.mark("smoke job done", out)?;
        result
    } else {
        writeln!(out, "smoke job {shown} did not end in time")?;
        Err(CliError::Refused(SMOKE_LATE))
    }
}

/// Runs the wizard and prints the elapsed time of each step. A failed run still prints the total,
/// so the step that timed out shows.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text when the box fails, is lost or is still
/// starting at the deadline, when the login cap is reached or the login is not ready in time,
/// and when the smoke Job outlasts its deadline. Returns [`CliError::JobEnded`] when the smoke
/// Job does not succeed, [`CliError::Usage`] for an invalid login name and the errors of the
/// backends.
pub(crate) async fn run<B, L, S, J, P>(
    deps: &mut Deps<B, L, S, J, P>,
    options: &Options,
    limits: Limits,
    scrub: &Scrub,
    mut timer: Timer,
    out: &mut impl Write,
) -> Result<(), CliError>
where
    B: BoxApi,
    L: LoginApi,
    S: ShellApi,
    J: JobApi,
    P: Prompt,
{
    let result = run_steps(deps, options, limits, scrub, &mut timer, out).await;
    if result.is_err() {
        timer.finish(out)?;
    }
    result
}

/// The wizard steps; [`run`] owns the timer.
async fn run_steps<B, L, S, J, P>(
    deps: &mut Deps<B, L, S, J, P>,
    options: &Options,
    limits: Limits,
    scrub: &Scrub,
    timer: &mut Timer,
    out: &mut impl Write,
) -> Result<(), CliError>
where
    B: BoxApi,
    L: LoginApi,
    S: ShellApi,
    J: JobApi,
    P: Prompt,
{
    let Deps {
        boxes,
        logins,
        shell,
        jobs,
        prompt,
    } = deps;
    box_step(
        boxes,
        options.name.as_deref(),
        limits,
        scrub,
        (&mut *timer, &mut *out),
    )
    .await?;
    let login = login_step(
        (logins, shell, prompt),
        options,
        limits,
        (&mut *timer, &mut *out),
    )
    .await?;
    git_and_secrets_step(out)?;
    login_check_step(logins, login.as_ref(), timer, out).await?;
    let mut smoke = smoke_step(
        jobs,
        login.as_ref(),
        options,
        limits,
        scrub,
        (&mut *timer, &mut *out),
    )
    .await?;
    if let (Smoke::TokenExpired, Some(name)) = (smoke, login.as_ref()) {
        writeln!(
            out,
            "the smoke job failed: the OAuth token of login {name} has expired"
        )?;
        if options.token.is_some() {
            return Err(CliError::Refused(TOKEN_EXPIRED));
        }
        if !options.interactive || !is_yes(prompt.ask(RESIGN_PROMPT)?.as_deref()) {
            return Err(CliError::Refused(LOGIN_EXPIRED));
        }
        writeln!(out, "starting Claude sign-in in your box")?;
        resign_in(shell, name).await?;
        smoke = smoke_step(
            jobs,
            login.as_ref(),
            options,
            limits,
            scrub,
            (&mut *timer, &mut *out),
        )
        .await?;
        if smoke == Smoke::TokenExpired {
            return Err(CliError::Refused(LOGIN_EXPIRED));
        }
    }
    writeln!(out, "setup complete")?;
    timer.finish(out)?;
    Ok(())
}

fn box_view(info: &fleet_proto::v1::MyBoxInfo) -> BoxView {
    BoxView {
        name: info.name.clone(),
        phase: box_phase(&info.state),
    }
}

struct RealBoxes {
    client: MyBoxClient,
    deadline: Option<Duration>,
    scrub: Scrub,
    box_name: Option<String>,
}

impl BoxApi for RealBoxes {
    async fn get(&mut self) -> Result<Option<BoxView>, CliError> {
        let request = GetMyBoxRequest {
            name: self.box_name.clone(),
        };
        match bounded(self.deadline, self.client.get_my_box(request)).await? {
            Ok(reply) => Ok(Some(box_view(&reply.into_inner()))),
            Err(status) if status.code() == Code::NotFound && self.box_name.is_some() => {
                Err(CliError::Refused(NO_SUCH_BOX))
            }
            Err(status) if status.code() == Code::NotFound => Ok(None),
            Err(status) => {
                Err(name_required(&status, &self.scrub).unwrap_or_else(|| refuse_own(&status)))
            }
        }
    }

    async fn add(&mut self, name: Option<&str>) -> Result<BoxView, CliError> {
        let request = AddMyBoxRequest {
            name: name.map(str::to_owned),
        };
        match bounded(self.deadline, self.client.add_my_box(request)).await? {
            Ok(reply) => Ok(box_view(&reply.into_inner())),
            Err(status) => Err(refuse_own(&status)),
        }
    }
}

struct RealLogins {
    client: LoginsClient,
    deadline: Option<Duration>,
}

impl LoginApi for RealLogins {
    async fn list(&mut self) -> Result<Vec<LoginView>, CliError> {
        let reply = bounded(self.deadline, self.client.list_logins(ListLoginsRequest {}))
            .await?
            .map_err(|status| refuse_logins(&status))?
            .into_inner();
        Ok(reply
            .logins
            .iter()
            .map(|info| LoginView {
                name: info.name.clone(),
                phase: match LoginState::try_from(info.state) {
                    Ok(LoginState::Pending) => LoginPhase::Pending,
                    Ok(LoginState::Ready) => LoginPhase::Ready,
                    Ok(LoginState::AuthFailed) => LoginPhase::AuthFailed,
                    Ok(LoginState::Unreadable) => LoginPhase::Unreadable,
                    _ => LoginPhase::Unknown,
                },
            })
            .collect())
    }
}

/// The one line typed into the box shell (ADR-0095). It makes the login directory with mode 3770 (setgid and sticky),
/// so it takes the group `fleet-login` from the setgid logins root, signs in, then sets the directory to 3770
/// again, opens its top-level subdirectories that the box user owns to the group with `chmod g+rwX`
/// and makes the files group readable with `chmod g+rX`, because Claude writes `.credentials.json`
/// with mode 0600. A job reads the credentials and never writes them. The chmod is not recursive: after a
/// login has run Jobs, the subdirectories hold files owned by the job user, which the box user
/// cannot change. The shell exits when the sign-in and the chmod both succeeded, so the wizard goes on;
/// after a failure of either the shell stays open and shows the error. A [`LoginName`] holds only `a-z`, `0-9` and hyphen, so the name adds no shell
/// metacharacter.
fn sign_in_command(name: &LoginName) -> String {
    format!(
        "d=~/.claude-logins/{name}; install -d -m 3770 \"$d\" && CLAUDE_CONFIG_DIR=\"$d\" claude auth login; s=$?; chmod 3770 \"$d\" && find \"$d\" -maxdepth 1 -user \"$(id -u)\" \\( -type d -exec chmod g+rwX {{}} + -o -type f -exec chmod g+rX {{}} + \\); c=$?; [ \"$s\" -eq 0 ] && [ \"$c\" -eq 0 ] && exit\n"
    )
}

/// Whether an error is a lost connection or a missed deadline, worth one more poll.
fn is_transient(err: &CliError) -> bool {
    match err {
        CliError::Refused(text) => *text == UNAVAILABLE,
        CliError::Rpc(status) => {
            matches!(status.code(), Code::Unavailable | Code::DeadlineExceeded)
        }
        _ => false,
    }
}

struct RealShell {
    box_name: String,
    client: exec::ShellClient,
    tty: bool,
    deadline: Option<Duration>,
}

impl ShellApi for RealShell {
    async fn sign_in(&mut self, name: &LoginName) -> Result<(), CliError> {
        let command = sign_in_command(name);
        exec::open_home(
            &mut self.client,
            (self.tty, self.deadline),
            &self.box_name,
            command.into_bytes(),
        )
        .await
    }

    async fn store_token(&mut self, name: &LoginName, token: &SetupToken) -> Result<(), CliError> {
        setup_token::store(
            &mut self.client,
            self.deadline,
            (&self.box_name, name),
            token,
        )
        .await
    }
}

struct RealJobs {
    jobs: Client,
    repos: repo::ReposClient,
    deadline: Option<Duration>,
}

fn refuse_job(code: Code) -> CliError {
    CliError::Refused(match code {
        Code::Unavailable => UNAVAILABLE,
        _ => REQUEST_FAILED,
    })
}

impl JobApi for RealJobs {
    async fn default_repo(&mut self) -> Result<Option<String>, CliError> {
        let reply = bounded(self.deadline, self.repos.list_repos(ListReposRequest {}))
            .await?
            .map_err(|status| refuse_job(status.code()))?
            .into_inner();
        Ok(reply
            .repos
            .iter()
            .find(|info| info.runnable)
            .map(|info| format!("https://{}/{}", info.host, info.path)))
    }

    async fn submit(
        &mut self,
        repo: &str,
        base: &str,
        login: &LoginName,
    ) -> Result<String, CliError> {
        let request = SubmitJobRequest {
            idempotency_key: batch::fresh_key(),
            prompt: SMOKE_PROMPT.to_owned(),
            repo: repo.to_owned(),
            base_ref: base.to_owned(),
            open_pr: false,
            agent: String::new(),
            profile: String::new(),
            environment: String::new(),
            platform_off: false,
            claude_login: login.as_str().to_owned(),
        };
        let job = bounded(self.deadline, self.jobs.submit_job(request))
            .await?
            .map_err(|status| refuse_job(status.code()))?
            .into_inner();
        Ok(job.job_id)
    }

    async fn get(&mut self, id: &str) -> Result<JobView, CliError> {
        let job = bounded(
            self.deadline,
            self.jobs.get_job(GetJobRequest {
                job_id: id.to_owned(),
            }),
        )
        .await?
        .map_err(|status| refuse_job(status.code()))?
        .into_inner();
        let phase = match JobState::try_from(job.state) {
            Ok(JobState::Succeeded) => JobPhase::Succeeded,
            Ok(JobState::Failed | JobState::Cancelled | JobState::Lost) => {
                JobPhase::Ended(state_name(&job))
            }
            Ok(JobState::Running) => JobPhase::Running,
            _ => JobPhase::Queued,
        };
        Ok(JobView {
            phase,
            box_name: job.r#box,
            progress: job.progress,
            error: job.error.unwrap_or_default(),
        })
    }
}

/// Reads one line of at most [`MAX_ANSWER_BYTES`] bytes. `None` at end of input.
fn read_line(input: &mut impl Read) -> Result<Option<String>, CliError> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if input.read(&mut byte)? == 0 {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > MAX_ANSWER_BYTES {
            return Err(CliError::Usage(ANSWER_TOO_LONG.to_owned()));
        }
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

struct StdinPrompt<'a, R: Read> {
    tty: bool,
    input: &'a mut R,
}

impl<R: Read> Prompt for StdinPrompt<'_, R> {
    fn ask(&mut self, question: &str) -> Result<Option<String>, CliError> {
        if !self.tty {
            return Ok(None);
        }
        let mut err = std::io::stderr();
        write!(err, "{question}")?;
        err.flush()?;
        read_line(self.input)
    }
}

/// Runs `fleet box setup` against the server.
///
/// # Errors
///
/// Returns the errors of [`run`].
pub(crate) async fn command(
    session: Session,
    options: Options,
    (tty, timeouts): (bool, bool),
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let deadline = timeouts.then_some(super::REQUEST_TIMEOUT);
    let timer = Timer::wizard(session.trace.start());
    let Session {
        jobs,
        my_box,
        logins,
        repos,
        shell,
        scrub,
        ..
    } = session;
    let mut deps = Deps {
        boxes: RealBoxes {
            client: my_box,
            deadline,
            scrub: scrub.clone(),
            box_name: options.box_name.clone(),
        },
        logins: RealLogins {
            client: logins,
            deadline,
        },
        shell: RealShell {
            box_name: options.box_name.clone().unwrap_or_default(),
            client: shell,
            tty,
            deadline,
        },
        jobs: RealJobs {
            jobs,
            repos,
            deadline,
        },
        prompt: StdinPrompt { tty, input: stdin },
    };
    run(&mut deps, &options, Limits::default(), &scrub, timer, out).await
}

#[cfg(test)]
mod tests {
    //! The wizard against fakes: a first run, a re-run that changes nothing, the refusals of a
    //! failed box, a late box and a full login list, and the hostile answers to a prompt.

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::time::Instant;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    type Log = Arc<Mutex<Vec<&'static str>>>;

    fn note(log: &Log, what: &'static str) {
        if let Ok(mut seen) = log.lock() {
            seen.push(what);
        }
    }

    fn seen(log: &Log) -> Vec<&'static str> {
        log.lock().map(|seen| seen.clone()).unwrap_or_default()
    }

    fn next<T: Clone>(script: &mut VecDeque<T>) -> Option<T> {
        if script.len() > 1 {
            script.pop_front()
        } else {
            script.front().cloned()
        }
    }

    fn view(state: &str) -> BoxView {
        BoxView {
            name: "sbx-1".to_owned(),
            phase: box_phase(state),
        }
    }

    fn login(name: &str, phase: LoginPhase) -> LoginView {
        LoginView {
            name: name.to_owned(),
            phase,
        }
    }

    struct FakeBoxes {
        log: Log,
        script: VecDeque<Option<BoxView>>,
    }

    impl BoxApi for FakeBoxes {
        fn get(&mut self) -> impl Future<Output = Result<Option<BoxView>, CliError>> + Send {
            std::future::ready(Ok(next(&mut self.script).flatten()))
        }

        fn add(
            &mut self,
            _: Option<&str>,
        ) -> impl Future<Output = Result<BoxView, CliError>> + Send {
            note(&self.log, "add");
            std::future::ready(Ok(view("starting")))
        }
    }

    struct FakeLogins {
        script: VecDeque<Vec<LoginView>>,
        fail: Vec<usize>,
        calls: usize,
    }

    impl LoginApi for FakeLogins {
        fn list(&mut self) -> impl Future<Output = Result<Vec<LoginView>, CliError>> + Send {
            self.calls += 1;
            if self.fail.contains(&self.calls) {
                return std::future::ready(Err(CliError::Refused(UNAVAILABLE)));
            }
            std::future::ready(Ok(next(&mut self.script).unwrap_or_default()))
        }
    }

    struct DropNote(Log);

    impl Drop for DropNote {
        fn drop(&mut self) {
            note(&self.0, "shell dropped");
        }
    }

    struct FakeShell {
        log: Log,
        ends: bool,
        stored: Arc<Mutex<Vec<String>>>,
    }

    impl ShellApi for FakeShell {
        fn store_token(
            &mut self,
            _: &LoginName,
            token: &SetupToken,
        ) -> impl Future<Output = Result<(), CliError>> + Send {
            note(&self.log, "store token");
            if let Ok(mut stored) = self.stored.lock() {
                stored.push(format!("{token:?}"));
            }
            std::future::ready(Ok(()))
        }

        fn sign_in(&mut self, _: &LoginName) -> impl Future<Output = Result<(), CliError>> + Send {
            note(&self.log, "shell");
            let guard = DropNote(self.log.clone());
            let ends = self.ends;
            async move {
                let _guard = guard;
                if ends {
                    Ok(())
                } else {
                    std::future::pending().await
                }
            }
        }
    }

    struct FakeJobs {
        log: Log,
        script: VecDeque<JobPhase>,
        fail: Vec<usize>,
        calls: usize,
        used: Arc<Mutex<Vec<String>>>,
        error: String,
    }

    impl JobApi for FakeJobs {
        fn default_repo(
            &mut self,
        ) -> impl Future<Output = Result<Option<String>, CliError>> + Send {
            std::future::ready(Ok(Some("https://forge.example/org/repo".to_owned())))
        }

        fn submit(
            &mut self,
            _: &str,
            base: &str,
            login: &LoginName,
        ) -> impl Future<Output = Result<String, CliError>> + Send {
            if let Ok(mut used) = self.used.lock() {
                used.push(login.as_str().to_owned());
            }
            note(
                &self.log,
                match base {
                    "main" => "submit",
                    "trunk" => "submit trunk",
                    _ => "submit unexpected",
                },
            );
            std::future::ready(Ok("j-1".to_owned()))
        }

        fn get(&mut self, _: &str) -> impl Future<Output = Result<JobView, CliError>> + Send {
            self.calls += 1;
            if self.fail.contains(&self.calls) {
                return std::future::ready(Err(CliError::Refused(UNAVAILABLE)));
            }
            let phase = next(&mut self.script).unwrap_or(JobPhase::Queued);
            std::future::ready(Ok(JobView {
                phase,
                box_name: "sbx-1".to_owned(),
                progress: "ok".to_owned(),
                error: self.error.clone(),
            }))
        }
    }

    struct FakePrompt {
        answers: VecDeque<Option<String>>,
    }

    impl Prompt for FakePrompt {
        fn ask(&mut self, _: &str) -> Result<Option<String>, CliError> {
            Ok(self.answers.pop_front().flatten())
        }
    }

    fn limits() -> Limits {
        Limits {
            poll: Duration::from_millis(10),
            job_poll: Duration::from_millis(10),
            box_wait: Duration::from_secs(10),
            login_wait: Duration::from_secs(10),
            login_grace: Duration::from_secs(1),
            job_wait: Duration::from_secs(10),
        }
    }

    fn options(smoke: bool, login: Option<&str>) -> Result<Options, CliError> {
        Ok(Options {
            name: None,
            box_name: None,
            smoke,
            login: login
                .map(LoginName::new)
                .transpose()
                .map_err(|err| CliError::Usage(err.to_string()))?,
            repo: None,
            base: "main".to_owned(),
            interactive: true,
            token: None,
        })
    }

    fn deps(
        log: &Log,
        boxes: Vec<Option<BoxView>>,
        logins: Vec<Vec<LoginView>>,
        answers: Vec<Option<&str>>,
    ) -> Deps<FakeBoxes, FakeLogins, FakeShell, FakeJobs, FakePrompt> {
        Deps {
            boxes: FakeBoxes {
                log: log.clone(),
                script: boxes.into(),
            },
            logins: FakeLogins {
                script: logins.into(),
                fail: Vec::new(),
                calls: 0,
            },
            shell: FakeShell {
                log: log.clone(),
                ends: false,
                stored: Arc::default(),
            },
            jobs: FakeJobs {
                log: log.clone(),
                script: VecDeque::from([JobPhase::Queued, JobPhase::Running, JobPhase::Succeeded]),
                fail: Vec::new(),
                calls: 0,
                used: Arc::default(),
                error: String::new(),
            },
            prompt: FakePrompt {
                answers: answers
                    .into_iter()
                    .map(|answer| answer.map(str::to_owned))
                    .collect(),
            },
        }
    }

    async fn run_wizard(
        deps: &mut Deps<FakeBoxes, FakeLogins, FakeShell, FakeJobs, FakePrompt>,
        options: &Options,
    ) -> (Result<(), CliError>, String) {
        let mut out = Vec::new();
        let result = run(
            deps,
            options,
            limits(),
            &Scrub::default(),
            Timer::new(),
            &mut out,
        )
        .await;
        (result, String::from_utf8_lossy(&out).into_owned())
    }

    fn in_order(text: &str, lines: &[&str]) -> bool {
        let mut rest = text;
        lines.iter().all(|line| {
            rest.find(line).is_some_and(|at| {
                rest = &rest[at + line.len()..];
                true
            })
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_run_adds_the_box_signs_in_and_runs_the_smoke_job() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![None, Some(view("starting")), Some(view("ready"))],
            vec![vec![], vec![], vec![login("personal", LoginPhase::Ready)]],
            vec![Some("")],
        );
        let (result, text) = run_wizard(&mut deps, &options(true, None)?).await;
        result?;
        assert!(
            in_order(
                &text,
                &[
                    "no box yet, adding one",
                    "box sbx-1 starting",
                    "box sbx-1 ready",
                    "starting Claude sign-in in your box",
                    "login personal ready (1 of 5)",
                    "smoke job j-1 queued",
                    "running in sbx-1 with login personal",
                    "succeeded",
                    "setup complete",
                ]
            ),
            "{text}"
        );
        assert_eq!(seen(&log), ["add", "shell", "shell dropped", "submit"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn the_smoke_job_branches_from_the_requested_base() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![login("personal", LoginPhase::Ready)]],
            vec![Some("")],
        );
        let mut options = options(true, None)?;
        options.base = "trunk".to_owned();
        let (result, text) = run_wizard(&mut deps, &options).await;
        result?;
        assert_eq!(seen(&log), ["submit trunk"], "{text}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_rerun_on_a_complete_setup_mutates_only_with_the_smoke_job() -> TestResult {
        let log = Log::default();
        let ready = || vec![login("personal", LoginPhase::Ready)];
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![ready()],
            vec![Some("n")],
        );
        let (result, text) = run_wizard(&mut deps, &options(true, None)?).await;
        result?;
        assert!(
            in_order(&text, &["box sbx-1 ok", "logins ok (1 of 5)", "succeeded"]),
            "{text}"
        );
        assert_eq!(seen(&log), ["submit"]);

        let quiet = Log::default();
        let mut deps = self::deps(
            &quiet,
            vec![Some(view("ready"))],
            vec![ready()],
            vec![Some("n")],
        );
        let (result, text) = run_wizard(&mut deps, &options(false, None)?).await;
        result?;
        assert!(text.contains("smoke job skipped (--no-smoke)"), "{text}");
        assert_eq!(seen(&quiet), Vec::<&str>::new());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_box_that_failed_to_start_ends_the_wizard_with_fixed_text() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![None, Some(view("failed_start"))],
            vec![vec![]],
            vec![],
        );
        let (result, _) = run_wizard(&mut deps, &options(true, None)?).await;
        assert!(
            matches!(result, Err(CliError::Refused(BOX_FAILED))),
            "{result:?}"
        );
        assert_eq!(seen(&log), ["add"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_box_still_starting_at_the_deadline_asks_for_a_rerun_and_stops_nothing() -> TestResult
    {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![None, Some(view("starting"))],
            vec![vec![]],
            vec![],
        );
        let (result, text) = run_wizard(&mut deps, &options(true, None)?).await;
        assert!(
            matches!(result, Err(CliError::Refused(BOX_STARTING_LATE))),
            "{result:?}"
        );
        assert!(text.contains("box sbx-1 starting"), "{text}");
        assert_eq!(seen(&log), ["add"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_sixth_login_is_refused_before_any_shell_opens() -> TestResult {
        let log = Log::default();
        let full: Vec<LoginView> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|name| login(name, LoginPhase::Ready))
            .collect();
        let mut deps = deps(&log, vec![Some(view("ready"))], vec![full], vec![]);
        let (result, _) = run_wizard(&mut deps, &options(true, Some("sixth"))?).await;
        assert!(
            matches!(result, Err(CliError::Refused(LOGIN_CAP))),
            "{result:?}"
        );
        assert_eq!(seen(&log), Vec::<&str>::new());
        Ok(())
    }

    fn used(deps: &Deps<FakeBoxes, FakeLogins, FakeShell, FakeJobs, FakePrompt>) -> Vec<String> {
        deps.jobs
            .used
            .lock()
            .map(|used| used.clone())
            .unwrap_or_default()
    }

    #[tokio::test(start_paused = true)]
    async fn one_unavailable_login_poll_keeps_waiting_and_ends_ok() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![], vec![login("personal", LoginPhase::Ready)]],
            vec![Some("")],
        );
        deps.logins.fail = vec![2];
        let (result, text) = run_wizard(&mut deps, &options(true, None)?).await;
        result?;
        assert!(text.contains("login personal ready (1 of 5)"), "{text}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn one_unavailable_job_poll_keeps_following_and_ends_ok() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![login("personal", LoginPhase::Ready)]],
            vec![],
        );
        deps.jobs.fail = vec![2];
        let (result, text) = run_wizard(&mut deps, &options(true, None)?).await;
        result?;
        assert!(text.contains("succeeded"), "{text}");
        Ok(())
    }

    #[test]
    fn only_a_server_unavailable_refusal_is_transient() {
        let status = tonic::Status::unavailable("x");
        assert!(is_transient(&refuse_logins(&status)));
        assert!(is_transient(&refuse_job(Code::Unavailable)));
        assert!(!is_transient(&refuse_job(Code::Internal)));
        assert!(!is_transient(&CliError::Refused(LOGIN_NOT_READY)));
    }

    #[test]
    fn a_ready_login_wins_over_a_pending_one_without_a_name() -> TestResult {
        let both = [
            login("a", LoginPhase::Pending),
            login("b", LoginPhase::Ready),
        ];
        assert_eq!(decide(&both, None)?, Decision::AskAnother);
        let none_ready = [
            login("a", LoginPhase::AuthFailed),
            login("b", LoginPhase::Pending),
        ];
        assert_eq!(
            decide(&none_ready, None)?,
            Decision::SignIn(LoginName::new("a")?)
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_typed_existing_ready_name_is_the_smoke_job_login() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![
                login("alpha", LoginPhase::Ready),
                login("beta", LoginPhase::Ready),
            ]],
            vec![Some("y"), Some("beta")],
        );
        let (result, text) = run_wizard(&mut deps, &options(true, None)?).await;
        result?;
        assert_eq!(used(&deps), ["beta"], "{text}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_shell_that_ends_before_the_login_is_ready_gets_a_grace_period() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![
                vec![],
                vec![],
                vec![login("personal", LoginPhase::Pending)],
                vec![login("personal", LoginPhase::Ready)],
            ],
            vec![Some("")],
        );
        deps.shell.ends = true;
        let (result, text) = run_wizard(&mut deps, &options(true, None)?).await;
        result?;
        assert!(text.contains("login personal ready (1 of 5)"), "{text}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_not_ready_when_the_grace_runs_out_refuses_with_fixed_text() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![], vec![login("personal", LoginPhase::Pending)]],
            vec![Some("")],
        );
        deps.shell.ends = true;
        let (result, _) = run_wizard(&mut deps, &options(true, None)?).await;
        assert!(
            matches!(result, Err(CliError::Refused(LOGIN_NOT_READY))),
            "{result:?}"
        );
        assert_eq!(seen(&log), ["shell", "shell dropped"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_not_ready_at_the_wait_deadline_refuses_with_fixed_text() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![], vec![login("personal", LoginPhase::Pending)]],
            vec![Some("")],
        );
        let (result, _) = run_wizard(&mut deps, &options(true, None)?).await;
        assert!(
            matches!(result, Err(CliError::Refused(LOGIN_NOT_READY))),
            "{result:?}"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_login_the_job_account_cannot_read_refuses_before_the_smoke_job() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![
                vec![login("personal", LoginPhase::Ready)],
                vec![login("personal", LoginPhase::Unreadable)],
            ],
            vec![Some("n")],
        );
        let (result, _) = run_wizard(&mut deps, &options(true, None)?).await;
        assert!(matches!(result, Err(CliError::Refused(LOGIN_UNREADABLE))));
        assert_eq!(seen(&log), Vec::<&str>::new());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_login_drops_the_shell_before_the_smoke_job_starts() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![], vec![login("personal", LoginPhase::Ready)]],
            vec![Some("")],
        );
        let (result, _) = run_wizard(&mut deps, &options(true, None)?).await;
        result?;
        assert_eq!(seen(&log), ["shell", "shell dropped", "submit"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_smoke_job_that_fails_or_is_lost_ends_with_its_state() -> TestResult {
        for state in ["failed", "lost"] {
            let log = Log::default();
            let mut deps = deps(
                &log,
                vec![Some(view("ready"))],
                vec![vec![login("personal", LoginPhase::Ready)]],
                vec![],
            );
            deps.jobs.script = VecDeque::from([JobPhase::Running, JobPhase::Ended(state)]);
            let (result, _) = run_wizard(&mut deps, &options(true, None)?).await;
            assert!(
                matches!(result, Err(CliError::JobEnded(got)) if got == state),
                "{result:?}"
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_smoke_job_still_running_at_the_deadline_says_how_to_follow_it() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![login("personal", LoginPhase::Ready)]],
            vec![],
        );
        deps.jobs.script = VecDeque::from([JobPhase::Running]);
        let (result, text) = run_wizard(&mut deps, &options(true, None)?).await;
        assert!(
            matches!(result, Err(CliError::Refused(SMOKE_LATE))),
            "{result:?}"
        );
        assert!(text.contains("smoke job j-1 did not end in time"), "{text}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_rerun_with_a_named_login_that_is_not_ready_signs_in_again() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![
                vec![login("work", LoginPhase::AuthFailed)],
                vec![login("work", LoginPhase::Ready)],
            ],
            vec![],
        );
        let (result, _) = run_wizard(&mut deps, &options(true, Some("work"))?).await;
        result?;
        assert_eq!(seen(&log), ["shell", "shell dropped", "submit"]);
        assert_eq!(used(&deps), ["work"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_smoke_job_that_fails_on_an_expired_token_offers_a_new_sign_in_and_retries()
    -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![login("work", LoginPhase::Ready)]],
            vec![Some("y")],
        );
        deps.jobs.script = VecDeque::from([JobPhase::Ended("failed"), JobPhase::Succeeded]);
        deps.jobs.error = "API Error: 401 OAuth access token has expired".to_owned();
        deps.shell.ends = true;
        let (result, text) = run_wizard(&mut deps, &options(true, Some("work"))?).await;
        result?;
        assert!(
            text.contains("OAuth token of login work has expired"),
            "{text}"
        );
        assert_eq!(seen(&log), ["submit", "shell", "shell dropped", "submit"]);
        assert_eq!(used(&deps), ["work", "work"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_token_without_a_yes_ends_with_fixed_text_and_no_second_job() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![login("work", LoginPhase::Ready)]],
            vec![None],
        );
        deps.jobs.script = VecDeque::from([JobPhase::Ended("failed")]);
        deps.jobs.error = "API Error: 401 OAuth access token has expired".to_owned();
        let (result, _) = run_wizard(&mut deps, &options(true, Some("work"))?).await;
        assert!(
            matches!(result, Err(CliError::Refused(LOGIN_EXPIRED))),
            "{result:?}"
        );
        assert_eq!(seen(&log), ["submit"]);
        Ok(())
    }

    fn token_options(login: &str) -> Result<Options, CliError> {
        let mut options = options(true, Some(login))?;
        options.token = Some(SetupToken::new("canary_token-0123")?);
        Ok(options)
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_stores_in_the_box_instead_of_signing_in_and_never_prints() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![], vec![login("work", LoginPhase::Ready)]],
            vec![],
        );
        let (result, text) = run_wizard(&mut deps, &token_options("work")?).await;
        result?;
        assert_eq!(seen(&log), ["store token", "submit"]);
        assert!(text.contains("storing the setup token"), "{text}");
        assert!(!text.contains("canary_token"), "{text}");
        let stored = deps
            .shell
            .stored
            .lock()
            .map_err(|err| err.to_string())?
            .clone();
        assert_eq!(stored.len(), 1);
        assert!(!stored.join("").contains("canary_token"), "{stored:?}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn every_step_prints_one_timing_line_and_a_total_and_no_token() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![None, Some(view("starting")), Some(view("ready"))],
            vec![vec![], vec![login("work", LoginPhase::Ready)]],
            vec![],
        );
        let (result, text) = run_wizard(&mut deps, &token_options("work")?).await;
        result?;
        let labels = [
            "timing: add box ",
            "timing: box ready ",
            "timing: token stored ",
            "timing: login ready ",
            "timing: smoke job queued ",
            "timing: smoke job done ",
            "timing: total ",
        ];
        assert!(in_order(&text, &labels), "{text}");
        for label in labels {
            assert_eq!(text.matches(label).count(), 1, "{label}: {text}");
        }
        assert!(!text.contains("canary_token"), "{text}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_replaces_the_stored_one_when_the_login_is_already_ready() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![login("work", LoginPhase::Ready)]],
            vec![],
        );
        let (result, text) = run_wizard(&mut deps, &token_options("work")?).await;
        result?;
        assert_eq!(seen(&log), ["store token", "submit"]);
        assert!(text.contains("storing the setup token"), "{text}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_smoke_with_a_token_refuses_with_fixed_text() -> TestResult {
        let log = Log::default();
        let mut deps = deps(
            &log,
            vec![Some(view("ready"))],
            vec![vec![login("work", LoginPhase::Ready)]],
            vec![],
        );
        deps.jobs.script = VecDeque::from([JobPhase::Ended("failed")]);
        deps.jobs.error = "API Error: 401 OAuth access token has expired".to_owned();
        let (result, _) = run_wizard(&mut deps, &token_options("work")?).await;
        assert!(
            matches!(result, Err(CliError::Refused(TOKEN_EXPIRED))),
            "{result:?}"
        );
        assert_eq!(seen(&log), ["store token", "submit"]);
        Ok(())
    }

    #[test]
    fn the_typed_sign_in_command_creates_the_shared_directory_then_signs_in_then_opens_it_to_the_group()
    -> TestResult {
        let mut names: Vec<String> = (b'a'..=b'z')
            .chain(b'0'..=b'9')
            .map(|byte| format!("x{}", char::from(byte)))
            .collect();
        names.push("a-b-9".to_owned());
        names.push("a".repeat(fleet_core::MAX_LOGIN_NAME_BYTES));
        for name in names {
            let command = sign_in_command(&LoginName::new(&name)?);
            let (head, tail) = command
                .split_once("; ")
                .ok_or("the name ends at the first separator")?;
            assert_eq!(head, format!("d=~/.claude-logins/{name}"));
            assert_eq!(
                tail,
                "install -d -m 3770 \"$d\" && CLAUDE_CONFIG_DIR=\"$d\" claude auth login; s=$?; chmod 3770 \"$d\" && find \"$d\" -maxdepth 1 -user \"$(id -u)\" \\( -type d -exec chmod g+rwX {} + -o -type f -exec chmod g+rX {} + \\); c=$?; [ \"$s\" -eq 0 ] && [ \"$c\" -eq 0 ] && exit\n"
            );
        }
        Ok(())
    }

    struct SignIn {
        stdout: String,
        dir_mode: u32,
        file_mode: u32,
    }

    fn run_sign_in(
        claude_exit: i32,
        chmod_fails: bool,
    ) -> Result<SignIn, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir()?;
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin)?;
        let claude = bin.join("claude");
        std::fs::write(
            &claude,
            format!(
                "#!/bin/sh\ntouch \"$CLAUDE_CONFIG_DIR/.credentials.json\"\nexit {claude_exit}\n"
            ),
        )?;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
        if chmod_fails {
            let chmod = bin.join("chmod");
            std::fs::write(&chmod, "#!/bin/sh\nexit 1\n")?;
            std::fs::set_permissions(&chmod, std::fs::Permissions::from_mode(0o755))?;
        }
        let command = sign_in_command(&LoginName::new("probe")?);
        let script = format!("umask 077\n{command}echo shell-still-open\n");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH")?);
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("HOME", home.path())
            .env("PATH", path)
            .output()?;
        let dir = home.path().join(".claude-logins/probe");
        Ok(SignIn {
            stdout: String::from_utf8(out.stdout)?,
            dir_mode: std::fs::metadata(&dir)?.permissions().mode() & 0o7777,
            file_mode: std::fs::metadata(dir.join(".credentials.json"))?
                .permissions()
                .mode()
                & 0o7777,
        })
    }

    #[test]
    fn the_shell_closes_after_a_successful_sign_in() -> TestResult {
        let run = run_sign_in(0, false)?;
        assert_eq!(run.stdout, "");
        assert_eq!(run.dir_mode & 0o3770, 0o3770);
        assert_eq!(run.file_mode & 0o060, 0o040);
        Ok(())
    }

    #[test]
    fn the_shell_stays_open_after_a_failed_sign_in() -> TestResult {
        let run = run_sign_in(1, false)?;
        assert_eq!(run.stdout, "shell-still-open\n");
        assert_eq!(run.dir_mode & 0o3770, 0o3770);
        assert_eq!(run.file_mode & 0o060, 0o040);
        Ok(())
    }

    #[test]
    fn the_shell_stays_open_when_the_group_fix_fails() -> TestResult {
        let run = run_sign_in(0, true)?;
        assert_eq!(run.stdout, "shell-still-open\n");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn the_smoke_job_is_read_at_the_job_poll_and_a_failed_read_retries_at_the_slow_poll()
    -> TestResult {
        let limits = Limits {
            poll: Duration::from_secs(60),
            job_poll: Duration::from_millis(10),
            job_wait: Duration::from_mins(10),
            ..limits()
        };
        let options = options(true, None)?;
        let login = LoginName::new("personal")?;
        let scrub = Scrub::default();
        let run = |fail: Vec<usize>| {
            let mut jobs = FakeJobs {
                log: Log::default(),
                script: VecDeque::from([JobPhase::Queued, JobPhase::Running, JobPhase::Succeeded]),
                fail,
                calls: 0,
                used: Arc::default(),
                error: String::new(),
            };
            let (options, login, scrub) = (&options, &login, &scrub);
            async move {
                let mut timer = Timer::new();
                let mut out = Vec::new();
                let started = Instant::now();
                smoke_step(
                    &mut jobs,
                    Some(login),
                    options,
                    limits,
                    scrub,
                    (&mut timer, &mut out),
                )
                .await?;
                Ok::<_, CliError>(started.elapsed())
            }
        };
        assert!(run(vec![]).await? < Duration::from_secs(1));
        assert!(run(vec![1]).await? >= Duration::from_secs(60));
        Ok(())
    }

    #[test]
    fn the_smoke_job_is_read_more_often_than_the_slow_waits() {
        let limits = Limits::default();
        assert!(limits.job_poll <= Duration::from_millis(500));
        assert!(limits.job_poll < limits.poll);
    }

    #[test]
    fn hostile_answers_never_become_a_login_name() {
        let long = "a".repeat(MAX_ANSWER_BYTES + 1);
        for answer in [
            "../x",
            "a/b",
            "A",
            "-x",
            "a b",
            "é",
            "a\u{0}b",
            "a.b",
            &long[..33],
        ] {
            assert!(
                login_name_from(Some(answer.to_owned())).is_err(),
                "{answer:?}"
            );
        }
        assert!(login_name_from(Some("  ".to_owned())).is_ok());
        assert!(login_name_from(None).is_err());
        let mut input = long.as_bytes();
        assert!(matches!(read_line(&mut input), Err(CliError::Usage(_))));
        let mut input: &[u8] = b"work\r\n";
        assert_eq!(
            read_line(&mut input).ok().flatten().as_deref(),
            Some("work\r")
        );
    }
}
