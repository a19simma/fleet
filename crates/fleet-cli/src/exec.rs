//! `fleet exec [JOB_ID] [--as-admin]`: opens a shell in the caller's Managed Box or in one of its
//! running Jobs (ADR-0090, ADR-0096).
//!
//! `ListShellTargets` supplies the choices. One target, or an explicit job id, skips the picker.
//! Several targets without a terminal on standard input refuse with fixed text. Every printed
//! server field goes through [`Scrub`]. A refusal prints fixed text and never a server message
//! or the job id the User typed. Shell output is the User's own session and is written as the
//! bytes arrive, so a terminal program works; no byte of it is logged. The terminal leaves raw
//! mode on every exit path through a drop guard, including a panic and a signal.
//!
//! The picker is a `nucleo-picker` fuzzy finder drawn on standard error. It needs a terminal on
//! standard input and standard error and a `TERM` that is set and not `dumb`. Without them, or
//! when the fuzzy picker cannot start, a numbered list on the terminal takes its place. The
//! fuzzy picker tears down its own raw mode and alternate screen, on return and on panic,
//! before the shell session enters raw mode. The [`Picker`] trait is the seam between them.

use std::future::Future;
use std::io::{IsTerminal, Read, Write};
use std::time::Duration;

use clap::Args;
use fleet_core::SHELL_FRAME_MAX;
use fleet_proto::v1::fleet_box_shell_client::FleetBoxShellClient;
use fleet_proto::v1::shell_client_frame::Frame as ClientFrame;
use fleet_proto::v1::shell_server_frame::Frame as ServerFrame;
use fleet_proto::v1::shell_target::Target;
use fleet_proto::v1::{
    ListShellTargetsRequest, ShellBoxHome, ShellClientFrame, ShellEndReason, ShellEnded,
    ShellJobTarget, ShellOpen, ShellResize, ShellTarget, ShellTargetInfo,
};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::{Code, Status};

use super::{Bearer, CliError, Scrub};

/// A `FleetBoxShell` client carrying the bearer token.
pub(crate) type ShellClient = FleetBoxShellClient<InterceptedService<Channel, Bearer>>;

const CLIENT_KIND: &str = "cli";
const CHANNEL_DEPTH: usize = 8;
const MAX_DIMENSION: u32 = 1000;
const DEFAULT_COLS: u32 = 80;
const DEFAULT_ROWS: u32 = 24;
const MAX_ANSWER_BYTES: usize = 16;

const NO_TARGETS: &str = "you have no ready box or running job to open, run: fleet box status";
const NEEDS_TERMINAL: &str =
    "several shell targets and no terminal on standard input, name a job: fleet exec <job-id>";
const NOT_CHOSEN: &str = "no shell target chosen";
const NO_JOB: &str = "no running job with that id in your box";
const NO_BOX: &str = "you have no box, run: fleet box add";
const NOT_PERMITTED: &str =
    "a per-user API token and your own box are required, admins need --as-admin";
const SHELL_OFF: &str = "the box shell is off on this server, or your box is not ready";
const SHELL_BUSY: &str = "a shell is already open in this box";
const UNAUTHENTICATED: &str = "the server refused the token";
const UNAVAILABLE: &str = "the server is unavailable";
const REQUEST_FAILED: &str = "the shell request failed";
const STREAM_FAILED: &str = "the shell connection failed";
const CLOSED: &str = "the shell connection closed";
const INTERRUPTED: &str = "interrupted";
const NO_EXIT_CODE: &str = "the shell ended without an exit code";
const END_CLOSED: &str = "the shell was closed";
const END_IDLE: &str = "the shell closed after sitting idle";
const END_HARD_LIMIT: &str = "the shell closed at the session time limit";
const END_BOX_GONE: &str = "the shell closed because the box is gone";
const END_PAIRING: &str = "the box did not answer, try again";
const END_REFUSED: &str = "the box refused the shell";
const END_UNKNOWN: &str = "the shell ended";
const BAD_CHOICE: &str = "that is not a listed number";
#[cfg(not(unix))]
const UNSUPPORTED: &str = "fleet exec is not supported on this platform";

/// Arguments of `fleet exec`.
#[derive(Debug, Args)]
pub struct ExecArgs {
    /// Open the shell in the running Job with this id. Without it, pick from your box and its
    /// running Jobs.
    #[arg(value_name = "JOB_ID")]
    pub job_id: Option<String>,
    /// Use the admin override: list and open any box. The audit row records it.
    #[arg(long)]
    pub as_admin: bool,
}

