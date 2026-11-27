//! The backup key pair (ADR-0131): an ECDSA P-256 certificate and private key that cert-manager
//! mounts as `tls.crt` and `tls.key`. The server encrypts every archive to the certificate with
//! CMS enveloped data (ECDH key agreement, AES-256-GCM) and decrypts with the private key.

use std::fmt;
use std::path::Path;

use openssl::cms::{CMSOptions, CmsContentInfo};
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::stack::Stack;
use openssl::symm::Cipher;
use openssl::x509::X509;

/// File name of the certificate inside the key directory.
pub const CERT_FILE: &str = "tls.crt";

/// File name of the private key inside the key directory.
pub const KEY_FILE: &str = "tls.key";

/// Why the key pair could not be loaded. The text names no path and no key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyError {
    /// A file is missing or unreadable.
    Unreadable,
    /// A file is not PEM, or holds no certificate or no private key.
    Malformed,
    /// The key is not an ECDSA P-256 key.
    NotP256,
    /// The certificate does not carry the public half of the private key.
    Mismatch,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreadable => "the backup key files cannot be read",
            Self::Malformed => "the backup key files are not a PEM certificate and private key",
            Self::NotP256 => "the backup key is not an ECDSA P-256 key",
            Self::Mismatch => "the backup certificate does not match the backup private key",
        })
    }
}

impl std::error::Error for KeyError {}

/// Why one archive could not be sealed or opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CryptoError {
    /// Encryption failed.
    Seal,
    /// The bytes are not an envelope for this key, or they were altered.
    Open,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Seal => "the archive cannot be encrypted",
            Self::Open => "the archive cannot be decrypted",
        })
    }
}

impl std::error::Error for CryptoError {}

/// The loaded key pair.
#[derive(Clone)]
pub struct BackupKey {
    cert: X509,
    key: PKey<Private>,
}

impl fmt::Debug for BackupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackupKey").finish_non_exhaustive()
    }
}

impl BackupKey {
    /// Reads `tls.crt` and `tls.key` from `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`KeyError`] for a missing file, a bad PEM, a key that is not P-256 and a
    /// certificate that does not match the key.
    pub fn load(dir: &Path) -> Result<Self, KeyError> {
        let cert = std::fs::read(dir.join(CERT_FILE)).map_err(|_| KeyError::Unreadable)?;
        let key = std::fs::read(dir.join(KEY_FILE)).map_err(|_| KeyError::Unreadable)?;
        Self::from_pem(&cert, &key)
    }

    /// Builds the pair from a PEM certificate and a PEM private key. A chain keeps its first
    /// certificate.
    ///
    /// # Errors
    ///
    /// Returns [`KeyError`] as [`Self::load`] does, except for [`KeyError::Unreadable`].
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, KeyError> {
        let cert = X509::from_pem(cert_pem).map_err(|_| KeyError::Malformed)?;
        let key = PKey::private_key_from_pem(key_pem).map_err(|_| KeyError::Malformed)?;
        let ec = key.ec_key().map_err(|_| KeyError::NotP256)?;
        if ec.group().curve_name() != Some(Nid::X9_62_PRIME256V1) {
            return Err(KeyError::NotP256);
        }
        let public = cert.public_key().map_err(|_| KeyError::Malformed)?;
        if !key.public_eq(&public) {
            return Err(KeyError::Mismatch);
        }
        Ok(Self { cert, key })
    }

    /// Encrypts `plain` to the certificate.
    ///
    /// # Errors
    ///
    /// Returns [`CryptoError::Seal`] when OpenSSL refuses.
    pub fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut recipients = Stack::new().map_err(|_| CryptoError::Seal)?;
        recipients
            .push(self.cert.clone())
            .map_err(|_| CryptoError::Seal)?;
        CmsContentInfo::encrypt(
            &recipients,
            plain,
            Cipher::aes_256_gcm(),
            CMSOptions::BINARY,
        )
        .and_then(|cms| cms.to_der())
        .map_err(|_| CryptoError::Seal)
    }

    /// Decrypts an envelope [`Self::seal`] made.
    ///
    /// # Errors
    ///
    /// Returns [`CryptoError::Open`] for bytes that are not an envelope to this key and for any
    /// alteration.
    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
        CmsContentInfo::from_der(sealed)
            .and_then(|cms| cms.decrypt(&self.key, &self.cert))
            .map_err(|_| CryptoError::Open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};

    fn pair() -> (String, String) {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = CertificateParams::new(vec!["fleet-backup".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        (cert.pem(), key.serialize_pem())
    }

    #[test]
    fn a_sealed_archive_opens_and_a_flipped_byte_does_not() {
        let (cert, key) = pair();
        let key = BackupKey::from_pem(cert.as_bytes(), key.as_bytes()).unwrap();
        let sealed = key.seal(b"login files").unwrap();
        assert_eq!(key.open(&sealed).unwrap(), b"login files");
        let mut altered = sealed;
        let last = altered.len() - 20;
        altered[last] ^= 1;
        assert_eq!(key.open(&altered), Err(CryptoError::Open));
    }

    #[test]
    fn a_certificate_of_another_key_is_refused() {
        let (cert, _) = pair();
        let (_, other) = pair();
        assert_eq!(
            BackupKey::from_pem(cert.as_bytes(), other.as_bytes()).unwrap_err(),
            KeyError::Mismatch
        );
    }
}
