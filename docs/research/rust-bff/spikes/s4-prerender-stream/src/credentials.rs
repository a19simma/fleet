//! Session and CSRF credentials forwarded to the `fleet.v1` upstream.
//!
//! Mirrors `CallCredentials` and `credentialsInterceptor` in the UI's
//! `ui/src/lib/server/grpc.ts`: an anonymous call sends neither header, a
//! read sends `x-fleet-session`, a mutation sends `x-fleet-session` and
//! `x-fleet-csrf`. Values are validated once at construction, marked
//! sensitive for tonic and `http`, and never appear in `Debug` output or
//! error messages.

use std::fmt;

use tonic::{
    Request, Status,
    metadata::{AsciiMetadataValue, MetadataValue},
    service::Interceptor,
};

/// gRPC metadata key carrying the browser session id.
pub const SESSION_HEADER: &str = "x-fleet-session";

/// gRPC metadata key carrying the CSRF token on mutating calls.
pub const CSRF_HEADER: &str = "x-fleet-csrf";

/// Longest accepted credential value, in bytes.
pub const MAX_CREDENTIAL_LEN: usize = 256;

const REDACTED: &str = "<redacted>";

/// Why a credential value was refused. Carries no part of the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidCredential {
    /// The value is empty.
    Empty,
    /// The value is longer than [`MAX_CREDENTIAL_LEN`] bytes.
    TooLong,
    /// The value holds a byte outside visible ASCII (`!` to `~`).
    IllegalByte,
}

impl fmt::Display for InvalidCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "credential is empty",
            Self::TooLong => "credential is too long",
            Self::IllegalByte => "credential holds an illegal byte",
        })
    }
}

impl std::error::Error for InvalidCredential {}

fn validate(raw: &str) -> Result<AsciiMetadataValue, InvalidCredential> {
    if raw.is_empty() {
        return Err(InvalidCredential::Empty);
    }
    if raw.len() > MAX_CREDENTIAL_LEN {
        return Err(InvalidCredential::TooLong);
    }
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(InvalidCredential::IllegalByte);
    }
    let mut value: AsciiMetadataValue =
        MetadataValue::try_from(raw).map_err(|_| InvalidCredential::IllegalByte)?;
    value.set_sensitive(true);
    Ok(value)
}

/// A validated browser session id.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SessionId(AsciiMetadataValue);

impl SessionId {
    /// Validate `raw` as a session id.
    ///
    /// # Errors
    ///
    /// [`InvalidCredential`] when `raw` is empty, over
    /// [`MAX_CREDENTIAL_LEN`] bytes, or holds a byte outside visible ASCII.
    pub fn new(raw: &str) -> Result<Self, InvalidCredential> {
        validate(raw).map(Self)
    }
}

impl fmt::Debug for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SessionId").field(&REDACTED).finish()
    }
}

/// A validated CSRF token, kept as metadata and as the text it was built from.
#[derive(Clone, PartialEq, Eq)]
pub struct Csrf {
    value: AsciiMetadataValue,
    text: Box<str>,
}

impl Csrf {
    /// Validate `raw` as a CSRF token.
    ///
    /// # Errors
    ///
    /// [`InvalidCredential`] when `raw` is empty, over
    /// [`MAX_CREDENTIAL_LEN`] bytes, or holds a byte outside visible ASCII.
    pub fn new(raw: &str) -> Result<Self, InvalidCredential> {
        validate(raw).map(|value| Self {
            value,
            text: raw.into(),
        })
    }

    pub(crate) fn expose(&self) -> &str {
        &self.text
    }
}

impl fmt::Debug for Csrf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Csrf").field(&REDACTED).finish()
    }
}

/// Credentials forwarded on one upstream call.
///
/// A read carries only the session. A mutation also carries the CSRF token
/// the browser sent, so fleet-server verifies it on every non-read RPC.
/// Use the value as a tonic [`Interceptor`] via `with_interceptor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credentials {
    /// No session: neither header is sent.
    Anonymous,
    /// A read: `x-fleet-session` only.
    Read(SessionId),
    /// A mutation: `x-fleet-session` and `x-fleet-csrf`.
    Mutation(SessionId, Csrf),
}

