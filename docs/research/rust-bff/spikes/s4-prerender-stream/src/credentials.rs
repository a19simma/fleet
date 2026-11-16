//! Session and CSRF credentials forwarded to the `fleet.v1` upstream.
//!
//! Mirrors `CallCredentials` and `credentialsInterceptor` in the UI's
//! `ui/src/lib/server/grpc.ts`: an anonymous call sends neither header, a
//! read sends `x-fleet-session`, a mutation sends `x-fleet-session` and
//! `x-fleet-csrf`. Values are validated once at construction, marked
//! sensitive for tonic and `http`, and never appear in `Debug` output or
//! error messages. [`CallCredentials`] adds the workload identity token in
//! `x-fleet-client` to every call.

use std::fmt;

use crate::client_token::{CLIENT_HEADER, ClientToken};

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
/// Forward it through [`CallCredentials`], which adds the client token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credentials {
    /// No session: neither header is sent.
    Anonymous,
    /// A read: `x-fleet-session` only.
    Read(SessionId),
    /// A mutation: `x-fleet-session` and `x-fleet-csrf`.
    Mutation(SessionId, Csrf),
}

/// Fixed message of the refusal when no client token has been loaded.
pub const MESSAGE_NO_CLIENT_TOKEN: &str = "client token not loaded";

/// The tonic [`Interceptor`] of every upstream call: the client token plus [`Credentials`].
///
/// Each call reads the token cached in [`ClientToken`] at that moment, so a
/// reread reaches the next call. With no token loaded the call is refused
/// with `Unavailable` and [`MESSAGE_NO_CLIENT_TOKEN`] before it is sent.
#[derive(Clone, Debug)]
pub struct CallCredentials {
    client: ClientToken,
    credentials: Credentials,
}

impl CallCredentials {
    /// Send `credentials` with the token cached in `client`.
    pub const fn new(client: ClientToken, credentials: Credentials) -> Self {
        Self {
            client,
            credentials,
        }
    }
}

impl Interceptor for CallCredentials {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        let client = self
            .client
            .current()
            .ok_or_else(|| Status::unavailable(MESSAGE_NO_CLIENT_TOKEN))?;
        let metadata = request.metadata_mut();
        metadata.insert(CLIENT_HEADER, client);
        if let Credentials::Read(session) | Credentials::Mutation(session, _) = &self.credentials {
            metadata.insert(SESSION_HEADER, session.0.clone());
        }
        if let Credentials::Mutation(_, csrf) = &self.credentials {
            metadata.insert(CSRF_HEADER, csrf.value.clone());
        }
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CLIENT_HEADER, CSRF_HEADER, CallCredentials, ClientToken, Credentials, Csrf, Interceptor,
        InvalidCredential, MAX_CREDENTIAL_LEN, MESSAGE_NO_CLIENT_TOKEN, MetadataValue, Request,
        SESSION_HEADER, SessionId,
    };
    use tonic::Code;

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
    fn forwarded_values_are_marked_sensitive() -> Result<(), Box<dyn std::error::Error>> {
        let mut creds = CallCredentials::new(
            ClientToken::fixed("client")?,
            Credentials::Mutation(SessionId::new("sid")?, Csrf::new("tok")?),
        );
        let Ok(req) = creds.call(Request::new(())) else {
            panic!("interceptor refused");
        };
        for key in [CLIENT_HEADER, SESSION_HEADER, CSRF_HEADER] {
            let value = req.metadata().get(key);
            assert!(value.is_some_and(MetadataValue::is_sensitive), "{key}");
        }
        Ok(())
    }

    #[test]
    fn a_call_without_a_loaded_client_token_is_refused_before_sending() {
        let mut creds = CallCredentials::new(ClientToken::unloaded(), Credentials::Anonymous);
        let Err(status) = creds.call(Request::new(())) else {
            panic!("interceptor sent a call with no client token");
        };
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(status.message(), MESSAGE_NO_CLIENT_TOKEN);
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
