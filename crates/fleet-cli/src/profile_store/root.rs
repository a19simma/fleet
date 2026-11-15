//! Resolution of the local Profile store root.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use super::StoreError;

/// Environment variable that overrides the store root; `--store` beats it.
pub const STORE_VAR: &str = "FLEET_PROFILE_STORE";

/// An absolute, lexically normalised store root outside `~/.config/fleet`.
///
/// Only [`resolve_store_root`] builds one, so every store path is absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreRoot(PathBuf);

impl StoreRoot {
    /// The absolute root directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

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
/// [`StoreError::ForbiddenRoot`] for a root inside `<home>/.config/fleet`.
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
    let root = normalise(&chosen);
    if root.starts_with(normalise(&home.join(".config/fleet"))) {
        return Err(StoreError::ForbiddenRoot);
    }
    Ok(StoreRoot(root))
}