/// One thing a shell can open in: a box home or a running Job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    box_name: String,
    job_id: Option<String>,
    repo: String,
    login: String,
    age_ms: u64,
}

impl Entry {
    fn from_info(info: ShellTargetInfo) -> Option<Self> {
        let job_id = match info.target?.target? {
            Target::BoxHome(_) => None,
            Target::Job(job) => Some(job.job_id),
        };
        Some(Self {
            box_name: info.box_name,
            job_id,
            repo: info.repo,
            login: info.claude_login,
            age_ms: info.age_ms,
        })
    }

    fn label(&self, scrub: &Scrub) -> String {
        let age = age(self.age_ms);
        let box_name = scrub.ident(&self.box_name);
        self.job_id.as_ref().map_or_else(
            || format!("box {box_name}  age {age}"),
            |id| {
                let login = if self.login.is_empty() {
                    "-".to_owned()
                } else {
                    scrub.free(&self.login)
                };
                format!(
                    "job {}  box {box_name}  repo {}  login {login}  age {age}",
                    scrub.ident(id),
                    scrub.free(&self.repo),
                )
            },
        )
    }
}

fn age(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Chooses one entry from a list of printed labels.
pub(crate) trait Picker {
    /// Shows `labels` and returns the index the User chose, or `None` when the User chose
    /// nothing.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the terminal cannot be read or written, or the answer names no
    /// label.
    fn pick(&mut self, labels: &[String]) -> Result<Option<usize>, CliError>;
}

/// Picks the target to open. A single entry is chosen without asking. With several, a terminal
/// on standard input is required and `picker` decides.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text when there is no entry, when there are several
/// and `interactive` is false, or when the picker returns nothing or an index outside the list.
pub(crate) fn select(
    mut entries: Vec<Entry>,
    scrub: &Scrub,
    interactive: bool,
    picker: &mut impl Picker,
) -> Result<Entry, CliError> {
    if entries.len() <= 1 {
        return entries.pop().ok_or(CliError::Refused(NO_TARGETS));
    }
    if !interactive {
        return Err(CliError::Refused(NEEDS_TERMINAL));
    }
    let labels: Vec<String> = entries.iter().map(|entry| entry.label(scrub)).collect();
    let chosen = picker
        .pick(&labels)?
        .filter(|index| *index < entries.len())
        .ok_or(CliError::Refused(NOT_CHOSEN))?;
    Ok(entries.swap_remove(chosen))
}

/// A numbered list on `out` and one answer line read from `input`.
pub(crate) struct NumberedPicker<'a, R: Read, W: Write> {
    input: &'a mut R,
    out: &'a mut W,
}

impl<R: Read, W: Write> Picker for NumberedPicker<'_, R, W> {
    fn pick(&mut self, labels: &[String]) -> Result<Option<usize>, CliError> {
        for (number, label) in labels.iter().enumerate() {
            writeln!(self.out, "{}) {label}", number + 1)?;
        }
        write!(self.out, "choose 1-{}: ", labels.len())?;
        self.out.flush()?;
        let answer = read_answer(&mut *self.input)?;
        let text = answer.trim_ascii();
        if text.is_empty() {
            return Ok(None);
        }
        let number = Some(text)
            .filter(|text| text.len() <= MAX_ANSWER_BYTES && text.iter().all(u8::is_ascii_digit))
            .and_then(|text| std::str::from_utf8(text).ok())
            .and_then(|text| text.parse::<usize>().ok())
            .filter(|number| (1..=labels.len()).contains(number))
            .ok_or(CliError::Refused(BAD_CHOICE))?;
        Ok(Some(number - 1))
    }
}

fn read_answer(input: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let cap = MAX_ANSWER_BYTES + 1;
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while answer.len() < cap {
        match input.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => answer.push(byte[0]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(answer)
}

/// Which picker `fleet exec` shows.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickerKind {
    /// The `nucleo-picker` fuzzy finder.
    Fuzzy,
    /// The numbered list.
    Numbered,
}

/// What the local terminal offers a picker.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Capabilities {
    pub(crate) stdin_tty: bool,
    pub(crate) stderr_tty: bool,
    pub(crate) term_usable: bool,
}

/// Chooses the picker. The fuzzy picker needs keys from standard input, a screen on standard
/// error and a usable `TERM`.
#[cfg(unix)]
pub(crate) const fn picker_kind(caps: Capabilities) -> PickerKind {
    if caps.stdin_tty && caps.stderr_tty && caps.term_usable {
        PickerKind::Fuzzy
    } else {
        PickerKind::Numbered
    }
}

