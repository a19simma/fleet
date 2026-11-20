//! The box bearer token as one shared handle.
//!
//! A managed box gets a 24 hour token from `EnrolBox` and renews it, so no consumer may copy the
//! value once at startup. Every gRPC client holds a clone of one [`Token`] and builds its
//! `authorization` header from it on each call. [`Token::set`] swaps the value for all clones at
//! once. A static box wraps its `FLEET_TOKEN` in the same type and never calls `set`.
//!
//! The value is zeroed when replaced and when the last clone drops. Zeroing is partial: the
//! header value tonic builds per call and the HTTP/2 buffers are not zeroed.

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use tonic::metadata::{Ascii, MetadataValue};
use zeroize::Zeroizing;

use crate::Error;

/// A bearer token shared by every clone. `Debug` hides the value.
#[derive(Clone)]
pub struct Token(Arc<RwLock<Zeroizing<String>>>);

impl Token {
    /// Wraps a token value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(Arc::new(RwLock::new(Zeroizing::new(value.into()))))
    }

    /// Replaces the value for this handle and every clone. The old value is zeroed.
    ///
    /// The lock is never held across an await point, so a plain read from async code cannot
    /// stall a writer.
    pub fn set(&self, value: impl Into<String>) {
        let mut held = self.0.write().unwrap_or_else(PoisonError::into_inner);
        *held = Zeroizing::new(value.into());
    }

    /// Returns a zeroed-on-drop copy of the current value.
    pub fn current(&self) -> Zeroizing<String> {
        let held = self.0.read().unwrap_or_else(PoisonError::into_inner);
        Zeroizing::new(held.as_str().to_owned())
    }

    /// Builds the `authorization` header value for the current token, marked sensitive.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidValue`] when the token is not a valid header value. The error
    /// never contains it.
    pub fn header(&self) -> Result<MetadataValue<Ascii>, Error> {
        let current = self.current();
        let invalid = || Error::InvalidValue {
            name: crate::poller::TOKEN_ENV,
            value: String::from("<redacted>"),
        };
        if !current.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid());
        }
        let text = Zeroizing::new(format!("Bearer {}", current.as_str()));
        let mut header: MetadataValue<Ascii> = text.as_str().parse().map_err(|_| invalid())?;
        header.set_sensitive(true);
        Ok(header)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_value() {
        let token = Token::new("tok-secret-0123456789");
        assert_eq!(format!("{token:?}"), "Token(<redacted>)");
    }

    #[test]
    fn a_set_reaches_every_clone() {
        let first = Token::new("tok-old");
        let second = first.clone();
        first.set("tok-new");
        assert_eq!(second.current().as_str(), "tok-new");
        assert_eq!(
            second
                .header()
                .ok()
                .and_then(|h| h.to_str().map(str::to_owned).ok()),
            Some("Bearer tok-new".to_owned())
        );
    }

    #[test]
    fn the_header_is_sensitive() {
        let header = Token::new("tok-abc").header().ok();
        assert!(header.is_some_and(|h| h.is_sensitive()));
    }

    #[test]
    fn a_value_that_is_no_header_fails_without_echoing_it() {
        for bad in ["tok\r\nx", "tok\n", "tok\u{e9}", "tok\0"] {
            let err = Token::new(bad).header().err().map(|e| e.to_string());
            let text = err.unwrap_or_default();
            assert!(text.contains("<redacted>"), "{bad:?}: {text}");
            assert!(!text.contains("tok"), "{bad:?}: {text}");
        }
    }
}
