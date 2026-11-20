//! The saved box token of a managed box (ADR-0089).
//!
//! A fleetd restart inside a live pod would otherwise enrol with no box token, which the server
//! refuses for a `ready` box. [`TokenStore`] keeps the token and its expiry in one small file so
//! the next boot presents it as the current token.
//!
//! The file lives under `/run/fleetd` ([`DEFAULT_PATH`]): `RuntimeDirectory=fleetd` makes that a
//! `0700` directory owned by the `fleetd` user on a tmpfs, so the token is never written to a
//! disk-backed layer and dies with the pod, and `RuntimeDirectoryPreserve=yes` keeps it across a
//! service restart. The file is `0600`. A file with wider permissions, a bad format or a past
//! expiry is ignored and removed. No token reaches a log line, an error or `Debug`.

use std::fmt;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use fleet_core::box_token::is_token;
use zeroize::Zeroizing;

/// Where a managed box saves its token.
pub const DEFAULT_PATH: &str = "/run/fleetd/box-token";

const MAX_BYTES: usize = 512;

/// The saved token file.
#[derive(Clone)]
pub struct TokenStore {
    path: PathBuf,
}

impl fmt::Debug for TokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenStore").finish_non_exhaustive()
    }
}

impl TokenStore {
    /// A store at `path`. The parent directory must exist.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The saved token when the file is private, well formed and expires after `now_unix`.
    /// Any other file is removed and gives `None`.
    pub fn load(&self, now_unix: i64) -> Option<Zeroizing<String>> {
        let file = std::fs::File::open(&self.path).ok()?;
        let private = file
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode().trailing_zeros() >= 6);
        let mut raw = Zeroizing::new(Vec::new());
        let read = file
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .is_ok();
        let parsed = (private && read && raw.len() <= MAX_BYTES)
            .then(|| parse(&raw))
            .flatten()
            .filter(|(expires, _)| *expires > now_unix);
        if parsed.is_none() {
            self.remove();
        }
        parsed.map(|(_, token)| token)
    }

    /// Writes `token` and its expiry, replacing the file atomically with mode `0600`.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be written. The error holds no token.
    pub fn save(&self, token: &str, expires_unix: i64) -> std::io::Result<()> {
        let tmp = self.path.with_extension("tmp");
        let body = Zeroizing::new(format!("{expires_unix}\n{token}\n"));
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut file| file.write_all(body.as_bytes()))
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// Removes the file. A missing file is fine.
    pub fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn parse(raw: &[u8]) -> Option<(i64, Zeroizing<String>)> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut lines = text.lines();
    let expires = lines.next()?.parse::<i64>().ok()?;
    let token = lines.next()?;
    (lines.next().is_none() && is_token(token)).then(|| (expires, Zeroizing::new(token.to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tok() -> String {
        format!("fbx_{:064x}", 7)
    }

    #[test]
    fn a_saved_token_loads_until_it_expires() {
        let dir = tempfile::tempdir().expect("dir");
        let store = TokenStore::new(dir.path().join("t"));
        store.save(&tok(), 1_000).expect("save");
        assert_eq!(store.load(999).expect("load").as_str(), tok());
        assert!(store.load(1_000).is_none());
        assert!(!dir.path().join("t").exists());
    }

    #[test]
    fn a_wide_or_malformed_file_is_dropped() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("t");
        let store = TokenStore::new(&path);
        store.save(&tok(), 1_000).expect("save");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(store.load(1).is_none());
        assert!(!path.exists());
        for bad in [
            "",
            "x\nfbx_\n",
            "5\nnot a token\n",
            "5\n",
            "5\nTOK\nextra\n",
        ] {
            std::fs::write(&path, bad).expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
            assert!(store.load(1).is_none(), "{bad:?}");
            assert!(!path.exists());
        }
    }

    #[test]
    fn the_file_is_private_and_debug_hides_the_path() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("t");
        let store = TokenStore::new(&path);
        store.save(&tok(), 1_000).expect("save");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!format!("{store:?}").contains("t\""));
    }
}
