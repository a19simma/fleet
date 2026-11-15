//! Extra web origins for passkey ceremonies, from `FLEET_WEB_EXTRA_ORIGINS`.

use std::fmt;

use url::{Host, Url};

/// Environment variable that holds the extra origins.
pub const EXTRA_ORIGINS_VAR: &str = "FLEET_WEB_EXTRA_ORIGINS";

/// Longest accepted origin entry, in bytes.
pub const MAX_EXTRA_ORIGIN_LEN: usize = 256;

/// Longest accepted `FLEET_WEB_EXTRA_ORIGINS` value, in bytes.
pub const MAX_EXTRA_ORIGINS_VALUE_LEN: usize = 4096;

/// Byte caps on the raw value and on each entry.
#[derive(Debug, Clone, Copy)]
struct Limits {
    entry: usize,
    list: usize,
}

const LIMITS: Limits = Limits {
    entry: MAX_EXTRA_ORIGIN_LEN,
    list: MAX_EXTRA_ORIGINS_VALUE_LEN,
};

/// Why `FLEET_WEB_EXTRA_ORIGINS` was refused. The message is fixed and never repeats the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExtraOriginsError {
    /// The list is set but `FLEET_WEB_ORIGIN` is not.
    NoPrimary,
    /// The raw value is longer than [`MAX_EXTRA_ORIGINS_VALUE_LEN`] bytes.
    ListTooLong,
    /// An entry between commas is empty.
    EmptyEntry,
    /// An entry is longer than [`MAX_EXTRA_ORIGIN_LEN`] bytes.
    EntryTooLong,
    /// An entry holds whitespace, a control character or a non-ASCII character.
    BadCharacter,
    /// An entry holds `*`.
    Wildcard,
    /// An entry holds `@`.
    Userinfo,
    /// An entry holds `\`.
    Backslash,
    /// An entry holds `?` or `#`.
    QueryOrFragment,
    /// An entry does not parse as an absolute URL.
    NotUrl,
    /// An entry uses a scheme other than `https`.
    NotHttps,
    /// An entry holds a path, a lone `/` included.
    Path,
    /// An entry host is an IP literal or not a domain name.
    NotDomain,
    /// An entry host ends with a dot.
    TrailingDot,
    /// An entry host has an empty label.
    EmptyLabel,
    /// An entry differs from its serialised origin: uppercase, a default port, or encoding.
    NotCanonical,
    /// An entry repeats an earlier entry.
    Duplicate,
    /// An entry repeats `FLEET_WEB_ORIGIN`.
    DuplicatePrimary,
}

impl ExtraOriginsError {
    /// The fixed refusal reason.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::NoPrimary => "requires FLEET_WEB_ORIGIN to be set",
            Self::ListTooLong => "the value is longer than the byte limit",
            Self::EmptyEntry => "an entry is empty",
            Self::EntryTooLong => "an entry is longer than the byte limit",
            Self::BadCharacter => {
                "an entry holds whitespace, a control character or a non-ASCII character"
            }
            Self::Wildcard => "an entry holds a wildcard",
            Self::Userinfo => "an entry holds userinfo",
            Self::Backslash => "an entry holds a backslash",
            Self::QueryOrFragment => "an entry holds a query or fragment",
            Self::NotUrl => "an entry is not an absolute URL",
            Self::NotHttps => "an entry does not use https",
            Self::Path => "an entry holds a path",
            Self::NotDomain => "an entry host is not a domain name",
            Self::TrailingDot => "an entry host ends with a dot",
            Self::EmptyLabel => "an entry host has an empty label",
            Self::NotCanonical => {
                "an entry is not a canonical origin: lowercase, no default port, no encoding"
            }
            Self::Duplicate => "an entry repeats another entry",
            Self::DuplicatePrimary => "an entry repeats FLEET_WEB_ORIGIN",
        }
    }
}

impl fmt::Display for ExtraOriginsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for ExtraOriginsError {}

/// Validated extra origins: absolute `https` origins with a domain host, each in canonical
/// serialised form, distinct from each other and from `FLEET_WEB_ORIGIN`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraOrigins {
    origins: Vec<Url>,
}

impl ExtraOrigins {
    /// Parses the comma-separated `raw` value. An empty value gives an empty list. `primary` is
    /// the raw `FLEET_WEB_ORIGIN`; a non-empty list without it is refused. When `primary` does
    /// not parse as a URL, the duplicate-of-primary check is skipped and no entry is refused for
    /// matching it.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExtraOriginsError`] found.
    pub fn parse(raw: &str, primary: Option<&str>) -> Result<Self, ExtraOriginsError> {
        parse_with(raw, primary, LIMITS)
    }

    /// The origins as URLs with the path `/` and no query, fragment or userinfo.
    pub fn urls(&self) -> &[Url] {
        &self.origins
    }

    /// Whether the list holds no origin.
    pub fn is_empty(&self) -> bool {
        self.origins.is_empty()
    }
}

fn parse_with(
    raw: &str,
    primary: Option<&str>,
    limits: Limits,
) -> Result<ExtraOrigins, ExtraOriginsError> {
    if raw.is_empty() {
        return Ok(ExtraOrigins::default());
    }
    if raw.len() > limits.list {
        return Err(ExtraOriginsError::ListTooLong);
    }
    let Some(primary) = primary.filter(|p| !p.is_empty()) else {
        return Err(ExtraOriginsError::NoPrimary);
    };
    let primary = Url::parse(primary)
        .ok()
        .map(|url| url.origin().ascii_serialization());
    let mut origins: Vec<Url> = Vec::new();
    for entry in raw.split(',') {
        let url = parse_entry(entry, limits)?;
        if primary.as_deref() == Some(entry) {
            return Err(ExtraOriginsError::DuplicatePrimary);
        }
        if origins.iter().any(|seen| seen == &url) {
            return Err(ExtraOriginsError::Duplicate);
        }
        origins.push(url);
    }
    Ok(ExtraOrigins { origins })
}

fn parse_entry(entry: &str, limits: Limits) -> Result<Url, ExtraOriginsError> {
    if entry.is_empty() {
        return Err(ExtraOriginsError::EmptyEntry);
    }
    if entry.len() > limits.entry {
        return Err(ExtraOriginsError::EntryTooLong);
    }
    if !entry.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ExtraOriginsError::BadCharacter);
    }
    if entry.contains('*') {
        return Err(ExtraOriginsError::Wildcard);
    }
    if entry.contains('@') {
        return Err(ExtraOriginsError::Userinfo);
    }
    if entry.contains('\\') {
        return Err(ExtraOriginsError::Backslash);
    }
    if entry.contains(['?', '#']) {
        return Err(ExtraOriginsError::QueryOrFragment);
    }
    let url = Url::parse(entry).map_err(|_| ExtraOriginsError::NotUrl)?;
    if url.scheme() != "https" {
        return Err(ExtraOriginsError::NotHttps);
    }
    if url.path() != "/" || entry.ends_with('/') {
        return Err(ExtraOriginsError::Path);
    }
    let Some(Host::Domain(host)) = url.host() else {
        return Err(ExtraOriginsError::NotDomain);
    };
    if host.ends_with('.') {
        return Err(ExtraOriginsError::TrailingDot);
    }
    if host.split('.').any(str::is_empty) {
        return Err(ExtraOriginsError::EmptyLabel);
    }
    if url.origin().ascii_serialization() != entry {
        return Err(ExtraOriginsError::NotCanonical);
    }
    Ok(url)
}

#[cfg(test)]
mod tests;
