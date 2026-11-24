//! A Claude setup token for `fleet box setup` (ADR-0115).
//!
//! The User makes the token with `claude setup-token` and keeps it in a secret store. The CLI
//! reads it from an environment variable or from a pipe, never from an argument, and sends it
//! once through the box shell relay to a prompt that writes it into the login directory on the
//! box. The server relays bytes and keeps none. [`SetupToken`] prints as `<redacted>`, has no
//! `Display` and never passes through `Scrub`. Every refusal is fixed text with no input in it.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use fleet_core::{LOGIN_TOKEN_READY, LoginName};
use fleet_proto::v1::shell_client_frame::Frame as ClientFrame;
use fleet_proto::v1::shell_server_frame::Frame as ServerFrame;
use fleet_proto::v1::shell_target::Target;
use fleet_proto::v1::{ShellClientFrame, ShellLoginToken, ShellOpen, ShellTarget};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tonic::codegen::tokio_stream::wrappers::ReceiverStream;

use super::CliError;
use super::exec::{CLIENT_KIND, ShellClient, bounded, ended, refuse_open, refuse_stream};

/// Longest setup token in bytes.
pub(crate) const MAX_TOKEN_BYTES: usize = 512;

/// Longest the box may take to print its ready marker and finish storing the token.
const STORE_WAIT: Duration = Duration::from_secs(60);

const COLS: u32 = 80;
const ROWS: u32 = 24;
const CHANNEL_DEPTH: usize = 4;

pub(crate) const TOKEN_ARGV: &str =
    "a setup token never goes on the command line, use --token-env <VAR> or --token-stdin";
pub(crate) const TOKEN_ENV_UNSET: &str = "the setup token variable is unset or empty";
pub(crate) const TOKEN_ENV_NAME: &str = "--token-env takes the name of a variable, not a token";
const TOKEN_INVALID: &str =
    "the setup token is not valid: expected 1 to 512 letters, digits, hyphens or underscores";
pub(crate) const TOKEN_STDIN_EMPTY: &str = "standard input held no setup token";
pub(crate) const TOKEN_STDIN_TERMINAL: &str =
    "--token-stdin reads a pipe, not a terminal: pipe the token in or use --token-env <VAR>";
const TOKEN_NO_READY: &str = "the box did not ask for the setup token in time";
const TOKEN_NOT_STORED: &str = "the box could not store the setup token";

/// A validated setup token: 1 to [`MAX_TOKEN_BYTES`] bytes of `A-Za-z0-9`, `-` and `_`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SetupToken(String);

impl SetupToken {
    /// Validates `raw` once. Trailing line breaks are dropped first.
    ///
    /// # Errors
    ///
    /// [`CliError::Refused`] with fixed text when the value is empty, too long or holds a byte
    /// outside the grammar.
    pub(crate) fn new(raw: &str) -> Result<Self, CliError> {
        let value = raw.trim_end_matches(['\r', '\n']);
        let fits = !value.is_empty()
            && value.len() <= MAX_TOKEN_BYTES
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if fits {
            Ok(Self(value.to_owned()))
        } else {
            Err(CliError::Refused(TOKEN_INVALID))
        }
    }