impl Interceptor for Credentials {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        let metadata = request.metadata_mut();
        if let Self::Read(session) | Self::Mutation(session, _) = self {
            metadata.insert(SESSION_HEADER, session.0.clone());
        }
        if let Self::Mutation(_, csrf) = self {
            metadata.insert(CSRF_HEADER, csrf.value.clone());
        }
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CSRF_HEADER, Credentials, Csrf, Interceptor, InvalidCredential, MAX_CREDENTIAL_LEN,
        MetadataValue, Request, SESSION_HEADER, SessionId,
    };

    fn hostile() -> Vec<(&'static str, String, InvalidCredential)> {
        vec![
            ("empty", String::new(), InvalidCredential::Empty),
            (
                "over-long",
                "a".repeat(MAX_CREDENTIAL_LEN + 1),
                InvalidCredential::TooLong,
            ),
            (
                "multibyte over cap in bytes",
                "é".repeat(MAX_CREDENTIAL_LEN / 2 + 1),
                InvalidCredential::TooLong,
            ),
            ("cr", "ab\rcd".into(), InvalidCredential::IllegalByte),
            ("lf", "ab\ncd".into(), InvalidCredential::IllegalByte),
            ("crlf", "ab\r\ncd".into(), InvalidCredential::IllegalByte),
            ("nul", "ab\0cd".into(), InvalidCredential::IllegalByte),
            ("space", "ab cd".into(), InvalidCredential::IllegalByte),
            ("tab", "ab\tcd".into(), InvalidCredential::IllegalByte),
            (
                "leading space",
                " abcd".into(),
                InvalidCredential::IllegalByte,
            ),
            ("del", "ab\u{7f}cd".into(), InvalidCredential::IllegalByte),
            ("non-ascii", "abécd".into(), InvalidCredential::IllegalByte),
            ("nel", "ab\u{85}cd".into(), InvalidCredential::IllegalByte),
            (
                "u+2028",
                "ab\u{2028}cd".into(),
                InvalidCredential::IllegalByte,
            ),
        ]
    }

    #[test]
    fn hostile_values_are_refused_with_the_exact_reason() {
        for (name, raw, want) in hostile() {
            assert_eq!(SessionId::new(&raw).err(), Some(want), "session {name}");
            assert_eq!(Csrf::new(&raw).err(), Some(want), "csrf {name}");
        }
    }

    #[test]
    fn legal_values_at_the_cap_are_accepted() {
        let at_cap = "~".repeat(MAX_CREDENTIAL_LEN);
        for raw in ["a", "!", at_cap.as_str(), "Zx9-_.~+/="] {
            assert!(SessionId::new(raw).is_ok(), "session {raw}");
            assert!(Csrf::new(raw).is_ok(), "csrf {raw}");
        }
    }

    #[test]
    fn forwarded_values_are_marked_sensitive() -> Result<(), InvalidCredential> {
        let mut creds = Credentials::Mutation(SessionId::new("sid")?, Csrf::new("tok")?);
        let Ok(req) = creds.call(Request::new(())) else {
            panic!("interceptor refused");
        };
        for key in [SESSION_HEADER, CSRF_HEADER] {
            let value = req.metadata().get(key);
            assert!(value.is_some_and(MetadataValue::is_sensitive), "{key}");
        }
        Ok(())
    }

    #[test]
    fn errors_never_echo_the_value() {
        for (name, raw, _) in hostile() {
            let Err(err) = SessionId::new(&format!("{raw}SECRETMARK")) else {
                continue;
            };
            assert!(!err.to_string().contains("SECRETMARK"), "{name}");
            assert!(!format!("{err:?}").contains("SECRETMARK"), "{name}");
        }
    }
}
