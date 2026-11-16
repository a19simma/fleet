//! Resolution of the local Profile store root.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use super::StoreError;

/// Environment variable that overrides the store root; `--store` beats it.
pub const STORE_VAR: &str = "FLEET_PROFILE_STORE";

/// An absolute, lexically normalised store root outside `~/.config/fleet`.
///
/// Only [`resolve_store_root`] builds one, so every store path is absolute. Two roots are
/// equal when their canonical keys match: symlinks resolved, and case folded on a filesystem
/// that ignores case.
#[derive(Debug, Clone)]
pub struct StoreRoot {
    path: PathBuf,
    key: PathBuf,
}

impl StoreRoot {
    /// The absolute root directory as given.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl PartialEq for StoreRoot {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for StoreRoot {}

fn given(value: Option<&OsStr>) -> Option<&Path> {
    value.filter(|v| !v.is_empty()).map(Path::new)
}

fn normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Resolves symlinks in the deepest existing ancestor of `path` and appends the rest,
/// lexically normalised.
fn canonical(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(cursor) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return normalise(&out);
        }
        match (cursor.parent(), cursor.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                cursor = parent;
            }
            _ => return normalise(path),
        }
    }
}

fn flip_case(name: &OsStr) -> Option<String> {
    let text = name.to_str()?;
    let flipped: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    (flipped != text).then_some(flipped)
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    std::fs::symlink_metadata(a).is_ok() && std::fs::symlink_metadata(b).is_ok()
}

/// Probes whether the filesystem holding `path` ignores case: the deepest existing ancestor
/// with an ASCII letter in its name is looked up again under the flipped case.
fn ignores_case(path: &Path) -> bool {
    path.ancestors()
        .filter(|p| std::fs::symlink_metadata(p).is_ok())
        .find_map(|p| {
            let flipped = flip_case(p.file_name()?)?;
            Some(same_file(p, &p.with_file_name(flipped)))
        })
        .unwrap_or(false)
}

fn key(path: &Path) -> PathBuf {
    let real = canonical(path);
    if ignores_case(&real) {
        PathBuf::from(real.to_string_lossy().to_lowercase())
    } else {
        real
    }
}

/// Picks the store root once: `flag`, else `env` (`FLEET_PROFILE_STORE`), else
/// `$XDG_DATA_HOME/fleet/profiles`, else `<home>/.local/share/fleet/profiles`.
///
/// A relative flag or env value resolves against `cwd`. A relative or empty
/// `XDG_DATA_HOME` is ignored, as the XDG base directory spec requires. The caller
/// reads the environment and passes the values in.
///
/// # Errors
///
/// Returns [`StoreError::NotAbsolute`] when `home` or `cwd` is relative and
/// [`StoreError::ForbiddenRoot`] for a root inside `<home>/.config/fleet`. The check compares
/// canonical keys, so a symlink or a case variant on a case-insensitive filesystem that
/// leads into `<home>/.config/fleet` is refused too.
pub fn resolve_store_root(
    flag: Option<&Path>,
    env: Option<&OsStr>,
    xdg_data_home: Option<&OsStr>,
    home: &Path,
    cwd: &Path,
) -> Result<StoreRoot, StoreError> {
    if !home.is_absolute() || !cwd.is_absolute() {
        return Err(StoreError::NotAbsolute);
    }
    let fallback = || {
        given(xdg_data_home)
            .filter(|x| x.is_absolute())
            .map_or_else(
                || home.join(".local/share/fleet/profiles"),
                |xdg| xdg.join("fleet").join("profiles"),
            )
    };
    let chosen = flag
        .filter(|f| !f.as_os_str().is_empty())
        .or_else(|| given(env))
        .map_or_else(fallback, |path| cwd.join(path));
    let path = normalise(&chosen);
    let root_key = key(&path);
    if path.starts_with(normalise(&home.join(".config/fleet")))
        || root_key.starts_with(key(&home.join(".config/fleet")))
    {
        return Err(StoreError::ForbiddenRoot);
    }
    Ok(StoreRoot {
        path,
        key: root_key,
    })
}
