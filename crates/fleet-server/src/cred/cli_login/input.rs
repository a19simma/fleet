//! Typed, validated client input of a CLI sign-in. Each parser fails closed with
//! [`CliLoginError::Invalid`] and keeps no part of a rejected value.

use std::net::IpAddr;

use chacha20poly1305::aead::OsRng;
use chacha20poly1305::aead::rand_core::RngCore;

use super::{CliLoginError, MAX_LABEL_CHARS};

const CHALLENGE_LEN: usize = 43;
const MAX_STATE_LEN: usize = 128;
const MIN_VERIFIER_LEN: usize = 43;
const MAX_VERIFIER_LEN: usize = 128;
const HANDLE_HEX_LEN: usize = 32;
const POLL_HEX_LEN: usize = 64;
const MAX_CODE_INPUT: usize = 64;
const MIN_PORT: u16 = 1024;

const SIGN_IN_ALPHABET: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";

const SIGN_IN_CODE_LEN: usize = 8;

fn is_b64url(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn is_lower_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

pub(super) fn random_hex_of(bytes: usize) -> String {
    use std::fmt::Write as _;

    let mut buf = vec![0_u8; bytes];
    OsRng.fill_bytes(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for byte in buf {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn exact_len(raw: &str, len: usize) -> bool {
    raw.len() == len
}

/// A PKCE S256 challenge: exactly 43 base64url characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge(String);

impl Challenge {
    /// Parses a challenge.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Invalid`] unless the value is 43 characters of `[A-Za-z0-9_-]`.
    pub fn new(raw: &str) -> Result<Self, CliLoginError> {
        if exact_len(raw, CHALLENGE_LEN) && raw.bytes().all(is_b64url) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(CliLoginError::Invalid)
        }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The CLI's anti-forgery state: 1 to 128 characters of `[A-Za-z0-9_-]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginState(String);

impl LoginState {
    /// Parses a state.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Invalid`] for an empty, over-long or out-of-alphabet value.
    pub fn new(raw: &str) -> Result<Self, CliLoginError> {
        let len = raw.bytes().take(MAX_STATE_LEN + 1).count();
        if (1..=MAX_STATE_LEN).contains(&len) && raw.bytes().all(is_b64url) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(CliLoginError::Invalid)
        }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

/// An unprivileged loopback port, 1024 to 65535.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Port(u16);

impl Port {
    /// Parses a port from the wire integer.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Invalid`] below 1024 or above 65535.
    pub fn new(raw: u32) -> Result<Self, CliLoginError> {
        match u16::try_from(raw) {
            Ok(port) if port >= MIN_PORT => Ok(Self(port)),
            _ => Err(CliLoginError::Invalid),
        }
    }

    /// The port number.
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// A CLI host label: at most 40 printable ASCII characters. Anything else becomes empty, so a
/// hostile label never reaches a page or a token name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CliLabel(String);

impl CliLabel {
    /// Reads at most `MAX_LABEL_CHARS + 1` characters and keeps the label only when every one is
    /// printable ASCII and the label fits.
    pub fn sanitize(raw: &str) -> Self {
        let mut chars = raw.chars().take(MAX_LABEL_CHARS + 1);
        let kept: String = chars.by_ref().collect();
        if kept.chars().count() <= MAX_LABEL_CHARS
            && kept.bytes().all(|b| (0x20..=0x7e).contains(&b))
            && kept.trim() == kept
        {
            Self(kept)
        } else {
            Self(String::new())
        }
    }

    /// The label text, empty when none was sent or it was refused.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A PKCE verifier: 43 to 128 characters of `[A-Za-z0-9-._~]` (RFC 7636).
#[derive(Clone, PartialEq, Eq)]
pub struct Verifier(String);

impl Verifier {
    /// Parses a verifier.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Invalid`] for a wrong length or alphabet.
    pub fn new(raw: &str) -> Result<Self, CliLoginError> {
        let len = raw.bytes().take(MAX_VERIFIER_LEN + 1).count();
        let ok = (MIN_VERIFIER_LEN..=MAX_VERIFIER_LEN).contains(&len)
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
        if ok {
            Ok(Self(raw.to_owned()))
        } else {
            Err(CliLoginError::Invalid)
        }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Verifier([REDACTED])")
    }
}

/// A lowercase hexadecimal secret of exactly `LEN` characters. Its `Debug` output is redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct HexSecret<const LEN: usize>(String);

impl<const LEN: usize> HexSecret<LEN> {
    /// Parses the value: lowercase hexadecimal of the exact length.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Invalid`] for any other value.
    pub fn new(raw: &str) -> Result<Self, CliLoginError> {
        if exact_len(raw, LEN) && raw.bytes().all(is_lower_hex) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(CliLoginError::Invalid)
        }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl<const LEN: usize> std::fmt::Debug for HexSecret<LEN> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HexSecret([REDACTED])")
    }
}

/// The opaque id of one request in a browser URL: 32 lowercase hex characters.
pub type Handle = HexSecret<HANDLE_HEX_LEN>;

/// The secret a device-sign-in CLI polls with: 64 lowercase hex characters.
pub type PollSecret = HexSecret<POLL_HEX_LEN>;

/// The one-shot code of a loopback sign-in: 32 lowercase hex characters.
pub type AuthCode = HexSecret<HANDLE_HEX_LEN>;

pub(super) fn new_handle() -> String {
    random_hex_of(HANDLE_HEX_LEN / 2)
}

pub(super) fn new_poll_secret() -> String {
    random_hex_of(POLL_HEX_LEN / 2)
}

/// A normalised sign-in code of 8 characters from [`SIGN_IN_ALPHABET`].
#[derive(Clone, PartialEq, Eq)]
pub struct SignInCode(String);

impl SignInCode {
    /// Normalises what a User typed: ASCII whitespace and dashes are dropped and ASCII letters
    /// are uppercased. Anything else outside the alphabet, or a wrong length, is refused. At
    /// most 64 characters are read.
    ///
    /// # Errors
    ///
    /// [`CliLoginError::Invalid`].
    pub fn parse(raw: &str) -> Result<Self, CliLoginError> {
        let mut out = String::with_capacity(SIGN_IN_CODE_LEN);
        for (read, ch) in raw.chars().enumerate() {
            if read >= MAX_CODE_INPUT {
                return Err(CliLoginError::Invalid);
            }
            if ch.is_ascii_whitespace() || ch == '-' {
                continue;
            }
            let up = ch.to_ascii_uppercase();
            if !up.is_ascii() || !SIGN_IN_ALPHABET.contains(&(up as u8)) {
                return Err(CliLoginError::Invalid);
            }
            if out.len() == SIGN_IN_CODE_LEN {
                return Err(CliLoginError::Invalid);
            }
            out.push(up);
        }
        if out.len() == SIGN_IN_CODE_LEN {
            Ok(Self(out))
        } else {
            Err(CliLoginError::Invalid)
        }
    }

    pub(super) fn generate() -> Self {
        let mut out = String::with_capacity(SIGN_IN_CODE_LEN);
        let mut byte = [0_u8; 1];
        while out.len() < SIGN_IN_CODE_LEN {
            OsRng.fill_bytes(&mut byte);
            if byte[0] < 240
                && let Some(letter) = SIGN_IN_ALPHABET.get(usize::from(byte[0] % 20))
            {
                out.push(char::from(*letter));
            }
        }
        Self(out)
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    /// The code as shown to the User, `XXXX-XXXX`.
    pub fn display(&self) -> String {
        format!("{}-{}", &self.0[..4], &self.0[4..])
    }
}

impl std::fmt::Debug for SignInCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignInCode([REDACTED])")
    }
}

/// The key a client is rate limited under: an IPv4 address, an IPv6 `/64`, or one shared bucket
/// when the server cannot read an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientKey(String);

impl ClientKey {
    /// The shared key for a request whose address is unknown.
    pub const UNKNOWN: &'static str = "unknown";

    /// Builds a key from an optional peer address.
    pub fn new(ip: Option<IpAddr>) -> Self {
        Self(match ip {
            Some(IpAddr::V4(v4)) => v4.to_string(),
            Some(IpAddr::V6(v6)) => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
            None => Self::UNKNOWN.to_owned(),
        })
    }

    /// The key text, at most 64 bytes.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