/// True when `term` names a terminal that can draw a full-screen picker.
#[cfg(unix)]
pub(crate) fn term_usable(term: Option<&std::ffi::OsStr>) -> bool {
    term.is_some_and(|term| !term.is_empty() && term != "dumb")
}

#[cfg(unix)]
struct Row;

#[cfg(unix)]
impl nucleo_picker::Render<(usize, String)> for Row {
    type Str<'a> = &'a str;

    fn render<'a>(&self, item: &'a (usize, String)) -> Self::Str<'a> {
        &item.1
    }
}

#[cfg(unix)]
fn pick_fuzzy(labels: &[String]) -> Result<Option<usize>, nucleo_picker::error::PickError> {
    let mut picker = nucleo_picker::Picker::new(Row);
    picker.push_batch(labels.iter().cloned().enumerate());
    Ok(picker.pick()?.map(|(index, _)| *index))
}

/// The fuzzy picker with the numbered list behind it. A Ctrl-C in the fuzzy picker chooses
/// nothing. Any other failure to run it falls back to the numbered list.
#[cfg(unix)]
pub(crate) struct Chooser<'a, R: Read, W: Write> {
    kind: PickerKind,
    numbered: NumberedPicker<'a, R, W>,
}

#[cfg(unix)]
impl<R: Read, W: Write> Picker for Chooser<'_, R, W> {
    fn pick(&mut self, labels: &[String]) -> Result<Option<usize>, CliError> {
        if self.kind == PickerKind::Fuzzy {
            match pick_fuzzy(labels) {
                Ok(chosen) => return Ok(chosen),
                Err(nucleo_picker::error::PickError::UserInterrupted) => return Ok(None),
                Err(_) => {}
            }
        }
        self.numbered.pick(labels)
    }
}

/// What a terminal reports while a shell runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// The window changed size.
    Resized,
    /// The process was asked to stop.
    Interrupted,
}

/// The local terminal: its size, raw mode and the events that reach the shell loop.
pub(crate) trait Terminal {
    /// Columns and rows, or `None` when standard input is not a terminal.
    fn size(&self) -> Option<(u16, u16)>;

    /// Switches to raw mode. Does nothing without a terminal.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Io`] when the terminal attributes cannot be read or set.
    fn enter_raw(&mut self) -> Result<(), CliError>;

    /// Restores the mode saved by [`Terminal::enter_raw`]. Safe to call without it.
    fn leave_raw(&mut self);

    /// Waits for the next resize or stop request.
    fn event(&mut self) -> impl Future<Output = Event> + Send;
}

struct RawGuard<T: Terminal> {
    term: T,
    raw: bool,
}

impl<T: Terminal> RawGuard<T> {
    fn enter(&mut self) -> Result<(), CliError> {
        self.term.enter_raw()?;
        self.raw = true;
        Ok(())
    }
}

impl<T: Terminal> Drop for RawGuard<T> {
    fn drop(&mut self) {
        if self.raw {
            self.term.leave_raw();
        }
    }
}

/// Where a shell reads and writes: the terminal, a starter for the input channel and the output.
///
/// `input` runs once the shell is open, so a refused open reads nothing from standard input.
pub(crate) struct Console<T, F, O> {
    pub(crate) term: T,
    pub(crate) input: F,
    pub(crate) output: O,
}

/// Settings of one `fleet exec` run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    pub(crate) interactive: bool,
    pub(crate) deadline: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Chosen {
    box_name: String,
    job_id: Option<String>,
}

fn dims(size: Option<(u16, u16)>) -> (u32, u32) {
    let (cols, rows) = size.map_or((DEFAULT_COLS, DEFAULT_ROWS), |(cols, rows)| {
        (u32::from(cols), u32::from(rows))
    });
    let fit = |value: u32, default: u32| {
        if value == 0 {
            default
        } else {
            value.min(MAX_DIMENSION)
        }
    };
    (fit(cols, DEFAULT_COLS), fit(rows, DEFAULT_ROWS))
}

fn open_frame(chosen: &Chosen, as_admin: bool, (cols, rows): (u32, u32)) -> ShellClientFrame {
    let target = chosen.job_id.as_ref().map_or_else(
        || Target::BoxHome(ShellBoxHome {}),
        |job_id| {
            Target::Job(ShellJobTarget {
                job_id: job_id.clone(),
            })
        },
    );
    ShellClientFrame {
        frame: Some(ClientFrame::Open(ShellOpen {
            box_name: chosen.box_name.clone(),
            target: Some(ShellTarget {
                target: Some(target),
            }),
            cols,
            rows,
            as_admin,
            client_kind: CLIENT_KIND.to_owned(),
        })),
    }
}

