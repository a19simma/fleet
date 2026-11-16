//! Guard for paths and skill names a Profile writes on the local disk.
//!
//! [`LocalPath::new`] and [`SkillName::new`] run the [`Profile::validate`] path rules and add
//! the rules a local write needs on every OS: the ADR-0063 reject set, Windows device names,
//! trailing dots and spaces, and the `:` stream separator. [`LocalPath::key`] gives the
//! [`PathKey`] a case-insensitive, normalizing file system stores a path under, and
//! [`check_collisions`] refuses two paths whose keys are equal or where one key is a
//! directory of the other.

use std::fmt;

use icu_casemap::CaseMapper;
use unicode_normalization::UnicodeNormalization;

use crate::profile::{ContextFile, Profile, Skill};
use crate::text::is_hostile_allowing_joiners;
use crate::validate::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES, ProfileInvalid};

const DEVICE_NAMES: [&str; 7] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$"];
const PATH_EXTRA_HOSTILE: [char; 2] = ['\u{200E}', '\u{200F}'];
const PORT_NAMES: [&str; 2] = ["COM", "LPT"];
const PORT_DIGITS: [char; 13] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '\u{b9}', '\u{b2}', '\u{b3}',
];

/// Why a path, skill name or path set was refused.
///
/// Each variant has one fixed message. No message echoes the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LocalPathRefusal {
    /// The path is empty.
    Empty,
    /// The path is longer than [`MAX_PATH_BYTES`] bytes.
    TooLong,
    /// A component is longer than [`MAX_COMPONENT_BYTES`] bytes.
    ComponentTooLong,
    /// The path holds a character from the ADR-0063 reject set, or U+200E or U+200F.
    Hostile,
    /// The path is absolute, a drive path or a UNC path.
    Absolute,
    /// The path uses `\` as a separator.
    Backslash,
    /// The path has an empty component or a trailing `/`.
    EmptyComponent,
    /// A component is `.`.
    DotComponent,
    /// A component is `..`.
    Traversal,
    /// A component starts with `.`.
    LeadingDot,
    /// A component ends with `.` or a space.
    TrailingDotOrSpace,
    /// A component holds `:`, the NTFS stream separator.
    StreamSeparator,
    /// A component is a Windows device name.
    WindowsReserved,
    /// The path or skill name references a credential location.
    Credential,
    /// The path breaks another rule of [`Profile::validate`].
    CorePath,
    /// The skill name is not one component of `[A-Za-z0-9_-]` within the length cap.
    SkillName,
    /// Two paths are equal.
    Duplicate,
    /// Two paths differ only in Unicode normalization.
    NormalizationCollision,
    /// Two paths differ only in case.
    CaseCollision,
    /// One path is a file and another path stores below it as a directory.
    FileDirCollision,
}

impl LocalPathRefusal {
    /// The fixed message for this refusal.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Empty => "a profile path is empty",
            Self::TooLong => "a profile path is too long",
            Self::ComponentTooLong => "a profile path component is too long",
            Self::Hostile => "a profile path holds a disallowed character",
            Self::Absolute => "a profile path is absolute",
            Self::Backslash => "a profile path uses a backslash",
            Self::EmptyComponent => "a profile path has an empty component",
            Self::DotComponent => "a profile path has a dot component",
            Self::Traversal => "a profile path leaves its directory",
            Self::LeadingDot => "a profile path component starts with a dot",
            Self::TrailingDotOrSpace => "a profile path component ends with a dot or space",
            Self::StreamSeparator => "a profile path holds a colon",
            Self::WindowsReserved => "a profile path or skill name is a reserved device name",
            Self::Credential => "a profile path or skill name references a credential location",
            Self::CorePath => "a profile path breaks the profile path rules",
            Self::SkillName => "a profile skill name is not allowed",
            Self::Duplicate => "a profile path is repeated",
            Self::NormalizationCollision => {
                "two profile paths differ only in unicode normalization"
            }
            Self::CaseCollision => "two profile paths differ only in case",
            Self::FileDirCollision => "a profile path is both a file and a directory",
        }
    }
}

impl fmt::Display for LocalPathRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for LocalPathRefusal {}

/// A relative path that is safe to write below a target directory on every OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPath(String);

impl LocalPath {
    /// Checks `path` and wraps it.
    ///
    /// # Errors
    ///
    /// Returns the first [`LocalPathRefusal`] the path triggers.
    pub fn new(path: &str) -> Result<Self, LocalPathRefusal> {
        if path.is_empty() {
            return Err(LocalPathRefusal::Empty);
        }
        if path.len() > MAX_PATH_BYTES {
            return Err(LocalPathRefusal::TooLong);
        }
        if path
            .chars()
            .any(|c| is_hostile_allowing_joiners(c) || PATH_EXTRA_HOSTILE.contains(&c))
        {
            return Err(LocalPathRefusal::Hostile);
        }
        if is_absolute(path) {
            return Err(LocalPathRefusal::Absolute);
        }
        if path.contains('\\') {
            return Err(LocalPathRefusal::Backslash);
        }
        for component in path.split('/') {
            check_component(component)?;
        }
        let profile = Profile {
            context_files: vec![ContextFile {
                path: path.to_owned(),
                text: String::new(),
            }],
            ..Profile::default()
        };
        match profile.validate() {
            Ok(()) => Ok(Self(path.to_owned())),
            Err(ProfileInvalid::CredentialPath) => Err(LocalPathRefusal::Credential),
            Err(_) => Err(LocalPathRefusal::CorePath),
        }
    }

