//! Claude login names and the per-User login cap (ADR-0094).

use std::fmt;
use std::str::FromStr;

/// Most Claude logins one User may register (ADR-0087, ADR-0094).
pub const MAX_LOGINS_PER_USER: usize = 5;

/// Most Jobs one login may run at once (ADR-0116). Shared by server and CLI.
pub const MAX_LOGIN_JOBS: u32 = 8;

/// Jobs a token login runs at once until its owner sets another cap (ADR-0116).
pub const DEFAULT_TOKEN_LOGIN_JOBS: u32 = 3;

/// Jobs an interactive (`oauth`) login runs at once. Raising it needs a force flag (ADR-0116).
pub const DEFAULT_OAUTH_LOGIN_JOBS: u32 = 1;

/// Most names one `SyncLogins` request carries (ADR-0112). fleetd skips the sync when the logins
/// root holds more directories than this, and the server refuses a longer list.
pub const MAX_LOGIN_SYNC_NAMES: usize = 64;

/// How a login's credential reaches the owner's other boxes (ADR-0121).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FanoutMode {
    /// The owner stores a long-lived setup token on each box (ADR-0115).
    #[default]
    SetupToken,
    /// The login box derives an access-token-only credential and the server relays it.
    InteractiveFanout,
}

/// Longest login name, in bytes.
pub const MAX_LOGIN_NAME_BYTES: usize = 32;

/// Why a string is not a [`LoginName`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoginNameError {
    /// The name is empty.
    Empty,
    /// The name is longer than [`MAX_LOGIN_NAME_BYTES`] bytes.
    TooLong,
    /// The name holds a byte outside `a-z`, `0-9` and `-`.
    BadCharacter,
    /// The name starts with a hyphen, which a command line reads as an option.
    LeadingHyphen,
}

impl fmt::Display for LoginNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "login name is empty",
            Self::TooLong => "login name is longer than 32 bytes",
            Self::BadCharacter => "login name may hold only a-z, 0-9 and hyphen",
            Self::LeadingHyphen => "login name must not start with a hyphen",
        })
    }
}

impl std::error::Error for LoginNameError {}

/// The line the box prints, after it turned echo off, when it waits for a setup token on the
/// login-token shell target (ADR-0115). The client sends the token only after it has read this.
pub const LOGIN_TOKEN_READY: &str = "FLEET-LOGIN-TOKEN-READY";

/// A validated Claude login name: 1 to 32 bytes of `a-z`, `0-9` and `-`, not starting with a
/// hyphen.
///
/// The name becomes a path segment of `~/.claude-logins/<name>/`, so the grammar has no
/// separator, no dot and no control byte.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LoginName(String);

impl LoginName {
    /// Validates and wraps a login name.
    ///
    /// # Errors
    ///
    /// Returns the first [`LoginNameError`] in this order: empty, over 32 bytes, a byte outside
    /// `a-z0-9-`, a leading hyphen.
    pub fn new(raw: &str) -> Result<Self, LoginNameError> {
        if raw.is_empty() {
            return Err(LoginNameError::Empty);
        }
        if raw.len() > MAX_LOGIN_NAME_BYTES {
            return Err(LoginNameError::TooLong);
        }
        if !raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(LoginNameError::BadCharacter);
        }
        if raw.starts_with('-') {
            return Err(LoginNameError::LeadingHyphen);
        }
        Ok(Self(raw.to_owned()))
    }

    /// The name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LoginName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for LoginName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for LoginName {
    type Err = LoginNameError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::new(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_each_hostile_row() {
        let over = "a".repeat(MAX_LOGIN_NAME_BYTES + 1);
        let rows: [(&str, LoginNameError); 24] = [
            ("", LoginNameError::Empty),
            (&over, LoginNameError::TooLong),
            ("a/b", LoginNameError::BadCharacter),
            ("..", LoginNameError::BadCharacter),
            ("a\0b", LoginNameError::BadCharacter),
            ("Work", LoginNameError::BadCharacter),
            ("caf\u{e9}", LoginNameError::BadCharacter),
            ("a b", LoginNameError::BadCharacter),
            (" a", LoginNameError::BadCharacter),
            ("a\r\nb", LoginNameError::BadCharacter),
            ("a\n", LoginNameError::BadCharacter),
            ("a\\b", LoginNameError::BadCharacter),
            ("a\tb", LoginNameError::BadCharacter),
            ("a$b", LoginNameError::BadCharacter),
            ("a;b", LoginNameError::BadCharacter),
            ("a`b", LoginNameError::BadCharacter),
            ("a\u{85}b", LoginNameError::BadCharacter),
            ("a\u{2028}b", LoginNameError::BadCharacter),
            ("~", LoginNameError::BadCharacter),
            ("a=b", LoginNameError::BadCharacter),
            ("a'b", LoginNameError::BadCharacter),
            ("a\"b", LoginNameError::BadCharacter),
            ("-work", LoginNameError::LeadingHyphen),
            ("--help", LoginNameError::LeadingHyphen),
        ];
        for (raw, want) in rows {
            assert_eq!(LoginName::new(raw), Err(want), "{raw:?}");
        }
        let longest = "a".repeat(MAX_LOGIN_NAME_BYTES);
        for ok in ["work", "a-b-9", longest.as_str()] {
            assert_eq!(LoginName::new(ok).unwrap().as_str(), ok);
        }
    }
}
