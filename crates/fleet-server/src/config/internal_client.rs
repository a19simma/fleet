//! Identity of the services that may call the internal listener, from `FLEET_INTERNAL_*`.
//!
//! A caller on `FLEET_INTERNAL_LISTEN` presents a Kubernetes projected `ServiceAccount` token
//! with audience [`INTERNAL_AUDIENCE`] in the `x-fleet-client` header. The enrolment listener
//! `FLEET_ENROL_LISTEN` (ADR-0089) reads the same issuer, JWKS and token file settings and has
//! no allowlist. This module holds only the validated settings; it verifies no token.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;

use url::Url;

use super::{ConfigError, absolute, optional_address};

/// Variable with the address of the enrolment listener (ADR-0089). Unset or empty: off.
pub const ENROL_LISTEN_VAR: &str = "FLEET_ENROL_LISTEN";

/// Variable with the comma-separated allowlist of `system:serviceaccount:<ns>:<sa>` subjects.
pub const INTERNAL_CLIENTS_VAR: &str = "FLEET_INTERNAL_CLIENTS";

/// Variable with the token issuer, compared byte for byte with the `iss` claim.
pub const INTERNAL_ISSUER_VAR: &str = "FLEET_INTERNAL_ISSUER";

/// Variable that overrides [`DEFAULT_JWKS_URL`].
pub const INTERNAL_JWKS_URL_VAR: &str = "FLEET_INTERNAL_JWKS_URL";

/// Variable that overrides [`DEFAULT_CA_FILE`].
pub const INTERNAL_CA_FILE_VAR: &str = "FLEET_INTERNAL_CA_FILE";

/// Variable that overrides [`DEFAULT_TOKEN_FILE`].
pub const INTERNAL_TOKEN_FILE_VAR: &str = "FLEET_INTERNAL_TOKEN_FILE";

/// The `aud` a client token must carry.
pub const INTERNAL_AUDIENCE: &str = "fleet-server";

/// Where the API server publishes its signing keys.
pub const DEFAULT_JWKS_URL: &str = "https://kubernetes.default.svc/openid/v1/jwks";

/// The in-cluster CA bundle that signs the API server certificate.
pub const DEFAULT_CA_FILE: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";

/// fleet-server's own `ServiceAccount` token, sent to fetch the JWKS.
pub const DEFAULT_TOKEN_FILE: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";

/// Most subjects in [`INTERNAL_CLIENTS_VAR`].
pub const MAX_INTERNAL_CLIENTS: usize = 32;

/// Longest accepted [`INTERNAL_CLIENTS_VAR`] value, in bytes.
pub const MAX_INTERNAL_CLIENTS_VALUE_LEN: usize = 4096;

/// Longest namespace or `ServiceAccount` name, in bytes (a DNS-1123 label).
pub const MAX_SUBJECT_LABEL_LEN: usize = 63;

/// Longest accepted issuer or JWKS URL, in bytes.
pub const MAX_URL_LEN: usize = 512;

const SUBJECT_PREFIX: &str = "system:serviceaccount:";

/// Why an internal client setting was refused. The message is fixed and never repeats the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InternalClientError {
    /// The listener is on and the allowlist is set but empty.
    EmptyAllowlist,
    /// The allowlist value is longer than [`MAX_INTERNAL_CLIENTS_VALUE_LEN`] bytes.
    ListTooLong,
    /// The allowlist names more than [`MAX_INTERNAL_CLIENTS`] subjects.
    TooMany,
    /// An entry between commas is empty.
    EmptyEntry,
    /// An entry holds a byte outside lowercase ASCII letters, digits, `-` and `:`.
    BadCharacter,
    /// An entry does not start with `system:serviceaccount:`.
    NotServiceAccount,
    /// An entry does not have exactly a namespace and a name after the prefix.
    Segments,
    /// A namespace or name is empty.
    EmptySegment,
    /// A namespace or name is longer than [`MAX_SUBJECT_LABEL_LEN`] bytes.
    SegmentTooLong,
    /// A namespace or name starts or ends with `-`.
    HyphenEdge,
    /// An entry repeats an earlier entry.
    Duplicate,
    /// A URL is longer than [`MAX_URL_LEN`] bytes.
    UrlTooLong,
    /// A URL holds whitespace, a control character or a non-ASCII character.
    UrlCharacter,
    /// A URL does not parse as an absolute URL with a host.
    NotUrl,
    /// A URL uses a scheme other than `https`.
    NotHttps,
    /// A URL holds userinfo, a query or a fragment.
    UrlExtras,
    /// A setting is present while `FLEET_INTERNAL_LISTEN` is not.
    NoListener,
}