    /// The checked path.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The key a case-insensitive, normalizing file system stores this path under.
    ///
    /// Each component is decomposed, case folded with the full Unicode fold (`C` and `F`
    /// rows of `CaseFolding.txt`) and composed to NFC.
    #[must_use]
    pub fn key(&self) -> PathKey {
        PathKey::of_unchecked(&self.0)
    }
}

/// The folded NFC components of a [`LocalPath`].
///
/// Two paths name one file when their keys are equal. A path lies inside a directory when its
/// key starts with the directory's key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathKey(Vec<String>);

impl PathKey {
    /// Keys the `/`-separated components of `path` without checking them.
    ///
    /// The fold is the one [`LocalPath::key`] uses. A key built here only answers whether two
    /// strings name one file or one directory; it never makes a path safe to write.
    #[must_use]
    pub fn of_unchecked(path: &str) -> Self {
        let mapper = CaseMapper::new();
        Self(
            path.split('/')
                .map(|component| {
                    let decomposed: String = component.nfd().collect();
                    mapper.fold_string(&decomposed).nfc().collect()
                })
                .collect(),
        )
    }

    /// Whether `other` equals this key or is a directory above it.
    #[must_use]
    pub fn starts_with(&self, other: &Self) -> bool {
        self.0.starts_with(&other.0)
    }
}

/// A skill name that is safe as one directory name on every OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillName(String);

impl SkillName {
    /// Checks `name` and wraps it.
    ///
    /// # Errors
    ///
    /// Returns [`LocalPathRefusal::SkillName`], [`LocalPathRefusal::Credential`] or
    /// [`LocalPathRefusal::WindowsReserved`].
    pub fn new(name: &str) -> Result<Self, LocalPathRefusal> {
        let profile = Profile {
            skills: vec![Skill {
                name: name.to_owned(),
                files: Vec::new(),
            }],
            ..Profile::default()
        };
        match profile.validate() {
            Ok(()) => {}
            Err(ProfileInvalid::CredentialPath) => return Err(LocalPathRefusal::Credential),
            Err(_) => return Err(LocalPathRefusal::SkillName),
        }
        if is_reserved(name) {
            return Err(LocalPathRefusal::WindowsReserved);
        }
        Ok(Self(name.to_owned()))
    }

    /// The checked name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Refuses a set of paths in which two would land on one file or a file on a directory.
///
/// The keys are sorted, so a key and every key it prefixes sit next to each other, and each
/// neighbour pair is checked at every depth.
///
/// # Errors
///
/// Returns [`LocalPathRefusal::Duplicate`], [`LocalPathRefusal::NormalizationCollision`] or
/// [`LocalPathRefusal::CaseCollision`] for two equal keys, and
/// [`LocalPathRefusal::FileDirCollision`] when one key is a directory of another.
pub fn check_collisions(paths: &[LocalPath]) -> Result<(), LocalPathRefusal> {
    let mut keyed: Vec<(PathKey, &str)> = paths
        .iter()
        .map(|path| (path.key(), path.as_str()))
        .collect();
    keyed.sort_unstable();
    for pair in keyed.windows(2) {
        let [(key_a, raw_a), (key_b, raw_b)] = pair else {
            continue;
        };
        if key_a == key_b {
            return Err(if raw_a == raw_b {
                LocalPathRefusal::Duplicate
            } else if raw_a.nfc().eq(raw_b.nfc()) {
                LocalPathRefusal::NormalizationCollision
            } else {
                LocalPathRefusal::CaseCollision
            });
        }
        if key_b.starts_with(key_a) {
            return Err(LocalPathRefusal::FileDirCollision);
        }
    }
    Ok(())
}

fn is_absolute(path: &str) -> bool {
    path.starts_with(['/', '\\'])
        || matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic())
}

fn check_component(component: &str) -> Result<(), LocalPathRefusal> {
    match component {
        "" => return Err(LocalPathRefusal::EmptyComponent),
        "." => return Err(LocalPathRefusal::DotComponent),
        ".." => return Err(LocalPathRefusal::Traversal),
        _ => {}
    }
    if component.starts_with('.') {
        return Err(LocalPathRefusal::LeadingDot);
    }
    if component.len() > MAX_COMPONENT_BYTES {
        return Err(LocalPathRefusal::ComponentTooLong);
    }
    if component.contains(':') {
        return Err(LocalPathRefusal::StreamSeparator);
    }
    if component.ends_with(['.', ' ']) {
        return Err(LocalPathRefusal::TrailingDotOrSpace);
    }
    if is_reserved(component) {
        return Err(LocalPathRefusal::WindowsReserved);
    }
    Ok(())
}

fn is_reserved(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ');
    if DEVICE_NAMES
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
    {
        return true;
    }
    let Some((base, digit)) = stem.split_at_checked(3) else {
        return false;
    };
    let mut rest = digit.chars();
    PORT_NAMES
        .iter()
        .any(|name| base.eq_ignore_ascii_case(name))
        && rest.next().is_some_and(|c| PORT_DIGITS.contains(&c))
        && rest.next().is_none()
}
