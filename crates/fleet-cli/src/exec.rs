//! `fleet exec [JOB_ID] [--as-admin] [-c COMMAND]`: opens a shell in the caller's Managed Box or in
//! one of its running Jobs (ADR-0090, ADR-0096).
//!
//! With `--command` the same shell session runs one command line and exits with its status. The
//! CLI sends one line: `stty -echo`, a start marker, the command decoded from base64 and run by
//! `eval` with standard input from `/dev/null`, an end marker with its status, then `exit`. Output
//! before the start marker, which holds the shell's echo and prompt, is dropped. The CLI returns
//! at the end marker with that status and drops what follows, such as the `logout` line a login
//! shell prints. A shell that ends with no end marker (the command ran `exit`) gives its status. The command may hold quotes,
//! heredocs and newlines, and no control byte other than tab and newline. It needs no terminal,
//! never starts the picker, and refuses several targets unless `--box` or a job id names one:
//! `--box` selects that box's home. `--as-admin` needs one of them. The time limit
//! (`--timeout`) counts from the open call. Passing it, or the 1 MiB output cap, drops the
//! stream, which the server ends as a client close, and exits 124 or 125; a shell that ends with
//! no status exits 126. The shell is a PTY, so standard error is merged into standard output and
//! lines end in CRLF. The terminal reset sequence is written only when standard output is a
//! terminal. No byte of the command or its output is logged.
//!
//! `ListShellTargets` supplies the choices. One target, or an explicit job id, skips the picker.
//! Several targets without a terminal on standard input refuse with fixed text. Every printed
//! server field goes through [`Scrub`]. A refusal prints fixed text and never a server message
//! or the job id the User typed. Shell output is untrusted terminal input and is filtered by default;
//! no byte of it is logged. The terminal leaves raw
//! mode on every exit path through a drop guard, including a panic and a signal.
//!
//! Signal handlers for resize and stop requests are set up once the server has accepted the
//! open, so Ctrl-C and SIGTERM keep their default effect while the targets are listed and the
//! picker runs. Shell output goes through the [`OutputFilter`] for every User unless
//! `--raw-output` is given, which writes it as it arrives. A data
//! frame over `SHELL_FRAME_MAX` is refused. When a shell that opened ends, for any reason, the
//! terminal gets a reset sequence that leaves the alternate screen and the mouse, bracketed
//! paste and hidden-cursor modes.
//!
//! The picker is a `nucleo-picker` fuzzy finder drawn on standard error. It needs a terminal on
//! standard input and standard error and a `TERM` that is set and not `dumb`. Without them, or
//! when the fuzzy picker cannot start, a numbered list on the terminal takes its place. The
//! fuzzy picker tears down its own raw mode and alternate screen, on return and on panic,
//! before the shell session enters raw mode. The [`Picker`] trait is the seam between them.

use std::future::Future;
use std::io::{IsTerminal, Read, Write};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Args;
use fleet_core::SHELL_FRAME_MAX;
use fleet_proto::v1::fleet_box_shell_client::FleetBoxShellClient;
use fleet_proto::v1::shell_client_frame::Frame as ClientFrame;
use fleet_proto::v1::shell_server_frame::Frame as ServerFrame;
use fleet_proto::v1::shell_target::Target;
use fleet_proto::v1::{
    ListShellTargetsRequest, ShellBoxHome, ShellClientFrame, ShellEndReason, ShellEnded,
    ShellJobTarget, ShellOpen, ShellResize, ShellServerFrame, ShellTarget, ShellTargetInfo,
};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::signin_link::{self, LinkScanner};
use crate::trace::TracedChannel;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status, Streaming};

use super::{Bearer, CliError, Scrub};

/// A `FleetBoxShell` client carrying the bearer token.
pub(crate) type ShellClient = FleetBoxShellClient<InterceptedService<TracedChannel, Bearer>>;

pub(crate) const CLIENT_KIND: &str = "cli";
const CHANNEL_DEPTH: usize = 8;
const MAX_DIMENSION: u32 = 1000;
const DEFAULT_COLS: u32 = 80;
const DEFAULT_ROWS: u32 = 24;
const MAX_ANSWER_BYTES: usize = 16;
const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 600;
const COMMAND_MAX: usize = 2400;
const START_MARK: &[u8] = b"FLEETSTART";
const END_MARK: &[u8] = b"FLEETEND";
const END_STATUS_MAX: usize = 4;
pub(crate) const ONE_SHOT_OUTPUT_MAX: usize = 1024 * 1024;

const NO_TARGETS: &str = "you have no ready box or running job to open, run: fleet box status";
const NEEDS_TERMINAL: &str =
    "several shell targets and no terminal on standard input, name a job: fleet exec <job-id>";
const NEEDS_TARGET: &str =
    "several shell targets, name one: fleet exec --box <name> -c <command>, or a job id";
const EMPTY_COMMAND: &str = "the command is empty";
const COMMAND_TOO_LONG: &str = "the command is longer than 2400 bytes";
const COMMAND_CONTROL: &str = "the command contains a control character other than tab and newline";
const BOX_NOT_READY: &str = "box not found or not ready, run: fleet box status";
const ADMIN_NEEDS_TARGET: &str = "--as-admin with --command needs --box <name> or a job id";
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
const TERMINATED: &str = "terminated";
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
    #[arg(value_name = "JOB_ID", value_parser = crate::job_id::parse)]
    pub job_id: Option<String>,
    /// Pick only among this box and its running Jobs. Without it, every box you own is listed.
    #[arg(
        long = "box",
        value_name = "NAME",
        allow_hyphen_values = true,
        conflicts_with = "job_id"
    )]
    pub box_name: Option<String>,
    /// Use the admin override: list and open any box. The audit row records it.
    #[arg(long)]
    pub as_admin: bool,
    /// Write shell output to the terminal as it arrives. Without it the CLI drops terminal
    /// control strings and reply-eliciting sequences.
    #[arg(long)]
    pub raw_output: bool,
    /// Run this command line in the shell, print its output and exit with its status. Needs no
    /// terminal and never starts the picker: with several targets, name one with `--box` or a job
    /// id; with `--as-admin` one of them is required.
    ///
    /// The shell is a PTY: standard error is merged into standard output and lines end in CRLF.
    /// At most 2400 bytes, one line or several, with no control character except tab and
    /// newline. The command reads no standard input.
    ///
    /// Exit status: the command's own status; 124 the time limit passed; 125 the output limit
    /// (1 MiB) passed; 126 the shell ended without a status. A command that itself exits with
    /// 124 to 126 cannot be told apart.
    ///
    /// Secrets in the command show in the PTY echo, in `ps` and in shell history. Do not put
    /// secrets there.
    #[arg(
        short = 'c',
        long = "command",
        value_name = "CMD",
        value_parser = parse_command,
        allow_hyphen_values = true
    )]
    pub command: Option<String>,
    /// Seconds a `--command` run may take before the session ends with a non-zero status.
    #[arg(
        long,
        value_name = "SECS",
        requires = "command",
        default_value_t = DEFAULT_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_TIMEOUT_SECS)
    )]
    pub timeout: u64,
}

fn parse_command(text: &str) -> Result<String, &'static str> {
    if text.trim().is_empty() {
        Err(EMPTY_COMMAND)
    } else if text.len() > COMMAND_MAX {
        Err(COMMAND_TOO_LONG)
    } else if text
        .chars()
        .any(|c| c.is_control() && c != '\t' && c != '\n')
    {
        Err(COMMAND_CONTROL)
    } else {
        Ok(text.to_owned())
    }
}

