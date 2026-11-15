//! The file system seam of the apply engine.

use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

/// What a path names, without following a final symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// Nothing.
    Absent,
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link.
    Symlink,
    /// A device, socket or fifo.
    Other,
}

/// Every file system call the apply engine makes.
///
/// A test double wraps [`RealFs`] and fails a chosen call to model a crash.
pub trait Fs {
    /// What `path` names, without following a final symlink.
    ///
    /// # Errors
    ///
    /// Returns the error of `symlink_metadata` other than not-found.
    fn entry(&self, path: &Path) -> std::io::Result<Entry>;

    /// The names in directory `path`, at most `cap + 1` of them.
    ///
    /// # Errors
    ///
    /// Returns the error of `read_dir`; a name that is not UTF-8 is `InvalidData`.
    fn list(&self, path: &Path, cap: usize) -> std::io::Result<Vec<String>>;

    /// At most `cap + 1` bytes of the file at `path`, following symlinks.
    ///
    /// # Errors
    ///
    /// Returns the error of open or read.
    fn read(&self, path: &Path, cap: usize) -> std::io::Result<Vec<u8>>;

    /// The canonical absolute form of `path`.
    ///
    /// # Errors
    ///
    /// Returns the error of `canonicalize`.
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf>;

    /// Creates `path` and its missing parents.
    ///
    /// # Errors
    ///
    /// Returns the error of `create_dir_all`.
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()>;

    /// Creates or truncates `path`, writes `bytes` and syncs the file.
    ///
    /// # Errors
    ///
    /// Returns the error of open, write or sync.
    fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()>;

    /// Gives `to` the permission bits of `from`.
    ///
    /// # Errors
    ///
    /// Returns the error of reading or setting the permissions.
    fn copy_mode(&self, from: &Path, to: &Path) -> std::io::Result<()>;

    /// Renames `from` to `to`, replacing a file at `to`.
    ///
    /// # Errors
    ///
    /// Returns the error of `rename`.
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()>;

    /// Removes the file at `path`.
    ///
    /// # Errors
    ///
    /// Returns the error of `remove_file`.
    fn remove_file(&self, path: &Path) -> std::io::Result<()>;

    /// Removes the directory at `path` and everything in it.
    ///
    /// # Errors
    ///
    /// Returns the error of `remove_dir_all`.
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()>;

    /// Syncs directory `path` so renames in it are durable.
    ///
    /// # Errors
    ///
    /// Returns the error of open or sync.
    fn sync_dir(&self, path: &Path) -> std::io::Result<()>;
}

/// The real file system.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealFs;

impl Fs for RealFs {
    fn entry(&self, path: &Path) -> std::io::Result<Entry> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                let kind = meta.file_type();
                Ok(if kind.is_symlink() {
                    Entry::Symlink
                } else if kind.is_dir() {
                    Entry::Dir
                } else if kind.is_file() {
                    Entry::File
                } else {
                    Entry::Other
                })
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Entry::Absent),
            Err(e) => Err(e),
        }
    }

    fn list(&self, path: &Path, cap: usize) -> std::io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let name = entry?.file_name().into_string().map_err(|_| {
                std::io::Error::new(ErrorKind::InvalidData, "a file name is not UTF-8")
            })?;
            names.push(name);
            if names.len() > cap {
                break;
            }
        }
        Ok(names)
    }

    fn read(&self, path: &Path, cap: usize) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1))
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }

    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    }

    fn copy_mode(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        std::fs::remove_dir_all(path)
    }

    #[cfg(unix)]
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        std::fs::File::open(path)?.sync_all()
    }

    #[cfg(not(unix))]
    fn sync_dir(&self, _path: &Path) -> std::io::Result<()> {
        Ok(())
    }
}