fn refuse_list(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => NOT_PERMITTED,
        Code::FailedPrecondition => SHELL_OFF,
        Code::Unauthenticated => UNAUTHENTICATED,
        Code::Unavailable => UNAVAILABLE,
        _ => REQUEST_FAILED,
    })
}

fn refuse_open(status: &Status, job: bool) -> CliError {
    CliError::Refused(match status.code() {
        Code::NotFound if job => NO_JOB,
        Code::NotFound => NO_BOX,
        Code::PermissionDenied => NOT_PERMITTED,
        Code::FailedPrecondition => SHELL_OFF,
        Code::AlreadyExists => SHELL_BUSY,
        Code::Unauthenticated => UNAUTHENTICATED,
        Code::Unavailable => UNAVAILABLE,
        _ => REQUEST_FAILED,
    })
}

fn refuse_stream(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::Unavailable => UNAVAILABLE,
        _ => STREAM_FAILED,
    })
}

fn ended(frame: &ShellEnded) -> Result<(), CliError> {
    match ShellEndReason::try_from(frame.reason) {
        Ok(ShellEndReason::Exited) => match frame.exit_code {
            Some(0) => Ok(()),
            Some(code) => Err(CliError::ShellExit(u8::try_from(code).unwrap_or(1))),
            None => Err(CliError::Refused(NO_EXIT_CODE)),
        },
        Ok(ShellEndReason::ClientClosed) => Err(CliError::Refused(END_CLOSED)),
        Ok(ShellEndReason::Idle) => Err(CliError::Refused(END_IDLE)),
        Ok(ShellEndReason::HardLimit) => Err(CliError::Refused(END_HARD_LIMIT)),
        Ok(ShellEndReason::BoxGone) => Err(CliError::Refused(END_BOX_GONE)),
        Ok(ShellEndReason::PairingExpired) => Err(CliError::Refused(END_PAIRING)),
        Ok(ShellEndReason::Refused) => Err(CliError::Refused(END_REFUSED)),
        Ok(ShellEndReason::Unspecified) | Err(_) => Err(CliError::Refused(END_UNKNOWN)),
    }
}

pub(crate) async fn bounded<F: Future>(
    deadline: Option<Duration>,
    call: F,
) -> Result<F::Output, CliError> {
    match deadline {
        Some(limit) => tokio::time::timeout(limit, call)
            .await
            .map_err(|_| CliError::Refused(UNAVAILABLE)),
        None => Ok(call.await),
    }
}

async fn list(
    client: &mut ShellClient,
    as_admin: bool,
    deadline: Option<Duration>,
) -> Result<Vec<Entry>, CliError> {
    let reply = bounded(
        deadline,
        client.list_shell_targets(ListShellTargetsRequest { as_admin }),
    )
    .await?
    .map_err(|status| refuse_list(&status))?
    .into_inner();
    Ok(reply
        .targets
        .into_iter()
        .filter_map(Entry::from_info)
        .collect())
}

async fn send(frames: &mpsc::Sender<ShellClientFrame>, frame: ClientFrame) -> Result<(), CliError> {
    frames
        .send(ShellClientFrame { frame: Some(frame) })
        .await
        .map_err(|_| CliError::Refused(CLOSED))
}