fn command_input(command: &str) -> Vec<u8> {
    let encoded = STANDARD.encode(command);
    format!(
        "stty -echo; printf '%s%s' FLEET START; eval \"$(printf %s {encoded} | base64 -d)\" </dev/null; s=$?; printf '%s%s%d;' FLEET END $s; exit $s\n"
    )
    .into_bytes()
}

fn safe_cut(bytes: &[u8], mut cut: usize) -> usize {
    while cut > 0 && bytes.get(cut).is_some_and(|byte| byte & 0xc0 == 0x80) {
        cut -= 1;
    }
    if let Some(start) = bytes
        .get(..cut)
        .and_then(|head| head.iter().rposition(|b| *b == 0x1b))
    {
        let tail = bytes.get(start + 1..cut).unwrap_or_default();
        let complete = match tail.first() {
            None => false,
            Some(b'[') => tail.iter().skip(1).any(|b| (0x40..=0x7e).contains(b)),
            Some(_) => true,
        };
        if !complete {
            cut = start;
        }
    }
    cut
}

/// Limits of a `--command` run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OneShot {
    pub(crate) timeout: Duration,
    pub(crate) max_output: usize,
    pub(crate) tty_out: bool,
}

struct NoPicker;

impl Picker for NoPicker {
    fn pick(&mut self, _: &[String]) -> Result<Option<usize>, CliError> {
        Err(CliError::Refused(NEEDS_TARGET))
    }
}

fn one_shot_target(mut entries: Vec<Entry>, box_name: Option<&str>) -> Result<Entry, CliError> {
    match box_name {
        Some(wanted) => entries
            .into_iter()
            .find(|entry| entry.box_name == wanted && entry.job_id.is_none())
            .ok_or(CliError::Refused(BOX_NOT_READY)),
        None if entries.len() > 1 => Err(CliError::Refused(NEEDS_TARGET)),
        None => entries.pop().ok_or(CliError::Refused(NO_TARGETS)),
    }
}

impl ExecArgs {
    /// True when shell output goes through the [`OutputFilter`]: for every User unless
    /// `--raw-output` is given.
    pub(crate) const fn filters_output(&self) -> bool {
        !self.raw_output
    }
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
            Target::LoginToken(_)
            | Target::LoginDerive(_)
            | Target::LoginInstall(_)
            | Target::LoginRemove(_) => {
                return None;
            }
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
                    scrub.job_id(id),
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
    /// The process got SIGINT.
    Interrupted,
    /// The process got SIGTERM.
    Terminated,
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

    /// Starts listening for resize and stop requests. The shell loop calls it once the server
    /// has accepted the open, so a stop request before that keeps its default effect and no
    /// stale request reaches the session.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Io`] when a signal handler cannot be set up.
    fn watch(&mut self) -> Result<(), CliError>;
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
    pub(crate) filter_output: bool,
    pub(crate) claude_link: bool,
    pub(crate) one_shot: Option<OneShot>,
}

const FRAME_TOO_LARGE: &str = "the shell sent an oversized frame";
const TERMINAL_RESET: &[u8] = b"\x1b[?1049l\x1b[?2004l\x1b[?1000l\x1b[?25h\x1b[0m";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum FilterState {
    #[default]
    Ground,
    Esc,
    Csi,
    Str,
    StrEsc,
    StrC2,
    C2,
}

const CSI_HOLD_MAX: usize = 64;

/// Drops from shell output what lets a program inside the box drive the local terminal: OSC,
/// DCS, APC, PM and SOS strings, `ESC Z`, and every CSI sequence not on an allowlist. The
/// allowlist is SGR (`m`), cursor movement and erase (`A` to `H`, `J`, `K`) with plain numeric
/// parameters, and `h` or `l` for the private modes `?25` and `?1049`. Text passes.
///
/// The state survives between frames, so a sequence split across two frames is dropped whole.
/// The C1 forms are recognised only as UTF-8 (`C2 xx`): a raw `0x80..=0x9f` byte is a UTF-8
/// continuation byte and passes. A sequence still open at [`OutputFilter::finish`] is dropped.
#[derive(Debug, Default)]
pub(crate) struct OutputFilter {
    state: FilterState,
    held: Vec<u8>,
}

impl OutputFilter {
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            self.step(byte, &mut out);
        }
        out
    }

    pub(crate) fn finish(&mut self) {
        self.state = FilterState::Ground;
        self.held.clear();
    }

    fn open_csi(&mut self, introducer: &[u8]) {
        self.held.clear();
        self.held.extend_from_slice(introducer);
        self.state = FilterState::Csi;
    }

    fn step(&mut self, byte: u8, out: &mut Vec<u8>) {
        match self.state {
            FilterState::Ground => match byte {
                0x1b => self.state = FilterState::Esc,
                0xc2 => self.state = FilterState::C2,
                _ => out.push(byte),
            },
            FilterState::C2 => match byte {
                0x9d | 0x90 | 0x9f | 0x9e | 0x98 => self.state = FilterState::Str,
                0x9b => self.open_csi(&[0xc2, 0x9b]),
                _ => {
                    out.push(0xc2);
                    self.state = FilterState::Ground;
                    self.step(byte, out);
                }
            },
            FilterState::Esc => match byte {
                b']' | b'P' | b'_' | b'^' | b'X' => self.state = FilterState::Str,
                b'[' => self.open_csi(&[0x1b, b'[']),
                b'Z' | 0x18 | 0x1a => self.state = FilterState::Ground,
                0x1b => out.push(0x1b),
                _ => {
                    out.extend_from_slice(&[0x1b, byte]);
                    self.state = FilterState::Ground;
                }
            },
            FilterState::Csi => self.step_csi(byte, out),
            FilterState::Str => match byte {
                0x07 | 0x18 | 0x1a => self.state = FilterState::Ground,
                0x1b => self.state = FilterState::StrEsc,
                0xc2 => self.state = FilterState::StrC2,
                _ => {}
            },
            FilterState::StrC2 => {
                if byte == 0x9c {
                    self.state = FilterState::Ground;
                } else {
                    self.state = FilterState::Str;
                    self.step(byte, out);
                }
            }
            FilterState::StrEsc => match byte {
                b'\\' => self.state = FilterState::Ground,
                0x1b => {}
                _ => {
                    self.state = FilterState::Esc;
                    self.step(byte, out);
                }
            },
        }
    }

    fn step_csi(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            0x40..=0x7e => {
                self.held.push(byte);
                if csi_allowed(&self.held) {
                    out.append(&mut self.held);
                }
                self.finish();
            }
            0x20..=0x3f => {
                self.held.push(byte);
                if self.held.len() > CSI_HOLD_MAX {
                    self.finish();
                }
            }
            0x1b => {
                self.finish();
                self.state = FilterState::Esc;
            }
            _ => self.finish(),
        }
    }
}

fn csi_allowed(held: &[u8]) -> bool {
    let Some((&last, rest)) = held.split_last() else {
        return false;
    };
    let body = rest.get(2..).unwrap_or_default();
    let plain = body.iter().all(|byte| (0x30..=0x3b).contains(byte));
    match last {
        b'm' | b'A'..=b'H' | b'J' | b'K' => plain,
        b'h' | b'l' => body == b"?25" || body == b"?1049",
        _ => false,
    }
}

