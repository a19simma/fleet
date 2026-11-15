//! Guard for paths and skill names a Profile writes on the local disk.
//!
//! [`LocalPath::new`] and [`SkillName::new`] run the [`Profile::validate`] path rules and add
//! the rules a local write needs on every OS: the ADR-0063 reject set, Windows device names,
//! trailing dots and spaces, and the `:` stream separator. [`check_collisions`] refuses two
//! paths that one file system could store as one file, by case or by Unicode normalization.

use std::collections::{HashMap, HashSet};
use std::fmt;

use unicode_normalization::UnicodeNormalization;

use crate::profile::{ContextFile, Profile, Skill};
use crate::text::is_hostile_allowing_joiners;
use crate::validate::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES, ProfileInvalid};

const DEVICE_NAMES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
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
    /// The path holds a character from the ADR-0063 reject set.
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
        if path.chars().any(is_hostile_allowing_joiners) {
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

/// Refuses a set of paths in which two would land on one file.
///
/// Paths collide when they are equal, equal after NFC, or equal after case folding and NFC.
///
/// # Errors
///
/// Returns [`LocalPathRefusal::Duplicate`], [`LocalPathRefusal::NormalizationCollision`] or
/// [`LocalPathRefusal::CaseCollision`] for the first colliding pair.
pub fn check_collisions(paths: &[LocalPath]) -> Result<(), LocalPathRefusal> {
    let mut composed: HashMap<String, &str> = HashMap::with_capacity(paths.len());
    let mut folded: HashSet<String> = HashSet::with_capacity(paths.len());
    for path in paths {
        let raw = path.as_str();
        let nfc: String = raw.nfc().collect();
        if let Some(seen) = composed.get(&nfc) {
            return Err(if *seen == raw {
                LocalPathRefusal::Duplicate
            } else {
                LocalPathRefusal::NormalizationCollision
            });
        }
        if !folded.insert(fold(raw)) {
            return Err(LocalPathRefusal::CaseCollision);
        }
        composed.insert(nfc, raw);
    }
    Ok(())
}

fn fold(text: &str) -> String {
    let decomposed: String = text.nfd().collect();
    decomposed
        .to_lowercase()
        .to_uppercase()
        .to_lowercase()
        .nfc()
        .collect()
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