    /// Reads the token from the variable `name` through `lookup`.
    ///
    /// # Errors
    ///
    /// [`CliError::Refused`] with fixed text when `name` is not a variable name, the variable is
    /// unset or empty, or its value is not a valid token.
    pub(crate) fn from_env(
        name: &str,
        lookup: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Self, CliError> {
        let plain = name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !plain {
            return Err(CliError::Refused(TOKEN_ENV_NAME));
        }
        let value = lookup(name)
            .filter(|value| !value.trim().is_empty())
            .ok_or(CliError::Refused(TOKEN_ENV_UNSET))?;
        Self::new(&value)
    }

    /// Reads the token from `input`, at most one line.
    ///
    /// # Errors
    ///
    /// [`CliError::Refused`] with fixed text when input is empty or not a valid token and
    /// [`CliError::Io`] when reading fails.
    pub(crate) fn from_reader(input: &mut impl Read) -> Result<Self, CliError> {
        let mut raw = Vec::new();
        input
            .take(MAX_TOKEN_BYTES as u64 + 3)
            .read_to_end(&mut raw)?;
        let text = String::from_utf8(raw).map_err(|_| CliError::Refused(TOKEN_INVALID))?;
        let line = text.lines().next().unwrap_or_default();
        if line.is_empty() {
            return Err(CliError::Refused(TOKEN_STDIN_EMPTY));
        }
        Self::new(line)
    }

    fn frame(&self) -> Vec<u8> {
        let mut bytes = self.0.clone().into_bytes();
        bytes.push(b'\n');
        bytes
    }
}

impl fmt::Debug for SetupToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SetupToken(<redacted>)")
    }
}

/// Finds [`LOGIN_TOKEN_READY`] in a stream of frames, whatever the frame boundaries.
#[derive(Debug, Default)]
pub(crate) struct ReadyScan {
    tail: Vec<u8>,
}

impl ReadyScan {
    /// Feeds one frame of box output. Returns whether the marker has now been seen.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> bool {
        let marker = LOGIN_TOKEN_READY.as_bytes();
        self.tail.extend_from_slice(bytes);
        let seen = self
            .tail
            .windows(marker.len())
            .any(|window| window == marker);
        let keep = marker.len().saturating_sub(1);
        if self.tail.len() > keep {
            self.tail.drain(..self.tail.len() - keep);
        }
        seen
    }
}

fn open_frame(login: &LoginName, box_name: &str) -> ShellClientFrame {
    ShellClientFrame {
        frame: Some(ClientFrame::Open(ShellOpen {
            box_name: box_name.to_owned(),
            target: Some(ShellTarget {
                target: Some(Target::LoginToken(ShellLoginToken {
                    login: login.as_str().to_owned(),
                })),
            }),
            cols: COLS,
            rows: ROWS,
            as_admin: false,
            client_kind: CLIENT_KIND.to_owned(),
        })),
    }
}

async fn pump(
    inbound: &mut tonic::Streaming<fleet_proto::v1::ShellServerFrame>,
    frames: &mpsc::Sender<ShellClientFrame>,
    token: &SetupToken,
    sent: &mut bool,
) -> Result<(), CliError> {
    let mut scan = ReadyScan::default();
    loop {
        let frame = inbound
            .message()
            .await
            .map_err(|status| refuse_stream(&status))?
            .ok_or(CliError::Refused(TOKEN_NOT_STORED))?;
        match frame.frame {
            Some(ServerFrame::Data(bytes)) if !*sent && scan.feed(&bytes) => {
                frames
                    .send(ShellClientFrame {
                        frame: Some(ClientFrame::Data(token.frame())),
                    })
                    .await
                    .map_err(|_| CliError::Refused(TOKEN_NOT_STORED))?;
                *sent = true;
            }
            Some(ServerFrame::Ended(frame)) => {
                return match ended(&frame) {
                    Ok(()) if *sent => Ok(()),
                    Ok(()) => Err(CliError::Refused(TOKEN_NO_READY)),
                    Err(CliError::ShellExit(_)) => Err(CliError::Refused(TOKEN_NOT_STORED)),
                    Err(err) => Err(err),
                };
            }
            Some(ServerFrame::Data(_) | ServerFrame::Opened(_)) | None => {}
        }
    }
}