struct Display<O> {
    out: O,
    filter: Option<OutputFilter>,
    link: Option<LinkScanner>,
    cap: Option<usize>,
    written: usize,
    lead: Option<Vec<u8>>,
    hold: Option<Vec<u8>>,
    ending: Option<Vec<u8>>,
    quiet: bool,
}

impl<O: AsyncWrite + Unpin> Display<O> {
    fn new(out: O, settings: Settings) -> Self {
        Self {
            out,
            filter: settings.filter_output.then(OutputFilter::default),
            link: (settings.claude_link && settings.interactive).then(LinkScanner::default),
            cap: settings.one_shot.map(|one_shot| one_shot.max_output),
            written: 0,
            lead: settings.one_shot.map(|_| Vec::new()),
            hold: settings.one_shot.map(|_| Vec::new()),
            ending: None,
            quiet: settings.one_shot.is_some_and(|one_shot| !one_shot.tty_out),
        }
    }

    /// Shows one data frame. In one-shot mode returns the command's status once the end marker
    /// and its status have arrived; the shell's own exit text after the marker is dropped.
    async fn data(&mut self, bytes: &[u8]) -> Result<Option<u8>, CliError> {
        if bytes.len() > SHELL_FRAME_MAX {
            return Err(CliError::Refused(FRAME_TOO_LARGE));
        }
        let joined;
        let bytes = if let Some(tail) = self.lead.as_mut() {
            joined = [tail.as_slice(), bytes].concat();
            if let Some(at) = find(&joined, START_MARK) {
                self.lead = None;
                joined.get(at + START_MARK.len()..).unwrap_or_default()
            } else {
                let keep = joined.len().saturating_sub(START_MARK.len() - 1);
                *tail = joined.get(keep..).unwrap_or_default().to_vec();
                return Ok(None);
            }
        } else {
            bytes
        };
        if let Some(status) = self.ending.as_mut() {
            status.extend_from_slice(bytes);
            return Ok(end_status(status));
        }
        let Some(held) = self.hold.as_mut() else {
            self.emit(bytes).await?;
            return Ok(None);
        };
        let all = [held.as_slice(), bytes].concat();
        if let Some(at) = find(&all, END_MARK) {
            self.hold = None;
            let rest = all.get(at + END_MARK.len()..).unwrap_or_default().to_vec();
            self.emit(all.get(..at).unwrap_or_default()).await?;
            let status = end_status(&rest);
            self.ending = Some(rest);
            return Ok(status);
        }
        let keep = all.len().saturating_sub(END_MARK.len() - 1);
        *held = all.get(keep..).unwrap_or_default().to_vec();
        self.emit(all.get(..keep).unwrap_or_default()).await?;
        Ok(None)
    }

    /// Writes the bytes held back while looking for the end marker. Called when the shell ends
    /// without printing it.
    async fn finish(&mut self) -> Result<(), CliError> {
        if let Some(held) = self.hold.take() {
            self.emit(&held).await?;
        }
        Ok(())
    }

    async fn emit(&mut self, bytes: &[u8]) -> Result<(), CliError> {
        let filtered = self.filter.as_mut().map(|filter| filter.feed(bytes));
        let shown = filtered.as_deref().unwrap_or(bytes);
        if let Some(cap) = self.cap {
            let room = cap.saturating_sub(self.written);
            if shown.len() > room {
                let cut = safe_cut(shown, room);
                self.out
                    .write_all(shown.get(..cut).unwrap_or_default())
                    .await?;
                self.out.flush().await?;
                return Err(CliError::OutputCapped);
            }
            self.written += shown.len();
        }
        if !shown.is_empty() {
            self.out.write_all(shown).await?;
            if let Some(url) = self.link.as_mut().and_then(|scanner| scanner.feed(shown)) {
                self.out.write_all(&signin_link::render(&url)).await?;
            }
            self.out.flush().await?;
        }
        Ok(())
    }