async fn session<T, F, O>(
    client: &mut ShellClient,
    open: (&Chosen, bool),
    settings: Settings,
    console: Console<T, F, O>,
    typed_ahead: Vec<u8>,
) -> Result<(), CliError>
where
    T: Terminal,
    F: FnOnce() -> mpsc::Receiver<Vec<u8>>,
    O: AsyncWrite + Unpin,
{
    let mut typed_ahead = Some(typed_ahead).filter(|bytes| !bytes.is_empty());
    let (chosen, as_admin) = open;
    let Console {
        term,
        input,
        mut output,
    } = console;
    let size = dims(term.size());
    let mut guard = RawGuard { term, raw: false };
    let (frames, queued) = mpsc::channel(CHANNEL_DEPTH);
    frames
        .send(open_frame(chosen, as_admin, size))
        .await
        .map_err(|_| CliError::Refused(CLOSED))?;
    let mut inbound = bounded(
        settings.deadline,
        client.open_shell(ReceiverStream::new(queued)),
    )
    .await?
    .map_err(|status| refuse_open(&status, chosen.job_id.is_some()))?
    .into_inner();
    let mut input = Some(input);
    let mut typed: Option<mpsc::Receiver<Vec<u8>>> = None;
    loop {
        tokio::select! {
            frame = inbound.message() => {
                let frame = frame.map_err(|status| refuse_stream(&status))?;
                match frame.ok_or(CliError::Refused(CLOSED))?.frame {
                    Some(ServerFrame::Opened(_)) => {
                        guard.enter()?;
                        if let Some(bytes) = typed_ahead.take() {
                            for piece in bytes.chunks(SHELL_FRAME_MAX) {
                                send(&frames, ClientFrame::Data(piece.to_vec())).await?;
                            }
                        }
                        typed = input.take().map(|start| start());
                    }
                    Some(ServerFrame::Data(bytes)) => {
                        output.write_all(&bytes).await?;
                        output.flush().await?;
                    }
                    Some(ServerFrame::Ended(frame)) => return ended(&frame),
                    None => {}
                }
            }
            chunk = async { typed.as_mut()?.recv().await }, if typed.is_some() => {
                match chunk {
                    Some(bytes) => {
                        for piece in bytes.chunks(SHELL_FRAME_MAX) {
                            send(&frames, ClientFrame::Data(piece.to_vec())).await?;
                        }
                    }
                    None => typed = None,
                }
            }
            event = guard.term.event() => match event {
                Event::Resized => {
                    let (cols, rows) = dims(guard.term.size());
                    send(&frames, ClientFrame::Resize(ShellResize { cols, rows })).await?;
                }
                Event::Interrupted => return Err(CliError::Refused(INTERRUPTED)),
            },
        }
    }
}

/// Lists targets, chooses one and runs the shell until it ends.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for every server refusal and for a shell that
/// ended other than by exit, [`CliError::ShellExit`] for a shell that exited non-zero and
/// [`CliError::Io`] when the terminal fails.
pub(crate) async fn run<T, F, O>(
    client: &mut ShellClient,
    scrub: &Scrub,
    args: ExecArgs,
    picker: &mut impl Picker,
    settings: Settings,
    console: Console<T, F, O>,
) -> Result<(), CliError>
where
    T: Terminal,
    F: FnOnce() -> mpsc::Receiver<Vec<u8>>,
    O: AsyncWrite + Unpin,
{
    let ExecArgs { job_id, as_admin } = args;
    let chosen = match job_id {
        Some(job_id) if !as_admin => Chosen {
            box_name: String::new(),
            job_id: Some(job_id),
        },
        Some(job_id) => list(client, as_admin, settings.deadline)
            .await?
            .into_iter()
            .find(|entry| entry.job_id.as_deref() == Some(job_id.as_str()))
            .map(|entry| Chosen {
                box_name: entry.box_name,
                job_id: entry.job_id,
            })
            .ok_or(CliError::Refused(NO_JOB))?,
        None => {
            let entries = list(client, as_admin, settings.deadline).await?;
            let entry = select(entries, scrub, settings.interactive, picker)?;
            Chosen {
                box_name: entry.box_name,
                job_id: entry.job_id,
            }
        }
    };
    session(client, (&chosen, as_admin), settings, console, Vec::new()).await
}

/// Opens the caller's own box home, sends `typed_ahead` as the first input and runs the shell
/// until it ends. Nothing is listed or picked.
///
/// The standard input reader thread that [`system`] starts has no way to stop. After this call
/// returns it swallows the next chunk the User types, so the caller reads no more standard input.
///
/// # Errors
///
/// Returns the errors of [`run`].
#[cfg(unix)]
pub(crate) async fn open_home(
    client: &mut ShellClient,
    (tty, deadline): (bool, Option<Duration>),
    typed_ahead: Vec<u8>,
) -> Result<(), CliError> {
    let console = Console {
        term: system::SystemTerminal::new(tty)?,
        input: system::start_input,
        output: tokio::io::stdout(),
    };
    let chosen = Chosen {
        box_name: String::new(),
        job_id: None,
    };
    let settings = Settings {
        interactive: tty,
        deadline,
    };
    session(client, (&chosen, false), settings, console, typed_ahead).await
}

/// Refuses the box home shell where raw terminal mode is not built.
///
/// # Errors
///
/// Always returns [`CliError::Refused`].
#[cfg(not(unix))]
pub(crate) async fn open_home(
    client: &mut ShellClient,
    (tty, deadline): (bool, Option<Duration>),
    typed_ahead: Vec<u8>,
) -> Result<(), CliError> {
    let _ = (client, tty, deadline, typed_ahead);
    Err(CliError::Refused(UNSUPPORTED))
}