impl InternalClientError {
    /// The fixed refusal reason.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::EmptyAllowlist => {
                "must list at least one client when FLEET_INTERNAL_LISTEN is set"
            }
            Self::ListTooLong => "the value is longer than the byte limit",
            Self::TooMany => "lists more clients than the limit",
            Self::EmptyEntry => "an entry is empty",
            Self::BadCharacter => {
                "an entry holds a character outside lowercase letters, digits, '-' and ':'"
            }
            Self::NotServiceAccount => "an entry does not start with system:serviceaccount:",
            Self::Segments => "an entry is not system:serviceaccount:<namespace>:<name>",
            Self::EmptySegment => "an entry has an empty namespace or name",
            Self::SegmentTooLong => "an entry has a namespace or name longer than 63 bytes",
            Self::HyphenEdge => "an entry has a namespace or name that starts or ends with '-'",
            Self::Duplicate => "an entry repeats an earlier entry",
            Self::UrlTooLong => "the URL is longer than the byte limit",
            Self::UrlCharacter => {
                "the URL holds whitespace, a control character or a non-ASCII character"
            }
            Self::NotUrl => "the value is not an absolute URL with a host",
            Self::NotHttps => "the URL must use https",
            Self::UrlExtras => "the URL must not hold userinfo, a query or a fragment",
            Self::NoListener => "requires FLEET_INTERNAL_LISTEN to be set",
        }
    }
}

impl fmt::Display for InternalClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for InternalClientError {}

/// A `system:serviceaccount:<namespace>:<name>` subject whose two labels follow DNS-1123.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClientSubject(String);

impl ClientSubject {
    /// Parses one allowlist entry.
    ///
    /// # Errors
    ///
    /// Returns the [`InternalClientError`] for the first rule the entry breaks.
    pub fn parse(raw: &str) -> Result<Self, InternalClientError> {
        if raw.is_empty() {
            return Err(InternalClientError::EmptyEntry);
        }
        if !raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b':')
        {
            return Err(InternalClientError::BadCharacter);
        }
        let rest = raw
            .strip_prefix(SUBJECT_PREFIX)
            .ok_or(InternalClientError::NotServiceAccount)?;
        let mut parts = rest.split(':');
        let (Some(namespace), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(InternalClientError::Segments);
        };
        label(namespace)?;
        label(name)?;
        Ok(Self(raw.to_owned()))
    }

    /// The full subject, as the `sub` claim carries it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn label(raw: &str) -> Result<(), InternalClientError> {
    if raw.is_empty() {
        return Err(InternalClientError::EmptySegment);
    }
    if raw.len() > MAX_SUBJECT_LABEL_LEN {
        return Err(InternalClientError::SegmentTooLong);
    }
    if raw.starts_with('-') || raw.ends_with('-') {
        return Err(InternalClientError::HyphenEdge);
    }
    Ok(())
}

/// Parses the comma-separated allowlist. Nothing is trimmed.
///
/// # Errors
///
/// Returns [`InternalClientError`] for an empty or oversize list, a bad entry or a duplicate.
fn parse_clients(raw: &str) -> Result<Vec<ClientSubject>, InternalClientError> {
    if raw.is_empty() {
        return Err(InternalClientError::EmptyAllowlist);
    }
    if raw.len() > MAX_INTERNAL_CLIENTS_VALUE_LEN {
        return Err(InternalClientError::ListTooLong);
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in raw.split(',') {
        if out.len() == MAX_INTERNAL_CLIENTS {
            return Err(InternalClientError::TooMany);
        }
        let subject = ClientSubject::parse(part)?;
        if !seen.insert(subject.clone()) {
            return Err(InternalClientError::Duplicate);
        }
        out.push(subject);
    }
    Ok(out)
}

/// Parses an `https` URL with a host and no userinfo, query or fragment.
///
/// # Errors
///
/// Returns [`InternalClientError`] for the first rule the value breaks.
fn parse_https_url(raw: &str) -> Result<Url, InternalClientError> {
    if raw.len() > MAX_URL_LEN {
        return Err(InternalClientError::UrlTooLong);
    }
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(InternalClientError::UrlCharacter);
    }
    let url = Url::parse(raw).map_err(|_| InternalClientError::NotUrl)?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err(InternalClientError::NotUrl);
    }
    if url.scheme() != "https" {
        return Err(InternalClientError::NotHttps);
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(InternalClientError::UrlExtras);
    }
    Ok(url)
}

/// Validated identity settings for the internal listener.
///
/// Built only by [`crate::config::Config::from_lookup`], which refuses start when
/// `FLEET_INTERNAL_LISTEN` is set without a non-empty allowlist and an issuer, when
/// `FLEET_ENROL_LISTEN` is set without an issuer, or when any of these settings is set without
/// a listener that uses it. The allowlist is empty only when the enrolment listener runs alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalClientConfig {
    clients: Vec<ClientSubject>,
    issuer: String,
    jwks_url: Url,
    ca_file: PathBuf,
    token_file: PathBuf,
}

const ALL_VARS: [&str; 5] = [
    INTERNAL_CLIENTS_VAR,
    INTERNAL_ISSUER_VAR,
    INTERNAL_JWKS_URL_VAR,
    INTERNAL_CA_FILE_VAR,
    INTERNAL_TOKEN_FILE_VAR,
];