/// Stores `token` in the login directory `name` on the caller's own box `box_name`, which is
/// empty for the caller's only box.
///
/// Opens the login-token shell target, waits for the box's ready marker, sends the token as one
/// data frame and waits for the prompt to exit. Every byte the box sends is dropped: nothing is
/// printed and nothing is logged.
///
/// # Errors
///
/// [`CliError::Refused`] with fixed text for every refusal, a closed stream, a prompt that
/// exited non-zero and a box that did not print its marker within [`STORE_WAIT`].
pub(crate) async fn store(
    client: &mut ShellClient,
    deadline: Option<Duration>,
    (box_name, name): (&str, &LoginName),
    token: &SetupToken,
) -> Result<(), CliError> {
    let (frames, queued) = mpsc::channel(CHANNEL_DEPTH);
    frames
        .send(open_frame(name, box_name))
        .await
        .map_err(|_| CliError::Refused(TOKEN_NOT_STORED))?;
    let mut inbound = bounded(deadline, client.open_shell(ReceiverStream::new(queued)))
        .await?
        .map_err(|status| refuse_open(&status, false))?
        .into_inner();
    let mut sent = false;
    let waited = timeout(STORE_WAIT, pump(&mut inbound, &frames, token, &mut sent)).await;
    waited.unwrap_or_else(|_| {
        Err(CliError::Refused(if sent {
            TOKEN_NOT_STORED
        } else {
            TOKEN_NO_READY
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANARY: &str = "sk-ant-oat01-canary_0123456789";

    #[test]
    fn a_token_validates_once_and_prints_redacted() -> Result<(), CliError> {
        let token = SetupToken::new(&format!("{CANARY}\n"))?;
        assert_eq!(token.frame(), format!("{CANARY}\n").into_bytes());
        assert!(!format!("{token:?}").contains(CANARY));
        Ok(())
    }

    #[test]
    fn every_hostile_token_is_refused_with_fixed_text() {
        let long = "a".repeat(MAX_TOKEN_BYTES + 1);
        for raw in [
            "", "\n", "a b", "a\tb", "a;b", "a$b", "a\u{e9}", "a\nb", &long,
        ] {
            let Err(CliError::Refused(text)) = SetupToken::new(raw) else {
                panic!("{raw:?} was accepted");
            };
            assert_eq!(text, TOKEN_INVALID);
        }
    }

    #[test]
    fn an_unset_or_empty_variable_is_refused_without_naming_a_value() {
        for value in [None, Some(String::new()), Some("  \n".to_owned())] {
            let refused = SetupToken::from_env("FLEET_SETUP_TOKEN", |_| value.clone());
            assert!(matches!(refused, Err(CliError::Refused(TOKEN_ENV_UNSET))));
        }
        let pasted = SetupToken::from_env(CANARY.replace('-', "=").as_str(), |_| None);
        assert!(matches!(pasted, Err(CliError::Refused(TOKEN_ENV_NAME))));
        let named = SetupToken::from_env("FLEET_SETUP_TOKEN", |_| Some(CANARY.to_owned()));
        assert!(named.is_ok());
    }

    #[test]
    fn a_pipe_gives_one_line_and_an_empty_pipe_is_refused() -> Result<(), CliError> {
        let token = SetupToken::from_reader(&mut format!("{CANARY}\nrest").as_bytes())?;
        assert_eq!(token, SetupToken::new(CANARY)?);
        let empty = SetupToken::from_reader(&mut b"".as_slice());
        assert!(matches!(empty, Err(CliError::Refused(TOKEN_STDIN_EMPTY))));
        let long = "a".repeat(10_000);
        assert!(SetupToken::from_reader(&mut long.as_bytes()).is_err());
        Ok(())
    }

    #[test]
    fn the_marker_is_found_across_frame_boundaries_and_not_before() {
        let marker = LOGIN_TOKEN_READY.as_bytes();
        let (head, tail) = marker.split_at(7);
        let mut scan = ReadyScan::default();
        assert!(!scan.feed(b"noise before\r\n"));
        assert!(!scan.feed(head));
        assert!(scan.feed(tail));
        let mut whole = ReadyScan::default();
        assert!(whole.feed(&[b"x".as_slice(), marker, b"\r\n"].concat()));
    }
}
