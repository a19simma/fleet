//! The access-token-only credential frame of the login fan-out (ADR-0121).

use std::fmt;

use zeroize::Zeroizing;

use crate::shell::DERIVED_CREDENTIAL_MAX;

/// Why bytes are not a [`DerivedCredential`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DerivedCredentialError {
    /// The frame is empty.
    Empty,
    /// The frame is longer than [`DERIVED_CREDENTIAL_MAX`] bytes.
    TooLong,
}

impl fmt::Display for DerivedCredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "derived credential is empty",
            Self::TooLong => "derived credential is longer than 4096 bytes",
        })
    }
}

impl std::error::Error for DerivedCredentialError {}

/// One derived credential frame: 1 to [`DERIVED_CREDENTIAL_MAX`] bytes, wiped on drop.
///
/// Debug and Display print a fixed placeholder, never the bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct DerivedCredential(Zeroizing<Vec<u8>>);

impl DerivedCredential {
    /// Wraps one frame. A refused buffer is wiped before the error returns.
    ///
    /// # Errors
    ///
    /// Returns [`DerivedCredentialError::Empty`] for no bytes and
    /// [`DerivedCredentialError::TooLong`] for more than [`DERIVED_CREDENTIAL_MAX`] bytes.
    pub fn new(bytes: Vec<u8>) -> Result<Self, DerivedCredentialError> {
        let bytes = Zeroizing::new(bytes);
        if bytes.is_empty() {
            return Err(DerivedCredentialError::Empty);
        }
        if bytes.len() > DERIVED_CREDENTIAL_MAX {
            return Err(DerivedCredentialError::TooLong);
        }
        Ok(Self(bytes))
    }

    /// The frame bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for DerivedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DerivedCredential(..)")
    }
}

impl fmt::Display for DerivedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[derived credential]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn refuses_empty_and_oversize_frames() -> TestResult {
        assert_eq!(
            DerivedCredential::new(Vec::new()),
            Err(DerivedCredentialError::Empty)
        );
        assert_eq!(
            DerivedCredential::new(vec![b'a'; DERIVED_CREDENTIAL_MAX + 1]),
            Err(DerivedCredentialError::TooLong)
        );
        let at_cap = DerivedCredential::new(vec![b'a'; DERIVED_CREDENTIAL_MAX])?;
        assert_eq!(at_cap.as_bytes().len(), DERIVED_CREDENTIAL_MAX);
        Ok(())
    }

    #[test]
    fn debug_and_display_hide_the_bytes() -> TestResult {
        let credential = DerivedCredential::new(b"sk-ant-oat01-secret".to_vec())?;
        for text in [format!("{credential:?}"), format!("{credential}")] {
            assert!(!text.contains("secret"));
            assert!(!text.contains("sk-ant"));
        }
        Ok(())
    }
}