fn refuse(var: &'static str, err: InternalClientError) -> ConfigError {
    ConfigError::Invalid {
        var,
        reason: err.reason().to_owned(),
    }
}

fn file(
    lookup: &impl Fn(&str) -> Option<String>,
    var: &'static str,
    default: &str,
) -> Result<PathBuf, ConfigError> {
    lookup(var).filter(|v| !v.is_empty()).map_or_else(
        || Ok(PathBuf::from(default)),
        |v| absolute(PathBuf::from(v), var),
    )
}

/// The listeners and shared identity [`resolve`] reads.
pub(super) struct Resolved {
    pub(super) internal: Option<std::net::SocketAddr>,
    pub(super) enrol: Option<std::net::SocketAddr>,
    pub(super) identity: Option<InternalClientConfig>,
}

/// Reads `FLEET_INTERNAL_LISTEN`, `FLEET_ENROL_LISTEN` and the identity settings that go with
/// them.
///
/// Unset and empty values are the same, except that an empty allowlist with the internal
/// listener on is refused as [`InternalClientError::EmptyAllowlist`]. The allowlist is read only
/// with the internal listener on and refused as [`InternalClientError::NoListener`] without it.
pub(super) fn resolve(lookup: &impl Fn(&str) -> Option<String>) -> Result<Resolved, ConfigError> {
    let internal = optional_address(lookup, "FLEET_INTERNAL_LISTEN")?;
    let enrol = optional_address(lookup, ENROL_LISTEN_VAR)?;
    let set = |var: &str| lookup(var).is_some_and(|v| !v.is_empty());
    if internal.is_none() {
        let stray = if enrol.is_none() {
            ALL_VARS.into_iter().find(|var| set(var))
        } else {
            set(INTERNAL_CLIENTS_VAR).then_some(INTERNAL_CLIENTS_VAR)
        };
        if let Some(var) = stray {
            return Err(refuse(var, InternalClientError::NoListener));
        }
    }
    if internal.is_none() && enrol.is_none() {
        return Ok(Resolved {
            internal,
            enrol,
            identity: None,
        });
    }
    let clients = if internal.is_some() {
        let raw = lookup(INTERNAL_CLIENTS_VAR).ok_or(ConfigError::Missing(INTERNAL_CLIENTS_VAR))?;
        parse_clients(&raw).map_err(|err| refuse(INTERNAL_CLIENTS_VAR, err))?
    } else {
        Vec::new()
    };
    let issuer = lookup(INTERNAL_ISSUER_VAR)
        .filter(|v| !v.is_empty())
        .ok_or(ConfigError::Missing(INTERNAL_ISSUER_VAR))?;
    parse_https_url(&issuer).map_err(|err| refuse(INTERNAL_ISSUER_VAR, err))?;
    let jwks_url = lookup(INTERNAL_JWKS_URL_VAR)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_JWKS_URL.to_owned());
    let jwks_url = parse_https_url(&jwks_url).map_err(|err| refuse(INTERNAL_JWKS_URL_VAR, err))?;
    let identity = InternalClientConfig {
        clients,
        issuer,
        jwks_url,
        ca_file: file(lookup, INTERNAL_CA_FILE_VAR, DEFAULT_CA_FILE)?,
        token_file: file(lookup, INTERNAL_TOKEN_FILE_VAR, DEFAULT_TOKEN_FILE)?,
    };
    Ok(Resolved {
        internal,
        enrol,
        identity: Some(identity),
    })
}

impl InternalClientConfig {
    /// Subjects allowed to call, from [`INTERNAL_CLIENTS_VAR`]. No duplicates. Empty only when
    /// the internal listener is off and the enrolment listener runs alone.
    pub fn clients(&self) -> &[ClientSubject] {
        &self.clients
    }

    /// Whether `sub` is on the allowlist, by exact match.
    pub fn allows(&self, sub: &str) -> bool {
        self.clients.iter().any(|c| c.as_str() == sub)
    }

    /// The expected `iss`, from [`INTERNAL_ISSUER_VAR`], as written there.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// The expected `aud`: always [`INTERNAL_AUDIENCE`].
    pub const fn audience(&self) -> &'static str {
        INTERNAL_AUDIENCE
    }

    /// Where the signing keys are fetched, from [`INTERNAL_JWKS_URL_VAR`] or
    /// [`DEFAULT_JWKS_URL`].
    pub const fn jwks_url(&self) -> &Url {
        &self.jwks_url
    }

    /// Absolute path of the CA bundle, from [`INTERNAL_CA_FILE_VAR`] or [`DEFAULT_CA_FILE`].
    pub fn ca_file(&self) -> &std::path::Path {
        &self.ca_file
    }

    /// Absolute path of fleet-server's own token, from [`INTERNAL_TOKEN_FILE_VAR`] or
    /// [`DEFAULT_TOKEN_FILE`].
    pub fn token_file(&self) -> &std::path::Path {
        &self.token_file
    }
}

#[cfg(test)]
mod tests;