    async fn reset(&mut self) {
        if let Some(filter) = self.filter.as_mut() {
            filter.finish();
        }
        if !self.quiet {
            let _ = self.out.write_all(TERMINAL_RESET).await;
            let _ = self.out.flush().await;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Chosen {
    box_name: String,
    job_id: Option<String>,
}

fn end_status(bytes: &[u8]) -> Option<u8> {
    let end = bytes.iter().position(|b| *b == b';')?;
    let digits = bytes
        .get(..end)
        .filter(|digits| digits.len() <= END_STATUS_MAX)?;
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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

pub(crate) fn refuse_open(status: &Status, job: bool) -> CliError {
    if let Some(names) = several_boxes(status) {
        return CliError::Usage(format!(
            "you have several boxes, pass --box <name>: {}",
            crate::sanitize_free(names)
        ));
    }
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

fn several_boxes(status: &Status) -> Option<&str> {
    (status.code() == Code::InvalidArgument)
        .then(|| {
            status
                .message()
                .strip_prefix(fleet_core::BOX_NAME_REQUIRED_PREFIX)
        })
        .flatten()
        .map(str::trim)
}

pub(crate) fn refuse_stream(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::Unavailable => UNAVAILABLE,
        _ => STREAM_FAILED,
    })
}

fn exit_status(code: i32) -> u8 {
    let status = if code < 0 {
        128i32.saturating_add(code.saturating_neg())
    } else {
        code
    };
    u8::try_from(status.min(255)).unwrap_or(255)
}

fn command_result(status: u8) -> Result<(), CliError> {
    if status == 0 {
        Ok(())
    } else {
        Err(CliError::ShellExit(status))
    }
}

pub(crate) fn ended(frame: &ShellEnded) -> Result<(), CliError> {
    match ShellEndReason::try_from(frame.reason) {
        Ok(ShellEndReason::Exited) => match frame.exit_code {
            Some(0) => Ok(()),
            Some(code) => Err(CliError::ShellExit(exit_status(code))),
            None => Err(CliError::ShellKilled),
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
    let started = tokio::time::Instant::now();
    let typed_ahead = Some(typed_ahead).filter(|bytes| !bytes.is_empty());
    let (chosen, as_admin) = open;
    let Console {
        term,
        input,
        output,
    } = console;
    let size = dims(term.size());
    let mut guard = RawGuard { term, raw: false };
    let (frames, queued) = mpsc::channel(CHANNEL_DEPTH);
    frames
        .send(open_frame(chosen, as_admin, size))
        .await
        .map_err(|_| CliError::Refused(CLOSED))?;
    let opening = bounded(
        settings.deadline,
        client.open_shell(ReceiverStream::new(queued)),
    );
    let opened = match settings.one_shot {
        Some(one_shot) => tokio::time::timeout(one_shot.timeout, opening)
            .await
            .map_err(|_| CliError::TimedOut)??,
        None => opening.await?,
    };
    let mut inbound = opened
        .map_err(|status| refuse_open(&status, chosen.job_id.is_some()))?
        .into_inner();
    guard.term.watch()?;
    let mut display = Display::new(output, settings);
    let mut flow = Flow {
        opened: false,
        resize_pending: false,
        input: Some(input),
        typed: None,
        typed_ahead,
        ahead_by: None,
    };
    let relayed = relay(&mut inbound, &frames, &mut guard, &mut display, &mut flow);
    let result = match settings.one_shot {
        Some(one_shot) => {
            let left = one_shot.timeout.saturating_sub(started.elapsed());
            tokio::time::timeout(left, relayed)
                .await
                .unwrap_or(Err(CliError::TimedOut))
        }
        None => relayed.await,
    };
    if flow.opened {
        display.reset().await;
    }
    result
}

struct Flow<F> {
    opened: bool,
    resize_pending: bool,
    input: Option<F>,
    typed: Option<mpsc::Receiver<Vec<u8>>>,
    typed_ahead: Option<Vec<u8>>,
    ahead_by: Option<tokio::time::Instant>,
}

/// How long the typed-ahead input waits for the shell's first output. Bash discards input that
/// arrives before its prompt, so the input goes out after the prompt, or after this wait.
const TYPED_AHEAD_WAIT: Duration = Duration::from_secs(5);

async fn send_typed_ahead<F>(
    frames: &mpsc::Sender<ShellClientFrame>,
    flow: &mut Flow<F>,
) -> Result<(), CliError> {
    if let Some(bytes) = flow.typed_ahead.take() {
        for piece in bytes.chunks(SHELL_FRAME_MAX) {
            send(frames, ClientFrame::Data(piece.to_vec())).await?;
        }
    }
    Ok(())
}

async fn relay<T, F, O>(
    inbound: &mut Streaming<ShellServerFrame>,
    frames: &mpsc::Sender<ShellClientFrame>,
    guard: &mut RawGuard<T>,
    display: &mut Display<O>,
    flow: &mut Flow<F>,
) -> Result<(), CliError>
where
    T: Terminal,
    F: FnOnce() -> mpsc::Receiver<Vec<u8>>,
    O: AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            frame = inbound.message() => {
                let frame = frame.map_err(|status| refuse_stream(&status))?;
                match frame.ok_or(CliError::Refused(CLOSED))?.frame {
                    Some(ServerFrame::Opened(_)) if !flow.opened => {
                        flow.opened = true;
                        guard.enter()?;
                        flow.ahead_by = Some(tokio::time::Instant::now() + TYPED_AHEAD_WAIT);
                        if let Some(start) = flow.input.take() {
                            flow.typed = Some(start());
                        }
                        if std::mem::take(&mut flow.resize_pending) {
                            let (cols, rows) = dims(guard.term.size());
                            send(frames, ClientFrame::Resize(ShellResize { cols, rows })).await?;
                        }
                    }
                    Some(ServerFrame::Data(bytes)) => {
                        if let Some(status) = display.data(&bytes).await? {
                            return command_result(status);
                        }
                        send_typed_ahead(frames, flow).await?;
                    }
                    Some(ServerFrame::Ended(frame)) => {
                        display.finish().await?;
                        return ended(&frame);
                    }
                    Some(ServerFrame::Opened(_)) | None => {}
                }
            }
            () = async { tokio::time::sleep_until(flow.ahead_by.unwrap_or_else(tokio::time::Instant::now)).await }, if flow.typed_ahead.is_some() && flow.ahead_by.is_some() => {
                send_typed_ahead(frames, flow).await?;
            }
            chunk = async { flow.typed.as_mut()?.recv().await }, if flow.typed.is_some() => {
                match chunk {
                    Some(bytes) => {
                        for piece in bytes.chunks(SHELL_FRAME_MAX) {
                            send(frames, ClientFrame::Data(piece.to_vec())).await?;
                        }
                    }
                    None => flow.typed = None,
                }
            }
            event = guard.term.event() => match event {
                Event::Resized if flow.opened => {
                    let (cols, rows) = dims(guard.term.size());
                    send(frames, ClientFrame::Resize(ShellResize { cols, rows })).await?;
                }
                Event::Resized => flow.resize_pending = true,
                Event::Interrupted => return Err(CliError::Interrupted),
                Event::Terminated => return Err(CliError::Refused(TERMINATED)),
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
    let ExecArgs {
        job_id,
        as_admin,
        box_name,
        command,
        ..
    } = args;
    if command.is_some() && as_admin && box_name.is_none() && job_id.is_none() {
        return Err(CliError::Usage(ADMIN_NEEDS_TARGET.to_owned()));
    }
    let typed_ahead = command.as_deref().map(command_input).unwrap_or_default();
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
            let mut entries = list(client, as_admin, settings.deadline).await?;
            let entry = if command.is_some() {
                one_shot_target(entries, box_name.as_deref())?
            } else {
                if let Some(wanted) = &box_name {
                    entries.retain(|entry| &entry.box_name == wanted);
                }
                select(entries, scrub, settings.interactive, picker)?
            };
            Chosen {
                box_name: entry.box_name,
                job_id: entry.job_id,
            }
        }
    };
    session(client, (&chosen, as_admin), settings, console, typed_ahead).await
}

/// Opens the caller's own box home, sends `typed_ahead` as the first input and runs the shell
/// until it ends, with output filtered. Nothing is listed or picked. An empty `box_name` means
/// the caller's only box; the server refuses it when the caller has several.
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
    box_name: &str,
    typed_ahead: Vec<u8>,
) -> Result<(), CliError> {
    let console = Console {
        term: system::SystemTerminal::new(tty),
        input: system::start_input,
        output: tokio::io::stdout(),
    };
    let chosen = Chosen {
        box_name: box_name.to_owned(),
        job_id: None,
    };
    let settings = Settings {
        interactive: tty,
        deadline,
        filter_output: true,
        claude_link: true,
        one_shot: None,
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
    box_name: &str,
    typed_ahead: Vec<u8>,
) -> Result<(), CliError> {
    let _ = (client, tty, deadline, box_name, typed_ahead);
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
        signals: Option<Signals>,
    }

    struct Signals {
        winch: Signal,
        interrupt: Signal,
        terminate: Signal,
    }

    impl SystemTerminal {
        pub(super) const fn new(tty: bool) -> Self {
            Self {
                tty,
                saved: None,
                signals: None,
            }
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

        fn watch(&mut self) -> Result<(), CliError> {
            if self.signals.is_none() {
                self.signals = Some(Signals {
                    winch: signal(SignalKind::window_change())?,
                    interrupt: signal(SignalKind::interrupt())?,
                    terminate: signal(SignalKind::terminate())?,
                });
            }
            Ok(())
        }

        async fn event(&mut self) -> Event {
            let Some(signals) = self.signals.as_mut() else {
                return std::future::pending().await;
            };
            tokio::select! {
                _ = signals.winch.recv() => Event::Resized,
                _ = signals.interrupt.recv() => Event::Interrupted,
                _ = signals.terminate.recv() => Event::Terminated,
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
    if args.command.is_some() {
        let console = Console {
            term: system::SystemTerminal::new(false),
            input: || mpsc::channel(1).1,
            output: tokio::io::stdout(),
        };
        let settings = Settings {
            interactive: false,
            deadline,
            filter_output: args.filters_output(),
            claude_link: false,
            one_shot: Some(OneShot {
                timeout: Duration::from_secs(args.timeout),
                max_output: ONE_SHOT_OUTPUT_MAX,
                tty_out: std::io::stdout().is_terminal(),
            }),
        };
        return run(shell, scrub, args, &mut NoPicker, settings, console).await;
    }
    let console = Console {
        term: system::SystemTerminal::new(tty),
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
        filter_output: args.filters_output(),
        claude_link: false,
        one_shot: None,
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
    async fn several_boxes_without_a_name_refuse_with_the_names() {
        let text = fleet_core::box_name_required_text(["sbx-a", "dev"]);
        let refused = exec(
            stub(Vec::new(), Err(Status::invalid_argument(text))),
            &["j1"],
        )
        .await;
        assert!(matches!(refused, CliError::Usage(_)));
        assert_eq!(
            refused.to_string(),
            "you have several boxes, pass --box <name>: sbx-a, dev"
        );
    }

    #[tokio::test]
    async fn any_other_invalid_argument_stays_the_fixed_text() {
        let refused = exec(
            stub(Vec::new(), Err(Status::invalid_argument("bad name x9"))),
            &["j1"],
        )
        .await;
        assert!(matches!(refused, CliError::Refused(REQUEST_FAILED)));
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
        resize: bool,
        interrupt: bool,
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
            let fire = std::mem::take(&mut self.resize);
            let interrupt = self.interrupt;
            async move {
                if interrupt {
                    Event::Interrupted
                } else if fire {
                    Event::Resized
                } else {
                    std::future::pending().await
                }
            }
        }

        #[expect(clippy::unwrap_in_result, reason = "test fake")]
        fn watch(&mut self) -> Result<(), CliError> {
            self.log.lock().unwrap().push("watch");
            Ok(())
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
        let mut client = connect(url).await;
        let log = Arc::new(Mutex::new(Vec::new()));
        let console = Console {
            term: Fake {
                log: log.clone(),
                resize: false,
                interrupt: false,
            },
            input: || mpsc::channel(1).1,
            output: Vec::new(),
        };
        let settings = Settings {
            interactive: false,
            deadline: None,
            filter_output: false,
            claude_link: false,
            one_shot: None,
        };
        let chosen = Chosen {
            box_name: String::new(),
            job_id: None,
        };
        let result = session(&mut client, (&chosen, false), settings, console, Vec::new()).await;
        assert!(matches!(result, Err(CliError::Refused(STREAM_FAILED))));
        assert_eq!(*log.lock().unwrap(), ["watch", "enter", "leave"]);
    }

    struct Pick(Arc<Mutex<Vec<&'static str>>>);

    impl Picker for Pick {
        #[expect(clippy::unwrap_in_result, reason = "test fake")]
        fn pick(&mut self, _: &[String]) -> Result<Option<usize>, CliError> {
            self.0.lock().unwrap().push("pick");
            Ok(Some(0))
        }
    }

    fn target(job: Option<&str>) -> ShellTargetInfo {
        let target = job.map_or_else(
            || Target::BoxHome(ShellBoxHome {}),
            |id| {
                Target::Job(ShellJobTarget {
                    job_id: id.to_owned(),
                })
            },
        );
        ShellTargetInfo {
            box_name: "sbx".to_owned(),
            target: Some(ShellTarget {
                target: Some(target),
            }),
            ..ShellTargetInfo::default()
        }
    }

    fn exited(code: Option<i32>) -> ServerFrame {
        ServerFrame::Ended(ShellEnded {
            reason: ShellEndReason::Exited as i32,
            exit_code: code,
        })
    }

    async fn connect(url: String) -> ShellClient {
        let channel = Endpoint::from_shared(url).unwrap().connect().await.unwrap();
        let bearer = Bearer(MetadataValue::from_static("Bearer t"));
        let channel = TracedChannel::new(channel, crate::trace::Trace::off(), "-");
        FleetBoxShellClient::with_interceptor(channel, bearer)
    }

    #[tokio::test]
    async fn signals_are_armed_only_after_the_shell_opens() {
        let opened = ShellServerFrame {
            frame: Some(ServerFrame::Opened(ShellOpened {})),
        };
        let ended = ShellServerFrame {
            frame: Some(exited(Some(0))),
        };
        let url = serve(stub(
            vec![target(None), target(Some("j1"))],
            Ok(vec![Ok(opened), Ok(ended)]),
        ))
        .await;
        let mut client = connect(url).await;
        let log = Arc::new(Mutex::new(Vec::new()));
        let console = Console {
            term: Fake {
                log: log.clone(),
                resize: false,
                interrupt: false,
            },
            input: || mpsc::channel(1).1,
            output: Vec::new(),
        };
        let settings = Settings {
            interactive: true,
            deadline: None,
            filter_output: false,
            claude_link: false,
            one_shot: None,
        };
        let args = ExecArgs {
            job_id: None,
            box_name: None,
            as_admin: false,
            raw_output: false,
            command: None,
            timeout: DEFAULT_TIMEOUT_SECS,
        };
        run(
            &mut client,
            &Scrub::default(),
            args,
            &mut Pick(log.clone()),
            settings,
            console,
        )
        .await
        .unwrap();
        assert_eq!(*log.lock().unwrap(), ["pick", "watch", "enter", "leave"]);
    }

    #[test]
    fn exit_codes_map_to_a_shell_status() {
        let code = |exit_code| {
            ended(&ShellEnded {
                reason: ShellEndReason::Exited as i32,
                exit_code,
            })
        };
        assert!(code(Some(0)).is_ok());
        assert!(matches!(code(Some(1)), Err(CliError::ShellExit(1))));
        assert!(matches!(code(Some(255)), Err(CliError::ShellExit(255))));
        assert!(matches!(code(Some(256)), Err(CliError::ShellExit(255))));
        assert!(matches!(code(Some(-9)), Err(CliError::ShellExit(137))));
        assert!(matches!(code(None), Err(CliError::ShellKilled)));
    }

    #[derive(Clone)]
    struct Scripted {
        frames: Vec<(u64, ServerFrame)>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    #[tonic::async_trait]
    impl FleetBoxShell for Scripted {
        type OpenShellStream = BoxStream<ShellServerFrame>;
        type ServeShellStream = BoxStream<ShellRelayFrame>;

        async fn open_shell(
            &self,
            request: Request<Streaming<ShellClientFrame>>,
        ) -> Result<Response<Self::OpenShellStream>, Status> {
            let mut inbound = request.into_inner();
            let (tx, rx) = mpsc::channel(8);
            let seen = self.seen.clone();
            let script = self.frames.clone();
            tokio::spawn(async move {
                let reader_seen = seen.clone();
                tokio::spawn(async move {
                    while let Ok(Some(frame)) = inbound.message().await {
                        let line = match frame.frame {
                            Some(ClientFrame::Open(_)) => "open".to_owned(),
                            Some(ClientFrame::Resize(_)) => "resize".to_owned(),
                            Some(ClientFrame::Data(bytes)) => {
                                format!("data:{}", String::from_utf8_lossy(&bytes))
                            }
                            _ => "other".to_owned(),
                        };
                        reader_seen.lock().unwrap().push(line);
                    }
                });
                for (delay, frame) in script {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    if matches!(frame, ServerFrame::Opened(_)) {
                        seen.lock().unwrap().push("opened-sent".to_owned());
                    }
                    let frame = ShellServerFrame { frame: Some(frame) };
                    if tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                }
            });
            Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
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
            Err(Status::unimplemented("not used"))
        }
    }

    fn opened_frame() -> ServerFrame {
        ServerFrame::Opened(ShellOpened {})
    }

    async fn drive<O: AsyncWrite + Unpin>(
        frames: Vec<(u64, ServerFrame)>,
        term: Fake,
        input: impl FnOnce() -> mpsc::Receiver<Vec<u8>>,
        output: (O, bool),
    ) -> (Result<(), CliError>, Vec<String>) {
        drive_ahead(frames, term, input, output, Vec::new()).await
    }

    async fn drive_ahead<O: AsyncWrite + Unpin>(
        frames: Vec<(u64, ServerFrame)>,
        term: Fake,
        input: impl FnOnce() -> mpsc::Receiver<Vec<u8>>,
        (output, filter_output): (O, bool),
        typed_ahead: Vec<u8>,
    ) -> (Result<(), CliError>, Vec<String>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let scripted = Scripted {
            frames,
            seen: seen.clone(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetBoxShellServer::new(scripted))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let mut client = connect(url).await;
        let console = Console {
            term,
            input,
            output,
        };
        let settings = Settings {
            interactive: false,
            deadline: None,
            filter_output,
            claude_link: false,
            one_shot: None,
        };
        let chosen = Chosen {
            box_name: String::new(),
            job_id: None,
        };
        let result = session(
            &mut client,
            (&chosen, false),
            settings,
            console,
            typed_ahead,
        )
        .await;
        let seen = seen.lock().unwrap().clone();
        (result, seen)
    }

    fn fake(resize: bool) -> Fake {
        Fake {
            log: Arc::default(),
            resize,
            interrupt: false,
        }
    }

    #[tokio::test]
    async fn sigint_during_a_shell_ends_the_session_as_interrupted() {
        let script = vec![(0, opened_frame()), (1500, exited(Some(0)))];
        let term = Fake {
            interrupt: true,
            ..fake(false)
        };
        let (result, _) = drive(script, term, || mpsc::channel(1).1, (Vec::new(), false)).await;
        let err = result.unwrap_err();
        assert!(matches!(err, CliError::Interrupted), "{err}");
        assert_eq!(err.exit_code(), 130);
    }

    #[tokio::test]
    async fn a_repeated_opened_frame_keeps_the_stdin_reader() {
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = tx.send(b"x".to_vec()).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let script = vec![
            (0, opened_frame()),
            (0, opened_frame()),
            (1500, exited(Some(0))),
        ];
        let (result, seen) = drive(script, fake(false), move || rx, (Vec::new(), false)).await;
        result.unwrap();
        assert!(seen.contains(&"data:x".to_owned()), "{seen:?}");
    }

    #[tokio::test]
    async fn a_resize_before_opened_is_held_until_the_shell_opens() {
        let script = vec![(400, opened_frame()), (400, exited(Some(0)))];
        let (result, seen) = drive(
            script,
            fake(true),
            || mpsc::channel(1).1,
            (Vec::new(), false),
        )
        .await;
        result.unwrap();
        let position = |name: &str| seen.iter().position(|line| line == name);
        let opened = position("opened-sent").unwrap();
        let resize = position("resize").unwrap();
        assert!(resize > opened, "{seen:?}");
    }

    #[tokio::test]
    async fn an_oversized_data_frame_is_refused() {
        let script = vec![
            (0, opened_frame()),
            (0, ServerFrame::Data(vec![b'x'; SHELL_FRAME_MAX + 1])),
            (0, exited(Some(0))),
        ];
        let mut out = Vec::new();
        let (result, _) = drive(
            script,
            fake(false),
            || mpsc::channel(1).1,
            (&mut out, false),
        )
        .await;
        assert!(matches!(result, Err(CliError::Refused(FRAME_TOO_LARGE))));
        assert_eq!(out.len(), TERMINAL_RESET.len());
    }

    #[tokio::test]
    async fn the_session_end_resets_the_terminal_and_drops_an_unterminated_string() {
        let script = |filter| {
            (
                vec![
                    (0, opened_frame()),
                    (0, ServerFrame::Data(b"ok\x1b]0;evil".to_vec())),
                    (0, exited(Some(0))),
                ],
                filter,
            )
        };
        let mut expected = b"ok".to_vec();
        expected.extend_from_slice(TERMINAL_RESET);
        let (frames, filter) = script(true);
        let mut filtered = Vec::new();
        let (result, _) = drive(
            frames,
            fake(false),
            || mpsc::channel(1).1,
            (&mut filtered, filter),
        )
        .await;
        result.unwrap();
        assert_eq!(filtered, expected);
        let (frames, filter) = script(false);
        let mut raw = Vec::new();
        let (result, _) = drive(
            frames,
            fake(false),
            || mpsc::channel(1).1,
            (&mut raw, filter),
        )
        .await;
        result.unwrap();
        let mut expected = b"ok\x1b]0;evil".to_vec();
        expected.extend_from_slice(TERMINAL_RESET);
        assert_eq!(raw, expected);
    }

    const SIGN_IN: &str =
        "https://claude.com/cai/oauth/authorize?code=true&client_id=abc&state=s3cret";

    async fn shown(interactive: bool) -> String {
        let settings = Settings {
            interactive,
            deadline: None,
            filter_output: true,
            claude_link: true,
            one_shot: None,
        };
        let mut display = Display::new(Vec::new(), settings);
        let chunks: [&[u8]; 3] = [
            b"Use the url below\r\n\r\nhttps://claude.com/cai/oauth/auth",
            b"orize?code=true&client_id=abc\r\n&state=s3cret\r\n",
            b"\r\nPaste code here > ",
        ];
        for chunk in chunks {
            display.data(chunk).await.unwrap();
        }
        String::from_utf8(display.out).unwrap()
    }

    #[tokio::test]
    async fn a_wrapped_sign_in_url_is_shown_as_one_hyperlink_row_on_a_terminal() {
        let out = shown(true).await;
        let link = format!("\x1b]8;;{SIGN_IN}\x1b\\Open Claude sign-in\x1b]8;;\x1b\\\r\n");
        assert_eq!(out.matches(&link).count(), 1, "{out:?}");
        assert_eq!(out.matches("\x1b]8;;").count(), 2);
    }

    #[tokio::test]
    async fn no_sign_in_link_is_printed_without_a_terminal() {
        let out = shown(false).await;
        assert!(!out.contains('\x1b'), "{out:?}");
        assert!(!out.contains(SIGN_IN), "{out:?}");
    }

    fn filtered(frames: &[&[u8]]) -> Vec<u8> {
        let mut filter = OutputFilter::default();
        let mut out = Vec::new();
        for frame in frames {
            out.extend(filter.feed(frame));
        }
        filter.finish();
        out
    }

    fn at_every_cut(sample: &[u8], expected: &[u8]) {
        for cut in 0..=sample.len() {
            let got = filtered(&[&sample[..cut], &sample[cut..]]);
            assert_eq!(got, expected, "cut {cut} of {sample:?}");
        }
    }

    #[test]
    fn the_filter_drops_control_strings_split_at_every_byte() {
        let hostile: [&[u8]; 10] = [
            b"a\x1b]52;c;ZXZpbA==\x07b",
            b"a\x1b]0;title\x1b\\b",
            b"a\x1b[21tb",
            b"a\x1b[?6nb",
            b"a\x1bP1$rpayload\x1b\\b",
            b"a\x1b_apc\x1b\\b",
            b"a\x1b^pm\x07b",
            b"a\x1bXsos\x1b\\b",
            "a\u{9d}0;t\x07b".as_bytes(),
            "a\u{9b}21tb".as_bytes(),
        ];
        for sample in hostile {
            at_every_cut(sample, b"ab");
        }
    }

    #[test]
    fn the_filter_passes_colour_cursor_and_text() {
        let plain = "\x1b[1;31mred\x1b[0m\x1b[2J\x1b[10;5H\x1b(Bé\u{a9}x".as_bytes();
        at_every_cut(plain, plain);
    }

    #[test]
    fn the_filter_drops_an_unterminated_string_at_session_end() {
        assert_eq!(filtered(&[b"hi\x1b]0;evi", b"l"]), b"hi");
        assert_eq!(filtered(&[b"hi\x1b[2"]), b"hi");
    }

    fn parsed(extra: &[&str]) -> ExecArgs {
        let mut full = vec!["fleet", "exec"];
        full.extend_from_slice(extra);
        match Cli::try_parse_from(full).unwrap().command {
            crate::Command::Exec(args) => args,
            _ => unreachable!(),
        }
    }

    async fn osc52_session(extra: &[&str]) -> Vec<u8> {
        let script = vec![
            (0, opened_frame()),
            (0, ServerFrame::Data(b"a\x1b]52;c;ZXZpbA==\x07b".to_vec())),
            (0, exited(Some(0))),
        ];
        let mut out = Vec::new();
        let (result, _) = drive(
            script,
            fake(false),
            || mpsc::channel(1).1,
            (&mut out, parsed(extra).filters_output()),
        )
        .await;
        result.unwrap();
        out
    }

    async fn typed_ahead_seen(script: Vec<(u64, ServerFrame)>) -> Vec<String> {
        let (result, seen) = drive_ahead(
            script,
            fake(false),
            || mpsc::channel(1).1,
            (Vec::new(), false),
            b"ls\n".to_vec(),
        )
        .await;
        result.unwrap();
        seen
    }

    #[tokio::test]
    async fn typed_ahead_goes_out_after_the_first_shell_output() {
        let seen = typed_ahead_seen(vec![
            (0, opened_frame()),
            (100, ServerFrame::Data(b"$ ".to_vec())),
            (300, exited(Some(0))),
        ])
        .await;
        assert!(seen.contains(&"data:ls\n".to_owned()), "{seen:?}");
    }

    #[tokio::test]
    async fn typed_ahead_waits_while_the_shell_is_silent() {
        let seen = typed_ahead_seen(vec![(0, opened_frame()), (300, exited(Some(0)))]).await;
        assert!(!seen.contains(&"data:ls\n".to_owned()), "{seen:?}");
    }

    #[tokio::test]
    async fn a_session_without_admin_drops_osc_52_by_default() {
        let mut expected = b"ab".to_vec();
        expected.extend_from_slice(TERMINAL_RESET);
        assert_eq!(osc52_session(&[]).await, expected);
    }

    #[tokio::test]
    async fn raw_output_passes_osc_52_through() {
        let mut expected = b"a\x1b]52;c;ZXZpbA==\x07b".to_vec();
        expected.extend_from_slice(TERMINAL_RESET);
        assert_eq!(osc52_session(&["--raw-output"]).await, expected);
    }

    #[tokio::test]
    async fn an_admin_session_drops_osc_52_unless_raw_output() {
        let mut expected = b"ab".to_vec();
        expected.extend_from_slice(TERMINAL_RESET);
        assert_eq!(osc52_session(&["--as-admin"]).await, expected);
        assert!(osc52_session(&["--as-admin", "--raw-output"]).await.len() > expected.len());
    }

    #[derive(Clone)]
    struct Replying {
        reply: Vec<ServerFrame>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    #[tonic::async_trait]
    impl FleetBoxShell for Replying {
        type OpenShellStream = BoxStream<ShellServerFrame>;
        type ServeShellStream = BoxStream<ShellRelayFrame>;

        async fn open_shell(
            &self,
            request: Request<Streaming<ShellClientFrame>>,
        ) -> Result<Response<Self::OpenShellStream>, Status> {
            let mut inbound = request.into_inner();
            let (tx, rx) = mpsc::channel(8);
            let seen = self.seen.clone();
            let reply = self.reply.clone();
            tokio::spawn(async move {
                let prompt = ServerFrame::Data(b"$ ".to_vec());
                for frame in [opened_frame(), prompt] {
                    let _ = tx.send(Ok(ShellServerFrame { frame: Some(frame) })).await;
                }
                let mut replied = false;
                while let Ok(Some(frame)) = inbound.message().await {
                    if let Some(ClientFrame::Data(bytes)) = frame.frame {
                        seen.lock()
                            .unwrap()
                            .push(format!("data:{}", String::from_utf8_lossy(&bytes)));
                        if !std::mem::replace(&mut replied, true) {
                            for frame in &reply {
                                let frame = ShellServerFrame {
                                    frame: Some(frame.clone()),
                                };
                                let _ = tx.send(Ok(frame)).await;
                            }
                        }
                    }
                }
                seen.lock().unwrap().push("eof".to_owned());
            });
            Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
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
            Err(Status::unimplemented("not used"))
        }
    }

    type Seen = Arc<Mutex<Vec<String>>>;

    async fn drive_command(
        reply: Vec<ServerFrame>,
        one_shot: OneShot,
    ) -> (Result<(), CliError>, Vec<u8>, Seen) {
        let seen = Seen::default();
        let replying = Replying {
            reply,
            seen: seen.clone(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetBoxShellServer::new(replying))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let mut client = connect(url).await;
        let mut out = Vec::new();
        let console = Console {
            term: fake(false),
            input: || mpsc::channel(1).1,
            output: &mut out,
        };
        let settings = Settings {
            interactive: false,
            deadline: None,
            filter_output: true,
            claude_link: false,
            one_shot: Some(one_shot),
        };
        let chosen = Chosen {
            box_name: String::new(),
            job_id: None,
        };
        let typed = command_input("echo hi");
        let result = session(&mut client, (&chosen, false), settings, console, typed).await;
        (result, out, seen)
    }

    async fn server_saw_the_stream_close(seen: &Seen) {
        for _ in 0..100 {
            if seen.lock().unwrap().contains(&"eof".to_owned()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the server never saw the stream close");
    }

    fn limits(timeout_ms: u64, max_output: usize, tty_out: bool) -> OneShot {
        OneShot {
            timeout: Duration::from_millis(timeout_ms),
            max_output,
            tty_out,
        }
    }

    fn data(bytes: &[u8]) -> ServerFrame {
        ServerFrame::Data(bytes.to_vec())
    }

    fn after_start(text: &[u8]) -> ServerFrame {
        data(
            &[
                b"$ stty -echo; printf '%s%s' FLEET START; ",
                START_MARK,
                text,
            ]
            .concat(),
        )
    }

    #[tokio::test]
    async fn a_command_runs_without_its_echo_and_returns_the_exit_status() {
        let reply = vec![after_start(b"hi\r\n"), exited(Some(3))];
        let (result, out, seen) = drive_command(reply, limits(10_000, 1024, false)).await;
        assert!(matches!(result, Err(CliError::ShellExit(3))));
        assert_eq!(out, b"hi\r\n");
        let line = seen.lock().unwrap()[0].clone();
        assert!(line.starts_with("data:stty -echo; "), "{line}");
        assert!(line.contains(&STANDARD.encode("echo hi")), "{line}");
        assert!(line.ends_with("FLEET END $s; exit $s\n"), "{line}");
    }

    #[tokio::test]
    async fn the_end_marker_returns_the_status_and_drops_the_logout_line() {
        let reply = vec![
            after_start(b"hi\r\nFLE"),
            data(b"ETEND3;logout\r\n"),
            exited(Some(0)),
        ];
        let (result, out, _) = drive_command(reply, limits(10_000, 1024, false)).await;
        assert!(matches!(result, Err(CliError::ShellExit(3))));
        assert_eq!(out, b"hi\r\n");
        let ok = vec![after_start(b"hi\r\nFLEETEND0;logout\r\n")];
        let (result, out, _) = drive_command(ok, limits(10_000, 1024, false)).await;
        assert!(result.is_ok());
        assert_eq!(out, b"hi\r\n");
    }

    #[tokio::test]
    async fn a_command_that_outlasts_the_time_limit_is_cut_and_the_stream_closes() {
        let (result, _, seen) = drive_command(Vec::new(), limits(300, 1024, false)).await;
        assert!(matches!(result, Err(CliError::TimedOut)));
        server_saw_the_stream_close(&seen).await;
    }

    #[tokio::test]
    async fn output_over_the_cap_across_two_frames_is_cut_reset_and_the_stream_closes() {
        let reply = vec![after_start(b"abc"), data(b"defg"), exited(Some(0))];
        let (result, out, seen) = drive_command(reply, limits(10_000, 5, true)).await;
        assert!(matches!(result, Err(CliError::OutputCapped)));
        let mut expected = b"abcde".to_vec();
        expected.extend_from_slice(TERMINAL_RESET);
        assert_eq!(out, expected);
        server_saw_the_stream_close(&seen).await;
    }

    #[tokio::test]
    async fn a_terminal_gets_the_reset_after_a_command_and_a_pipe_does_not() {
        let reply = || vec![after_start(b"hi"), exited(Some(0))];
        let (result, out, _) = drive_command(reply(), limits(10_000, 1024, true)).await;
        result.unwrap();
        assert_eq!(out, [b"hi".as_slice(), TERMINAL_RESET].concat());
        let (result, out, _) = drive_command(reply(), limits(10_000, 1024, false)).await;
        result.unwrap();
        assert_eq!(out, b"hi");
    }

    #[test]
    fn a_cut_lands_on_a_char_and_an_escape_boundary() {
        let text = "aé".as_bytes();
        assert_eq!(safe_cut(text, 2), 1);
        assert_eq!(safe_cut(text, 3), 3);
        assert_eq!(safe_cut(b"ab\x1b[3", 5), 2);
        assert_eq!(safe_cut(b"ab\x1b[31m", 7), 7);
    }

    #[test]
    fn several_targets_need_a_box_or_a_job_id_and_a_box_needs_its_home() {
        let several = || vec![entry("sbx-a", None), entry("sbx-a", Some("j1"))];
        let refused = one_shot_target(several(), None).unwrap_err();
        assert!(matches!(refused, CliError::Refused(NEEDS_TARGET)));
        let home = one_shot_target(several(), Some("sbx-a")).unwrap();
        assert_eq!(home.job_id, None);
        let absent = one_shot_target(several(), Some("sbx-b")).unwrap_err();
        assert!(matches!(absent, CliError::Refused(BOX_NOT_READY)));
        let jobs_only = vec![entry("sbx-a", Some("j1"))];
        let refused = one_shot_target(jobs_only, Some("sbx-a")).unwrap_err();
        assert!(matches!(refused, CliError::Refused(BOX_NOT_READY)));
    }

    #[test]
    fn every_command_failure_has_its_own_exit_status() {
        assert_eq!(CliError::TimedOut.exit_code(), 124);
        assert_eq!(CliError::OutputCapped.exit_code(), 125);
        assert_eq!(CliError::ShellKilled.exit_code(), 126);
        let status = |code| {
            ended(&ShellEnded {
                reason: ShellEndReason::Exited as i32,
                exit_code: code,
            })
            .unwrap_err()
            .exit_code()
        };
        assert_eq!(status(Some(7)), 7);
        assert_eq!(status(Some(-9)), 137);
        assert_eq!(status(None), 126);
    }

    #[test]
    fn the_command_flags_refuse_bad_input() {
        let parse = |extra: &[&str]| {
            let mut full = vec!["fleet", "exec"];
            full.extend_from_slice(extra);
            Cli::try_parse_from(full)
        };
        assert!(parse(&["-c", "ls"]).is_ok());
        assert!(parse(&["--timeout", "5"]).is_err());
        assert!(parse(&["-c", "ls", "--timeout", "0"]).is_err());
        assert!(parse(&["-c", "ls", "--timeout", "601"]).is_err());
        assert!(parse(&["-c", "ls", "--timeout", "600"]).is_ok());
        assert!(parse(&["--box", "sbx-a", "j1"]).is_err());
        assert!(parse(&["-c", ""]).is_err());
    }

    #[test]
    fn a_command_is_one_balanced_line_of_bounded_size() {
        assert_eq!(parse_command("ls\tx\ny").unwrap(), "ls\tx\ny");
        assert_eq!(parse_command("  \n"), Err(EMPTY_COMMAND));
        assert_eq!(parse_command("a\x1bb"), Err(COMMAND_CONTROL));
        assert_eq!(parse_command("a\rb"), Err(COMMAND_CONTROL));
        assert_eq!(parse_command("a\0b"), Err(COMMAND_CONTROL));
        assert_eq!(parse_command("a\x7fb"), Err(COMMAND_CONTROL));
        let longest = "x".repeat(COMMAND_MAX);
        assert!(parse_command(&longest).is_ok());
        assert_eq!(parse_command(&format!("{longest}x")), Err(COMMAND_TOO_LONG));
        let line = command_input("it's \"open\n<<EOF\n");
        assert!(!String::from_utf8_lossy(&line).contains("<<EOF"));
        assert_eq!(line.iter().position(|b| *b == b'\n'), Some(line.len() - 1));
        assert!(command_input(&longest).len() < 3500);
    }

    #[tokio::test]
    async fn admin_with_a_command_needs_a_box_or_a_job_id() {
        let refused = exec(
            stub(Vec::new(), Ok(Vec::new())),
            &["--as-admin", "-c", "ls"],
        )
        .await;
        assert!(matches!(refused, CliError::Usage(_)));
        assert_eq!(refused.to_string(), ADMIN_NEEDS_TARGET);
    }

    #[test]
    fn the_filter_passes_only_allowlisted_csi() {
        for kept in [
            &b"\x1b[31m"[..],
            b"\x1b[0m",
            b"\x1b[2J",
            b"\x1b[1;5H",
            b"\x1b[K",
            b"\x1b[?25l",
            b"\x1b[?1049h",
        ] {
            assert_eq!(filtered(&[kept]), kept);
        }
        for dropped in [
            &b"\x1b[?1000h"[..],
            b"\x1b[>c",
            b"\x1b[=1h",
            b"\x1b[2 q",
            b"\x1b[3r",
            b"\x1b[4h",
            b"\x1b[?1;2$p",
            b"\x1b[6n",
            b"\x1b[18t",
        ] {
            assert_eq!(filtered(&[dropped]), b"");
        }
    }

    #[test]
    fn filter_output_is_not_a_flag() {
        assert!(Cli::try_parse_from(["fleet", "exec", "--filter-output"]).is_err());
    }
}
