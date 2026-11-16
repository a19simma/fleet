//! Workload identity sent to fleet-server's internal listener in `x-fleet-client`.
//!
//! ADR-0082: every call to 7071 carries the pod's projected service account
//! token. [`ClientToken`] caches the token in memory so the per-call
//! interceptor never does IO; [`ClientToken::spawn_refresh`] rereads the file
//! every [`CLIENT_TOKEN_REFRESH`]. A failed or refused reread keeps the last
//! good value. The token never appears in `Debug` output, an error message or
//! a warning. Reads use blocking std IO capped at [`MAX_CLIENT_TOKEN_LEN`]
//! plus one byte: the file is a few KiB on a local volume.

use std::{
    fmt,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock},
    time::Duration,
};

use tokio::task::JoinHandle;
use tonic::metadata::{AsciiMetadataValue, MetadataValue};

/// gRPC metadata key carrying the client's projected service account token.
pub const CLIENT_HEADER: &str = "x-fleet-client";

/// Longest accepted token, in bytes: fleet-server refuses a longer one.
pub const MAX_CLIENT_TOKEN_LEN: usize = 8 * 1024;

/// Interval between rereads of the token file.
pub const CLIENT_TOKEN_REFRESH: Duration = Duration::from_secs(30);

const REDACTED: &str = "<redacted>";

/// Why a token file was refused. Carries no part of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientTokenError {
    /// The file could not be opened or read.
    Unreadable,
    /// The file is empty.
    Empty,
    /// The file is longer than [`MAX_CLIENT_TOKEN_LEN`] bytes.
    TooLong,
    /// The file holds a byte outside visible ASCII (`!` to `~`), a newline included.
    IllegalByte,
}

impl fmt::Display for ClientTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreadable => "client token file is unreadable",
            Self::Empty => "client token file is empty",
            Self::TooLong => "client token file is too long",
            Self::IllegalByte => "client token file holds a byte outside visible ASCII",
        })
    }
}

impl std::error::Error for ClientTokenError {}

fn parse(raw: &[u8]) -> Result<AsciiMetadataValue, ClientTokenError> {
    if raw.is_empty() {
        return Err(ClientTokenError::Empty);
    }
    if raw.len() > MAX_CLIENT_TOKEN_LEN {
        return Err(ClientTokenError::TooLong);
    }
    if !raw.iter().all(u8::is_ascii_graphic) {
        return Err(ClientTokenError::IllegalByte);
    }
    let text = std::str::from_utf8(raw).map_err(|_| ClientTokenError::IllegalByte)?;
    let mut value: AsciiMetadataValue =
        MetadataValue::try_from(text).map_err(|_| ClientTokenError::IllegalByte)?;
    value.set_sensitive(true);
    Ok(value)
}

fn read(path: &Path) -> Result<AsciiMetadataValue, ClientTokenError> {
    let file = std::fs::File::open(path).map_err(|_| ClientTokenError::Unreadable)?;
    let mut raw = Vec::new();
    file.take(MAX_CLIENT_TOKEN_LEN as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| ClientTokenError::Unreadable)?;
    parse(&raw)
}

/// Shared handle on the cached client token. Clones see the same value.
#[derive(Clone, Default)]
pub struct ClientToken(Arc<RwLock<Option<AsciiMetadataValue>>>);

impl ClientToken {
    /// A handle with no token yet: calls through it are refused and `/readyz` is 503.
    pub fn unloaded() -> Self {
        Self::default()
    }

    /// A handle holding `raw`, validated as a token file's contents would be.
    ///
    /// # Errors
    ///
    /// [`ClientTokenError`] when `raw` is empty, over
    /// [`MAX_CLIENT_TOKEN_LEN`] bytes, or holds a byte outside visible ASCII.
    pub fn fixed(raw: &str) -> Result<Self, ClientTokenError> {
        let token = Self::unloaded();
        token.store(parse(raw.as_bytes())?);
        Ok(token)
    }

    /// Read the token file at `path` once, for startup.
    ///
    /// # Errors
    ///
    /// [`ClientTokenError`] when the file is unreadable, empty, over
    /// [`MAX_CLIENT_TOKEN_LEN`] bytes, or holds a byte outside visible ASCII.
    pub fn load(path: &Path) -> Result<Self, ClientTokenError> {
        let token = Self::unloaded();
        token.reload(path)?;
        Ok(token)
    }

    /// Reread `path` and replace the cached token. On error the cached token stays.
    ///
    /// # Errors
    ///
    /// The same as [`ClientToken::load`].
    pub fn reload(&self, path: &Path) -> Result<(), ClientTokenError> {
        self.store(read(path)?);
        Ok(())
    }

    /// Whether the cached token equals `raw`. Compares without exposing the token.
    pub fn holds(&self, raw: &str) -> bool {
        self.current()
            .is_some_and(|value| value.as_bytes() == raw.as_bytes())
    }

    /// Reread `path` every `every` until the returned [`Refresh`] drops.
    ///
    /// Each failed reread passes its [`ClientTokenError`] to `warn` and keeps
    /// the cached token. The first reread runs one interval after the call.
    pub fn spawn_refresh(
        &self,
        path: PathBuf,
        every: Duration,
        warn: impl Fn(ClientTokenError) + Send + 'static,
    ) -> Refresh {
        let token = self.clone();
        let mut next = tokio::time::Instant::now() + every;
        Refresh(tokio::spawn(async move {
            loop {
                tokio::time::sleep_until(next).await;
                next += every;
                if let Err(error) = token.reload(&path) {
                    warn(error);
                }
            }
        }))
    }

    pub(crate) fn current(&self) -> Option<AsciiMetadataValue> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn store(&self, value: AsciiMetadataValue) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(value);
    }
}

impl fmt::Debug for ClientToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ClientToken").field(&REDACTED).finish()
    }
}

/// Owner of the refresh task started by [`ClientToken::spawn_refresh`]; dropping it stops the task.
#[derive(Debug)]
#[must_use = "dropping the handle stops the refresh"]
pub struct Refresh(JoinHandle<()>);

impl Refresh {
    /// Whether the refresh task has stopped.
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientTokenError, MAX_CLIENT_TOKEN_LEN, parse};

    #[test]
    fn parse_refuses_each_hostile_value_with_its_reason() {
        let over = vec![b'a'; MAX_CLIENT_TOKEN_LEN + 1];
        let cases: [(&str, &[u8], ClientTokenError); 9] = [
            ("empty", b"", ClientTokenError::Empty),
            ("over cap", &over, ClientTokenError::TooLong),
            ("trailing newline", b"tok\n", ClientTokenError::IllegalByte),
            ("trailing crlf", b"tok\r\n", ClientTokenError::IllegalByte),
            ("space", b"to k", ClientTokenError::IllegalByte),
            ("tab", b"to\tk", ClientTokenError::IllegalByte),
            ("nul", b"to\0k", ClientTokenError::IllegalByte),
            ("non-ascii byte", b"to\xffk", ClientTokenError::IllegalByte),
            (
                "utf-8 nel",
                "to\u{85}k".as_bytes(),
                ClientTokenError::IllegalByte,
            ),
        ];
        for (name, raw, want) in cases {
            assert_eq!(parse(raw).err(), Some(want), "{name}");
        }
    }

    #[test]
    fn parse_accepts_a_value_exactly_at_the_cap_and_marks_it_sensitive() {
        let at = vec![b'a'; MAX_CLIENT_TOKEN_LEN];
        assert!(parse(&at).is_ok_and(|v| v.is_sensitive()));
        assert!(parse(b"eyJ.a-b_c.d").is_ok());
    }
}