#[cfg(unix)]
mod system {
    use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};
    use tokio::signal::unix::{Signal, SignalKind, signal};
    use tokio::sync::mpsc;

    use super::{CliError, Event, Terminal};
    use fleet_core::SHELL_FRAME_MAX;

    pub(super) struct SystemTerminal {
        tty: bool,
        saved: Option<Termios>,
        winch: Signal,
        interrupt: Signal,
        terminate: Signal,
    }

    impl SystemTerminal {
        pub(super) fn new(tty: bool) -> Result<Self, CliError> {
            Ok(Self {
                tty,
                saved: None,
                winch: signal(SignalKind::window_change())?,
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
    }

    impl Terminal for SystemTerminal {
        fn size(&self) -> Option<(u16, u16)> {
            if !self.tty {
                return None;
            }
            tcgetwinsize(std::io::stdin())
                .ok()
                .map(|size| (size.ws_col, size.ws_row))
        }

        fn enter_raw(&mut self) -> Result<(), CliError> {
            if !self.tty || self.saved.is_some() {
                return Ok(());
            }
            let saved = tcgetattr(std::io::stdin()).map_err(std::io::Error::from)?;
            let mut raw = saved.clone();
            raw.make_raw();
            tcsetattr(std::io::stdin(), OptionalActions::Flush, &raw)
                .map_err(std::io::Error::from)?;
            self.saved = Some(saved);
            Ok(())
        }

        fn leave_raw(&mut self) {
            if let Some(saved) = self.saved.take() {
                let _ = tcsetattr(std::io::stdin(), OptionalActions::Flush, &saved);
            }
        }

        async fn event(&mut self) -> Event {
            tokio::select! {
                _ = self.winch.recv() => Event::Resized,
                _ = self.interrupt.recv() => Event::Interrupted,
                _ = self.terminate.recv() => Event::Interrupted,
            }
        }
    }

    pub(super) fn start_input() -> mpsc::Receiver<Vec<u8>> {
        let (chunks, received) = mpsc::channel(super::CHANNEL_DEPTH);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; SHELL_FRAME_MAX];
            loop {
                match rustix::io::read(std::io::stdin(), &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = buf.get(..n).map(<[u8]>::to_vec).unwrap_or_default();
                        if chunks.blocking_send(chunk).is_err() {
                            break;
                        }
                    }
                    Err(rustix::io::Errno::INTR) => {}
                    Err(_) => break,
                }
            }
        });
        received
    }
}

/// Runs `fleet exec` on the real terminal.
///
/// # Errors
///
/// Returns the errors of [`run`], and [`CliError::Io`] when signal handlers cannot be set up.
#[cfg(unix)]
pub(crate) async fn command(
    args: ExecArgs,
    shell: &mut ShellClient,
    scrub: &Scrub,
    (tty, deadline): (bool, Option<Duration>),
    (stdin, out): (&mut impl Read, &mut impl Write),
) -> Result<(), CliError> {
    let console = Console {
        term: system::SystemTerminal::new(tty)?,
        input: system::start_input,
        output: tokio::io::stdout(),
    };
    let kind = picker_kind(Capabilities {
        stdin_tty: tty,
        stderr_tty: std::io::stderr().is_terminal(),
        term_usable: term_usable(std::env::var_os("TERM").as_deref()),
    });
    let mut picker = Chooser {
        kind,
        numbered: NumberedPicker { input: stdin, out },
    };
    let settings = Settings {
        interactive: tty,
        deadline,
    };
    run(shell, scrub, args, &mut picker, settings, console).await
}

/// Refuses `fleet exec` where raw terminal mode is not built.
///
/// # Errors
///
/// Always returns [`CliError::Refused`].
#[cfg(not(unix))]
pub(crate) async fn command(
    args: ExecArgs,
    shell: &mut ShellClient,
    scrub: &Scrub,
    (tty, deadline): (bool, Option<Duration>),
    (stdin, out): (&mut impl Read, &mut impl Write),
) -> Result<(), CliError> {
    let _ = (args, shell, scrub, tty, deadline, stdin, out);
    Err(CliError::Refused(UNSUPPORTED))
}

#[cfg(test)]
mod tests {
    //! Target selection, the fixed refusals against an in-process `FleetBoxShell` stub, and the
    //! terminal restore on a failing shell.

    use std::sync::{Arc, Mutex};

