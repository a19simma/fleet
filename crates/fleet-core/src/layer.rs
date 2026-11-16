//! Instruction layers and their composition (ADR-0080).
//!
//! A layer acts on the instruction files only: `CLAUDE.md`, and `AGENTS.md` for other runners.
//! The composed text is the Platform layer, then the Profile text, then the Box layer. `CLAUDE.md`
//! then gets one import line per context file; `AGENTS.md` gets each context text inlined.

use std::fmt;

use sha2::{Digest, Sha256};

use crate::profile::PlatformLayer;
use crate::profile::projection::import_line;
use crate::validate::MAX_FILE_BYTES;

/// The byte cap on one Platform or Box layer text.
pub const MAX_LAYER_TEXT_BYTES: usize = 65_536;

/// The byte cap on the composed instructions, equal to [`MAX_FILE_BYTES`].
pub const MAX_INSTRUCTION_BYTES: usize = MAX_FILE_BYTES;

/// Failure from building a layer or composing instructions. Messages never echo input text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerError {
    /// A layer text is longer than [`MAX_LAYER_TEXT_BYTES`].
    LayerTooLarge,
    /// The composed instructions are longer than [`MAX_INSTRUCTION_BYTES`].
    ComposedTooLarge,
}

impl fmt::Display for LayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::LayerTooLarge => "layer text exceeds the layer size cap",
            Self::ComposedTooLarge => "composed instructions exceed the instruction size cap",
        })
    }
}

impl std::error::Error for LayerError {}

/// The sha256 of one layer version's UTF-8 text bytes alone, with no domain prefix and no
/// trailing NUL; displays as 64 lowercase hex characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LayerHash([u8; 32]);

impl LayerHash {
    /// The raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn of_text(text: &str) -> Self {
        Self(Sha256::digest(text.as_bytes()).into())
    }
}

impl fmt::Display for LayerHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

fn check_len(text: &str) -> Result<(), LayerError> {
    if text.len() > MAX_LAYER_TEXT_BYTES {
        Err(LayerError::LayerTooLarge)
    } else {
        Ok(())
    }
}

/// The text of the one global Platform layer. It has no mode: it is always the base.
///
/// Named apart from [`PlatformLayer`], the per-Profile on or off toggle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformLayerText {
    text: String,
}

impl PlatformLayerText {
    /// Wraps a Platform layer text.
    ///
    /// # Errors
    ///
    /// Returns [`LayerError::LayerTooLarge`] when `text` exceeds [`MAX_LAYER_TEXT_BYTES`].
    pub fn new(text: String) -> Result<Self, LayerError> {
        check_len(&text)?;
        Ok(Self { text })
    }

    /// The layer text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The sha256 of the UTF-8 text.
    pub fn hash(&self) -> LayerHash {
        LayerHash::of_text(&self.text)
    }
}

/// How a Box layer acts on the Profile text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxLayerMode {
    /// The Box layer text follows the Profile text.
    Append,
    /// The Box layer text takes the place of the Profile text; the Platform layer stays.
    Replace,
}

impl BoxLayerMode {
    /// The lowercase wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Replace => "replace",
        }
    }
}

/// The text and mode of one Box layer version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxLayer {
    mode: BoxLayerMode,
    text: String,
}

impl BoxLayer {
    /// Wraps a Box layer text and its mode.
    ///
    /// # Errors
    ///
    /// Returns [`LayerError::LayerTooLarge`] when `text` exceeds [`MAX_LAYER_TEXT_BYTES`].
    pub fn new(mode: BoxLayerMode, text: String) -> Result<Self, LayerError> {
        check_len(&text)?;
        Ok(Self { mode, text })
    }

    /// The layer mode.
    pub const fn mode(&self) -> BoxLayerMode {
        self.mode
    }

    /// The layer text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The sha256 of the UTF-8 text; the mode is not hashed.
    pub fn hash(&self) -> LayerHash {
        LayerHash::of_text(&self.text)
    }
}

/// The Composed instructions of a Job: one text written as `CLAUDE.md` and `AGENTS.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Composed {
    /// The `CLAUDE.md` text.
    pub claude_md: String,
    /// The `AGENTS.md` text for runners other than claude: the layers, then each context text
    /// inlined, with no import line.
    pub agents_md: String,
}

fn push_segment(out: &mut String, segment: &str) {
    if segment.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(segment);
}

/// Composes the instruction text in the order Platform, Profile, Box, then the context.
///
/// `platform` is skipped when `platform_toggle` is [`PlatformLayer::Off`]. A Box layer in
/// [`BoxLayerMode::Replace`] takes the place of `profile_md` only. Each `context` entry is a
/// context file path and its text. `claude_md` gets one [`import_line`] under `ctx_dir` per
/// entry after every layer; `agents_md` gets each text inlined at the same place and holds no
/// import line. A newline separates segments that do not end in one; a text with no context
/// keeps its last byte as given.
///
/// # Errors
///
/// Returns [`LayerError::ComposedTooLarge`] when `claude_md` exceeds [`MAX_INSTRUCTION_BYTES`].
/// `agents_md` is not capped here; the apply plan caps it only for a layout that writes
/// `AGENTS.md`.
pub fn compose(
    platform: Option<&PlatformLayerText>,
    platform_toggle: PlatformLayer,
    profile_md: &str,
    box_layer: Option<&BoxLayer>,
    ctx_dir: &str,
    context: &[(&str, &str)],
) -> Result<Composed, LayerError> {
    let mut out = String::new();
    if platform_toggle.is_on()
        && let Some(platform) = platform
    {
        push_segment(&mut out, platform.text());
    }
    match box_layer {
        Some(layer) if layer.mode() == BoxLayerMode::Replace => {}
        _ => push_segment(&mut out, profile_md),
    }
    if let Some(layer) = box_layer {
        push_segment(&mut out, layer.text());
    }
    let mut agents_md = out.clone();
    for (_, text) in context {
        push_segment(&mut agents_md, text);
    }
    if !context.is_empty() && !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    for (path, _) in context {
        out.push_str(&import_line(ctx_dir, path));
    }
    if out.len() > MAX_INSTRUCTION_BYTES {
        return Err(LayerError::ComposedTooLarge);
    }
    Ok(Composed {
        agents_md,
        claude_md: out,
    })
}