    use clap::Parser;
    use fleet_proto::v1::fleet_box_shell_server::{FleetBoxShell, FleetBoxShellServer};
    use fleet_proto::v1::{
        ListShellTargetsReply, ShellBoxFrame, ShellOpened, ShellRelayFrame, ShellServerFrame,
    };
    use tokio::net::TcpListener;
    use tonic::codegen::BoxStream;
    use tonic::codegen::tokio_stream::wrappers::TcpListenerStream;
    use tonic::metadata::MetadataValue;
    use tonic::transport::Endpoint;
    use tonic::{Request, Response, Streaming};

    use super::*;
    use crate::Cli;

    const TOKEN: &str = "user-api-token-0123456789";
    const LEAKY: &str = "job j9 belongs to user 7";

    struct Never;

    impl Picker for Never {
        fn pick(&mut self, _: &[String]) -> Result<Option<usize>, CliError> {
            Err(CliError::Refused("picker must not run"))
        }
    }

    struct Choose(usize);

    impl Picker for Choose {
        fn pick(&mut self, labels: &[String]) -> Result<Option<usize>, CliError> {
            assert_eq!(labels.len(), 2);
            Ok(Some(self.0))
        }
    }

    fn entry(box_name: &str, job_id: Option<&str>) -> Entry {
        Entry {
            box_name: box_name.to_owned(),
            job_id: job_id.map(str::to_owned),
            repo: "org/repo".to_owned(),
            login: "work".to_owned(),
            age_ms: 125_000,
        }
    }

    #[derive(Clone)]
    struct Stub {
        targets: Vec<ShellTargetInfo>,
        open: Result<Vec<Result<ShellServerFrame, Status>>, Status>,
        opens: Arc<Mutex<Vec<ShellOpen>>>,
    }

    #[tonic::async_trait]
    impl FleetBoxShell for Stub {
        type OpenShellStream = BoxStream<ShellServerFrame>;
        type ServeShellStream = BoxStream<ShellRelayFrame>;

        async fn open_shell(
            &self,
            request: Request<Streaming<ShellClientFrame>>,
        ) -> Result<Response<Self::OpenShellStream>, Status> {
            let mut inbound = request.into_inner();
            if let Some(ShellClientFrame {
                frame: Some(ClientFrame::Open(open)),
            }) = inbound.message().await?
            {
                self.opens.lock().unwrap().push(open);
            }
            let frames = self.open.clone()?;
            Ok(Response::new(Box::pin(tokio_stream::iter(frames))))
        }

        async fn serve_shell(
            &self,
            _: Request<Streaming<ShellBoxFrame>>,
        ) -> Result<Response<Self::ServeShellStream>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn list_shell_targets(
            &self,
            _: Request<ListShellTargetsRequest>,
        ) -> Result<Response<ListShellTargetsReply>, Status> {
            Ok(Response::new(ListShellTargetsReply {
                targets: self.targets.clone(),
            }))
        }
    }

    async fn serve(stub: Stub) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetBoxShellServer::new(stub))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        url
    }

    async fn exec(stub: Stub, args: &[&str]) -> CliError {
        let url = serve(stub).await;
        let mut full = vec!["fleet", "--server", &url, "exec"];
        full.extend_from_slice(args);
        let cli = Cli::try_parse_from(full).unwrap();
        let mut out = Vec::new();
        crate::run_with_tty(
            cli,
            |name| (name == "FLEET_CLIENT_TOKEN").then(|| TOKEN.to_owned()),
            false,
            false,
            false,
            &mut b"".as_slice(),
            &mut out,
        )
        .await
        .unwrap_err()
    }

    fn stub(
        targets: Vec<ShellTargetInfo>,
        open: Result<Vec<Result<ShellServerFrame, Status>>, Status>,
    ) -> Stub {
        Stub {
            targets,
            open,
            opens: Arc::default(),
        }
    }

    #[test]
    fn one_target_skips_the_picker_and_several_go_to_it() {
        let scrub = Scrub::default();
        let only = select(vec![entry("sbx-a", None)], &scrub, false, &mut Never).unwrap();
        assert_eq!(only, entry("sbx-a", None));
        let several = vec![entry("sbx-a", None), entry("sbx-a", Some("j1"))];
        let chosen = select(several, &scrub, true, &mut Choose(1)).unwrap();
        assert_eq!(chosen.job_id.as_deref(), Some("j1"));
    }

    #[test]
    fn several_targets_without_a_terminal_refuse_before_the_picker() {
        let several = vec![entry("sbx-a", None), entry("sbx-a", Some("j1"))];
        let refused = select(several, &Scrub::default(), false, &mut Never).unwrap_err();
        assert!(matches!(refused, CliError::Refused(NEEDS_TERMINAL)));
        assert!(!NEEDS_TERMINAL.contains("sbx-a"));
    }

    #[tokio::test]
    async fn no_box_refuses_with_the_fixed_text() {
        let refused = exec(stub(Vec::new(), Ok(Vec::new())), &[]).await;
        assert!(matches!(refused, CliError::Refused(NO_TARGETS)));
    }

    #[tokio::test]
    async fn a_job_that_is_not_running_refuses_without_echoing_the_id() {
        let stub = stub(
            Vec::new(),
            Err(Status::not_found("job is not running in this box")),
        );
        let opens = stub.opens.clone();
        let refused = exec(stub, &["j1"]).await;
        assert!(matches!(refused, CliError::Refused(NO_JOB)));
        assert!(!refused.to_string().contains("j1"));
        let opens = opens.lock().unwrap().clone();
        assert_eq!(opens.len(), 1);
        assert_eq!(opens[0].box_name, "");
        assert!(!opens[0].as_admin);
    }

    #[tokio::test]
    async fn a_job_of_another_user_prints_neither_the_server_text_nor_the_id() {
        let refused = exec(stub(Vec::new(), Err(Status::not_found(LEAKY))), &["j9"]).await;
        let text = refused.to_string();
        assert_eq!(text, NO_JOB);
        assert!(!text.contains("j9") && !text.contains("user 7"));
    }

    #[cfg(unix)]
    #[test]
    fn the_fuzzy_picker_needs_both_terminals_and_a_usable_term() {
        let caps = |stdin_tty, stderr_tty, term: Option<&str>| {
            picker_kind(Capabilities {
                stdin_tty,
                stderr_tty,
                term_usable: term_usable(term.map(std::ffi::OsStr::new)),
            })
        };
        assert_eq!(caps(true, true, Some("xterm-256color")), PickerKind::Fuzzy);
        assert_eq!(caps(true, true, Some("dumb")), PickerKind::Numbered);
        assert_eq!(caps(true, true, None), PickerKind::Numbered);
        assert_eq!(caps(true, false, Some("xterm")), PickerKind::Numbered);
        assert_eq!(caps(false, true, Some("xterm")), PickerKind::Numbered);
    }

    #[test]
    fn numbered_picker_reads_one_bounded_answer() {
        let labels = vec!["a".to_owned(), "b".to_owned()];
        let mut out = Vec::new();
        let mut input = b"2\n".as_slice();
        let mut picker = NumberedPicker {
            input: &mut input,
            out: &mut out,
        };
        assert_eq!(picker.pick(&labels).unwrap(), Some(1));
        let mut hostile = b"1\x1b[2J00000000000000000\n".as_slice();
        let mut picker = NumberedPicker {
            input: &mut hostile,
            out: &mut out,
        };
        assert!(matches!(
            picker.pick(&labels),
            Err(CliError::Refused(BAD_CHOICE))
        ));
    }

    struct Fake {
        log: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Terminal for Fake {
        fn size(&self) -> Option<(u16, u16)> {
            Some((100, 30))
        }

        fn enter_raw(&mut self) -> Result<(), CliError> {
            if let Ok(mut log) = self.log.lock() {
                log.push("enter");
            }
            Ok(())
        }

        fn leave_raw(&mut self) {
            self.log.lock().unwrap().push("leave");
        }

        fn event(&mut self) -> impl Future<Output = Event> + Send {
            std::future::pending()
        }
    }

    #[tokio::test]
    async fn the_terminal_leaves_raw_mode_when_the_shell_fails() {
        let opened = ShellServerFrame {
            frame: Some(ServerFrame::Opened(ShellOpened {})),
        };
        let url = serve(stub(
            Vec::new(),
            Ok(vec![Ok(opened), Err(Status::internal(LEAKY))]),
        ))
        .await;
        let channel = Endpoint::from_shared(url).unwrap().connect().await.unwrap();
        let bearer = Bearer(MetadataValue::from_static("Bearer t"));
        let mut client = FleetBoxShellClient::with_interceptor(channel, bearer);
        let log = Arc::new(Mutex::new(Vec::new()));
        let console = Console {
            term: Fake { log: log.clone() },
            input: || mpsc::channel(1).1,
            output: Vec::new(),
        };
        let settings = Settings {
            interactive: false,
            deadline: None,
        };
        let chosen = Chosen {
            box_name: String::new(),
            job_id: None,
        };
        let result = session(&mut client, (&chosen, false), settings, console, Vec::new()).await;
        assert!(matches!(result, Err(CliError::Refused(STREAM_FAILED))));
        assert_eq!(*log.lock().unwrap(), ["enter", "leave"]);
    }
}
