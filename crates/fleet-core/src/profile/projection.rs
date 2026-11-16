//! Projection between a Claude Code config directory and a Profile (ADR-0076, ADR-0079).
//!
//! [`capture`] reads a [`TargetSnapshot`] into a Profile and a report of dropped items.
//! [`apply_plan`] turns a Profile into owned file writes and one keyed `settings.json` merge.
//! Both work on paths and bytes only; the caller reads and writes the file system.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use yaml_rust2::parser::{Event, Parser};

use crate::catalog::{CatalogItem, CatalogKind, RunnerKind};
use crate::layer::{Composed, MAX_INSTRUCTION_BYTES};
use crate::profile::local_path::{
    LocalPath, LocalPathRefusal, PathKey, SkillName, check_collisions,
};
use crate::profile::{Attribution, ContextFile, Profile, Settings, Skill, Subagent, SubagentError};
use crate::redact::Redactor;
use crate::text::{Cap, sanitise_text};
use crate::validate::{MAX_PATH_BYTES, ProfileInvalid};

/// The instruction file at the Target root.
pub const CLAUDE_MD: &str = "CLAUDE.md";
/// The directory that holds context files on the User Target.
pub const USER_CTX_DIR: &str = "fleet-ctx";
/// The former name of [`USER_CTX_DIR`], kept for callers outside this crate.
pub const CTX_DIR: &str = USER_CTX_DIR;
/// The directory that holds context files in a Job bundle.
pub const JOB_CTX_DIR: &str = ".claude/ctx";
/// The instruction file for runners other than claude, written in a Job bundle.
pub const AGENTS_MD: &str = "AGENTS.md";
/// The directory that holds skill directories.
pub const SKILLS_DIR: &str = "skills";
/// The directory that holds subagent files.
pub const AGENTS_DIR: &str = "agents";
/// The line that opens the managed block in `CLAUDE.md`.
pub const BLOCK_BEGIN: &str = "<!-- fleet-profile:begin -->";
/// The line that closes the managed block in `CLAUDE.md`.
pub const BLOCK_END: &str = "<!-- fleet-profile:end -->";

const AGENT_SUFFIX: &str = ".md";
const SKILL_FILE: &str = "SKILL.md";

/// The Target an apply plan is built for (ADR-0079).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TargetKind {
    /// The Claude Code user config directory, applied by `fleet profile use`.
    User,
    /// A fresh per-Job bundle root on a box, written by fleetd.
    ///
    /// Context files land under [`JOB_CTX_DIR`], `CLAUDE.md` is the Composed text as given, and
    /// [`AGENTS_MD`] is written for every runner other than [`RunnerKind::Claude`]. No
    /// `settings.json` is planned: [`Plan::permissions`] carries the intent and fleetd applies
    /// the Floor.
    JobBundle {
        /// The agent runner of the Job.
        runner: RunnerKind,
    },
}

/// The files and settings of a Target, read by the caller.
///
/// `files` maps a `/`-separated path relative to the Target root to its bytes. Only paths the
/// Projection owns are read: `CLAUDE.md`, `skills/`, `agents/` and `fleet-ctx/`. `settings`
/// is the parsed `settings.json`, absent when the file is absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetSnapshot {
    /// Target-relative path to file bytes.
    pub files: BTreeMap<String, Vec<u8>>,
    /// The parsed `settings.json`.
    pub settings: Option<Value>,
}

/// Whether `allow` rules and `@` imports outside the Target apply (ADR-0077).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// `--trust` was given.
    Trusted,
    /// `--trust` was not given: `deny` applies, `allow` is withheld.
    Untrusted,
}

/// Why capture dropped an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DropReason {
    /// The `hooks` settings key.
    Hooks,
    /// The `mcpServers` settings key.
    McpServers,
    /// The `env` settings key.
    Env,
    /// The `apiKeyHelper` settings key.
    ApiKeyHelper,
    /// A settings or permissions key outside the allowlist.
    UnknownKey,
    /// An allowlisted settings value has the wrong JSON type.
    SettingsShape,
    /// A context or skill file path is refused by the path guard.
    Path(LocalPathRefusal),
    /// A skill directory name is refused by the path guard.
    SkillName(LocalPathRefusal),
    /// A file sits directly in `skills/` outside a skill directory.
    NotInSkill,
    /// A subagent name breaks the catalog name rule `[a-z0-9_-]`.
    SubagentName,
    /// A subagent body is empty or too large.
    SubagentBody,
    /// A file in `agents/` is not `agents/<name>.md`.
    NotSubagentFile,
    /// A file is not UTF-8 text.
    Binary,
}

impl DropReason {
    /// The fixed message for this reason.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Hooks => "hooks are never captured",
            Self::McpServers => "MCP servers are never captured",
            Self::Env => "env is never captured",
            Self::ApiKeyHelper => "the API key helper is never captured",
            Self::UnknownKey => "the settings key is not part of a profile",
            Self::SettingsShape => "the settings value has the wrong type",
            Self::Path(refusal) | Self::SkillName(refusal) => refusal.message(),
            Self::NotInSkill => "the file is not inside a skill directory",
            Self::SubagentName => "the subagent name is not allowed",
            Self::SubagentBody => "the subagent file is empty or too large",
            Self::NotSubagentFile => "the file is not a subagent file",
            Self::Binary => "the file is not UTF-8 text",
        }
    }
}

/// One item capture left out, with a sanitised name and the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    /// The path or settings key, sanitised to one line of at most [`MAX_PATH_BYTES`] bytes.
    pub item: String,
    /// Why it was dropped.
    pub reason: DropReason,
}

/// A captured Profile and the items left out of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    /// The Profile, validated.
    pub profile: Profile,
    /// The dropped items, in Target order with settings keys last.
    pub dropped: Vec<Dropped>,
}

/// Why capture was refused. Messages never echo Target content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CaptureError {
    /// `settings.json` is not a JSON object.
    SettingsShape,
    /// `CLAUDE.md` holds a marker line outside one well-formed managed block.
    ManagedBlock,
    /// Two captured paths would land on one file.
    Path(LocalPathRefusal),
    /// The captured Profile fails [`Profile::validate`].
    Invalid(ProfileInvalid),
    /// Capture reads only [`TargetKind::User`].
    KindMismatch,
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SettingsShape => f.write_str("settings.json is not a JSON object"),
            Self::ManagedBlock => f.write_str("CLAUDE.md holds a malformed managed block"),
            Self::Path(refusal) => write!(f, "capture refused: {refusal}"),
            Self::Invalid(err) => write!(f, "capture refused: {err}"),
            Self::KindMismatch => f.write_str("capture refused: the target kind is not captured"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Why an apply plan was refused. Messages never echo Profile or Target content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlanError {
    /// A Profile-supplied path, name or composed path is refused by the path guard.
    Path(LocalPathRefusal),
    /// The Profile `claude_md` or the Composed text holds a managed-block marker line.
    MarkerInText,
    /// The Target `CLAUDE.md` holds a malformed managed block.
    ManagedBlock,
    /// The Profile `claude_md` imports a file outside the Target without [`Trust::Trusted`].
    ImportNeedsTrust,
    /// `settings.json` or its `permissions` lists have the wrong JSON type.
    SettingsShape,
    /// The input does not fit the Target kind: legacy items for [`TargetKind::User`], or no
    /// Composed text or a non-empty manifest for [`TargetKind::JobBundle`].
    KindMismatch,
    /// The Composed `agents_md` text exceeds [`MAX_INSTRUCTION_BYTES`] for a layout that writes
    /// `AGENTS.md`.
    ComposedTooLarge,
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(refusal) => write!(f, "apply refused: {refusal}"),
            Self::MarkerInText => f.write_str("apply refused: profile text holds a marker line"),
            Self::ManagedBlock => f.write_str("apply refused: CLAUDE.md holds a malformed block"),
            Self::ImportNeedsTrust => {
                f.write_str("apply refused: an import outside the target needs --trust")
            }
            Self::SettingsShape => f.write_str("apply refused: settings.json has the wrong shape"),
            Self::KindMismatch => f.write_str("apply refused: the input does not fit the target"),
            Self::ComposedTooLarge => {
                f.write_str("apply refused: AGENTS.md exceeds the instruction size cap")
            }
        }
    }
}

impl std::error::Error for PlanError {}

/// How a Target owns `CLAUDE.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeMdOwnership {
    /// The whole file is owned.
    Whole,
    /// Only the managed block is owned.
    Block,
}

/// The line ending of a `CLAUDE.md`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Newline {
    /// `\n`.
    #[default]
    Lf,
    /// `\r\n`.
    CrLf,
}

impl Newline {
    /// The line ending as text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
        }
    }

    fn of(line: &str) -> Option<Self> {
        let head = line.strip_suffix('\n')?;
        Some(if head.ends_with('\r') {
            Self::CrLf
        } else {
            Self::Lf
        })
    }
}

/// `CLAUDE.md` holds a marker line outside one well-formed managed block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MalformedBlock;

impl fmt::Display for MalformedBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CLAUDE.md holds a malformed managed block")
    }
}

impl std::error::Error for MalformedBlock {}

/// A `CLAUDE.md` split into the user text before the managed block, the block body and the
/// user text after it (ADR-0076).
///
/// A marker line is a line that equals [`BLOCK_BEGIN`] or [`BLOCK_END`] after trimming.
/// [`ClaudeMd::render`] of [`ClaudeMd::parse`] gives back the input byte for byte when the
/// text has no block, or one block whose marker lines are exactly [`BLOCK_BEGIN`] and
/// [`BLOCK_END`] and both end in the line ending of [`ClaudeMd::newline`]. Other marker lines
/// are rewritten to that form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeMd {
    /// The text before the opening marker line, or the whole text when there is no block.
    pub before: String,
    /// The text between the marker lines; `None` when there is no block.
    pub block: Option<String>,
    /// The text after the closing marker line.
    pub after: String,
    /// The line ending of the marker lines: that of the opening marker line, else of the first
    /// line, else [`Newline::Lf`].
    pub newline: Newline,
}

impl ClaudeMd {
    /// Splits `text` around its managed block.
    ///
    /// # Errors
    ///
    /// Returns [`MalformedBlock`] when a marker line sits outside one opening line followed by
    /// one closing line.
    pub fn parse(text: &str) -> Result<Self, MalformedBlock> {
        let mut offset = 0;
        let mut begin: Option<(usize, usize, Option<Newline>)> = None;
        let mut end: Option<(usize, usize)> = None;
        for line in text.split_inclusive('\n') {
            let start = offset;
            offset += line.len();
            if !is_marker(line) {
                continue;
            }
            match (line.trim() == BLOCK_BEGIN, begin, end) {
                (true, None, None) => begin = Some((start, offset, Newline::of(line))),
                (false, Some(_), None) => end = Some((start, offset)),
                _ => return Err(MalformedBlock),
            }
        }
        let first_line = text.split_inclusive('\n').next().and_then(Newline::of);
        match (begin, end) {
            (None, None) => Ok(Self {
                before: text.to_owned(),
                block: None,
                after: String::new(),
                newline: first_line.unwrap_or_default(),
            }),
            (Some((open, body, newline)), Some((close, rest))) => Ok(Self {
                before: text.get(..open).ok_or(MalformedBlock)?.to_owned(),
                block: Some(text.get(body..close).ok_or(MalformedBlock)?.to_owned()),
                after: text.get(rest..).ok_or(MalformedBlock)?.to_owned(),
                newline: newline.or(first_line).unwrap_or_default(),
            }),
            _ => Err(MalformedBlock),
        }
    }

    /// The text with the managed block written between canonical marker lines.
    ///
    /// A line ending is added after a non-empty `before` that lacks one and after a non-empty
    /// block body that lacks one, so each marker stays on its own line.
    #[must_use]
    pub fn render(&self) -> String {
        let newline = self.newline.as_str();
        let mut out = self.before.clone();
        if let Some(body) = &self.block {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(newline);
            }
            out.push_str(BLOCK_BEGIN);
            out.push_str(newline);
            out.push_str(body);
            if !body.is_empty() && !body.ends_with('\n') {
                out.push_str(newline);
            }
            out.push_str(BLOCK_END);
            out.push_str(newline);
        }
        out.push_str(&self.after);
        out
    }

    /// The user text without the block.
    ///
    /// One line ending at the end of `before` counts as the separator [`ClaudeMd::with_block`]
    /// inserts and is dropped, unless dropping it would join the last line of `before` to the
    /// first line of `after`.
    #[must_use]
    pub fn outside(&self) -> String {
        if self.block.is_none() {
            return format!("{}{}", self.before, self.after);
        }
        let trimmed = self
            .before
            .strip_suffix(self.newline.as_str())
            .or_else(|| self.before.strip_suffix('\n'))
            .unwrap_or(&self.before);
        let before = if self.after.is_empty() || trimmed.is_empty() || trimmed.ends_with('\n') {
            trimmed
        } else {
            self.before.as_str()
        };
        format!("{before}{}", self.after)
    }

    /// The same user text with `block` as the managed block.
    ///
    /// Replacing a block keeps `before` and `after`. Adding a block where there was none puts
    /// one line ending between a non-empty user text and the opening marker line. Removing the
    /// block leaves [`ClaudeMd::outside`].
    #[must_use]
    pub fn with_block(self, block: Option<String>) -> Self {
        match (&self.block, block) {
            (Some(_), Some(body)) => Self {
                block: Some(body),
                ..self
            },
            (None, Some(body)) => {
                let mut before = self.before;
                before.push_str(&self.after);
                if !before.is_empty() {
                    before.push_str(self.newline.as_str());
                }
                Self {
                    before,
                    block: Some(body),
                    after: String::new(),
                    newline: self.newline,
                }
            }
            (_, None) => Self {
                before: self.outside(),
                block: None,
                after: String::new(),
                newline: self.newline,
            },
        }
    }
}

/// The units an applied Profile owns in a Target; the caller keeps it in the manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owned {
    /// Owned whole files other than `CLAUDE.md`.
    pub files: BTreeSet<String>,
    /// Owned skill directories, as `skills/<name>`.
    pub skill_dirs: BTreeSet<String>,
    /// How `CLAUDE.md` is owned, if at all.
    pub claude_md: Option<ClaudeMdOwnership>,
    /// Whether the `model` settings key is owned.
    pub model: bool,
    /// Whether the `attribution` settings key is owned.
    pub attribution: bool,
    /// Owned `permissions.allow` entries.
    pub allow: Vec<String>,
    /// Owned `permissions.deny` entries.
    pub deny: Vec<String>,
}

/// What the Target held at a unit before the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prior {
    /// Nothing.
    Absent,
    /// A unit the previous apply owns.
    Owned,
    /// An unowned unit with the same bytes; the plan adopts it.
    Identical,
    /// An unowned file with other bytes; the caller refuses unless the Baseline holds it.
    Conflict,
    /// An unowned skill directory with other content; the plan overwrites it and the caller
    /// captures the Baseline first (ADR-0076).
    BaselineFirst,
    /// An unowned `CLAUDE.md` in which only the managed block changes.
    BlockEdit,
}

/// The permission rules a Profile asks for, before any Floor applies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionIntent {
    /// `allow` rules: the Profile list, then `settings.permissions.allow`.
    pub allow: Vec<String>,
    /// `deny` rules: the Profile list, then `settings.permissions.deny`.
    pub deny: Vec<String>,
}

/// One file the plan writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWrite {
    /// Target-relative path.
    pub path: String,
    /// File bytes.
    pub bytes: Vec<u8>,
}

/// One owned unit the plan writes: a file, or a skill directory replaced whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitWrite {
    /// The file path, or `skills/<name>` for a skill directory.
    pub unit: String,
    /// The files of the unit; one entry for a file unit.
    pub files: Vec<FileWrite>,
    /// What the Target held at the unit.
    pub prior: Prior,
}

/// The apply plan for one Profile and one Target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Units to write, `CLAUDE.md` first, then skills, subagents and context files.
    pub writes: Vec<UnitWrite>,
    /// Previously owned units the Profile no longer holds; files and skill directories.
    pub removes: Vec<String>,
    /// The merged `settings.json`, absent when it does not change.
    pub settings: Option<Value>,
    /// The units owned after the plan applies.
    pub owned: Owned,
    /// `allow` rules held back for lack of [`Trust::Trusted`].
    pub withheld_allow: Vec<String>,
    /// The permission intent of a [`TargetKind::JobBundle`] plan; `None` for a User plan.
    pub permissions: Option<PermissionIntent>,
}

impl Plan {
    /// The snapshot the Target holds after this plan applies to `target`.
    ///
    /// Every removed or written unit first clears each Target path the path guard folds onto it.
    #[must_use]
    pub fn apply_to(&self, target: &TargetSnapshot) -> TargetSnapshot {
        let mut files = target.files.clone();
        for unit in self
            .removes
            .iter()
            .chain(self.writes.iter().map(|w| &w.unit))
        {
            files.retain(|path, _| !within(path, unit));
        }
        for write in &self.writes {
            for file in &write.files {
                files.insert(file.path.clone(), file.bytes.clone());
            }
        }
        TargetSnapshot {
            files,
            settings: self.settings.clone().or_else(|| target.settings.clone()),
        }
    }
}

/// Everything [`apply_plan`] reads.
#[derive(Debug, Clone, Copy)]
pub struct PlanInput<'a> {
    /// The Target kind.
    pub kind: TargetKind,
    /// The verified Profile.
    pub profile: &'a Profile,
    /// The Target as it is now.
    pub target: &'a TargetSnapshot,
    /// The units the previous apply owns, from the manifest.
    pub owned: &'a Owned,
    /// The trust gate.
    pub trust: Trust,
    /// Composed instructions from [`crate::layer::compose`]; when given, their text is the
    /// managed block. For a User Target, `CLAUDE.md` is owned whole when the Profile has
    /// `CLAUDE.md` text and holds only the block, else the block sits between the user text
    /// as in a plain apply. Required for a Job bundle.
    pub composed: Option<&'a Composed>,
    /// The legacy Catalog snapshot items a Job applies, already filtered to the effective set;
    /// empty for [`TargetKind::User`].
    pub legacy: &'a [CatalogItem],
}

/// Reads a Target snapshot into a Profile.
///
/// Reads `CLAUDE.md` outside the managed block, `skills/<name>/<path>`, `agents/<name>.md`,
/// `fleet-ctx/<path>` and the `model`, `attribution` and `permissions.allow`/`deny` settings.
/// Every other settings key, every refused path or name and every non-UTF-8 file is dropped and
/// reported. Capture never emits `tools` and never reads a layer.
///
/// # Errors
///
/// Returns [`CaptureError`] when `settings.json` is not an object, the managed block is
/// malformed, two captured paths collide, or the Profile fails [`Profile::validate`].
pub fn capture(kind: TargetKind, snapshot: &TargetSnapshot) -> Result<Captured, CaptureError> {
    if kind != TargetKind::User {
        return Err(CaptureError::KindMismatch);
    }
    let mut profile = Profile::default();
    let mut dropped = Vec::new();
    let mut skills: BTreeMap<String, Vec<ContextFile>> = BTreeMap::new();
    for (path, bytes) in &snapshot.files {
        let Some(area) = Area::of(path) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(bytes) else {
            dropped.push(drop_item(path, DropReason::Binary));
            continue;
        };
        match area {
            Area::ClaudeMd => {
                let outside = ClaudeMd::parse(text)
                    .map_err(|_| CaptureError::ManagedBlock)?
                    .outside();
                if !outside.is_empty() {
                    profile.claude_md = Some(outside);
                }
            }
            Area::Context(rest) => match LocalPath::new(rest) {
                Ok(_) => profile.context_files.push(ContextFile {
                    path: rest.to_owned(),
                    text: text.to_owned(),
                }),
                Err(refusal) => dropped.push(drop_item(path, DropReason::Path(refusal))),
            },
            Area::Skill(rest) => match capture_skill_file(rest) {
                Ok((name, file)) => skills
                    .entry(name.to_owned())
                    .or_default()
                    .push(ContextFile {
                        path: file.to_owned(),
                        text: text.to_owned(),
                    }),
                Err(reason) => dropped.push(drop_item(path, reason)),
            },
            Area::Agent(rest) => match capture_subagent(rest, text) {
                Ok(subagent) => profile.subagents.push(subagent),
                Err(reason) => dropped.push(drop_item(path, reason)),
            },
        }
    }
    profile.skills = skills
        .into_iter()
        .map(|(name, files)| Skill { name, files })
        .collect();
    if let Some(settings) = &snapshot.settings {
        capture_settings(settings, &mut profile, &mut dropped)?;
    }
    guard_profile_paths(
        &profile,
        Some(USER_CTX_DIR),
        fixed_paths(&[], false).map_err(CaptureError::Path)?,
    )
    .map_err(CaptureError::Path)?;
    profile.validate().map_err(CaptureError::Invalid)?;
    Ok(Captured { profile, dropped })
}

/// Builds the apply plan of a Profile for a Target.
///
/// Every Profile-supplied path segment passes [`LocalPath::new`]. Skill names, inline and
/// legacy, pass [`SkillName::new`]; legacy subagent and context names are checked only as part
/// of their area key; legacy tool names are not checked, since tools write nothing. The fixed
/// area prefixes are not checked on their own. [`check_collisions`] then runs over the
/// area keys of every written file (`CLAUDE.md`, `AGENTS.md`, `fleet-ctx/<path>`,
/// `skills/<name>/<path>`, `agents/<name>.md`) and over the skill directories. Every manifest
/// path in [`PlanInput::owned`] passes [`LocalPath::new`] too. Target files are matched to
/// Profile units with the path guard's case and NFC fold.
///
/// For [`TargetKind::JobBundle`], `CLAUDE.md` holds the Composed text, which must end in one
/// `@.claude/ctx/<path>` line per Profile context file and per legacy context item, in that
/// order. Legacy skills land at `skills/<name>/SKILL.md`, subagents at `agents/<name>.md` and
/// context items at `.claude/ctx/<name>.md`; tool items write nothing. Managed-block markers
/// are not checked, since a bundle has no managed block.
///
/// Without [`Trust::Trusted`], an `@<path>` token anywhere in the Profile `CLAUDE.md`, the
/// Composed text or a context file refuses the plan when the path starts with `~` or fails
/// [`LocalPath::new`]. A token starts at `@` after the line start, whitespace or punctuation
/// other than `.`, `_`, `%`, `+` and `-`, and runs to the next whitespace; trailing sentence
/// punctuation is cut off unless the token is only punctuation. Code spans and fences are
/// scanned too.
/// Permission entries are owned per entry: the user's entries stay, `deny` always applies and
/// `allow` applies only with [`Trust::Trusted`]. `tools` and the batch-only fields are never
/// written.
///
/// # Errors
///
/// Returns [`PlanError`] for a refused path, a marker line in Profile or Composed text, a
/// malformed managed block in the Target, an outside import without trust, a
/// `settings.json` of the wrong shape, input that does not fit the kind, or an `AGENTS.md`
/// over [`MAX_INSTRUCTION_BYTES`].
pub fn apply_plan(input: &PlanInput<'_>) -> Result<Plan, PlanError> {
    let layout = Layout::of(input)?;
    let profile = input.profile;
    guard_profile_paths(
        profile,
        Some(USER_CTX_DIR),
        fixed_paths(input.legacy, layout.agents_md).map_err(PlanError::Path)?,
    )
    .map_err(PlanError::Path)?;
    check_collisions(&skill_units(profile, input.legacy)?).map_err(PlanError::Path)?;
    for path in input.owned.files.iter().chain(&input.owned.skill_dirs) {
        LocalPath::new(path).map_err(PlanError::Path)?;
    }
    let claude_md = profile.claude_md.as_deref().filter(|t| !t.is_empty());
    let composed = input.composed.map(|c| c.claude_md.as_str());
    if layout.job.is_none() && claude_md.into_iter().chain(composed).any(has_marker) {
        return Err(PlanError::MarkerInText);
    }
    let mut imported = claude_md
        .into_iter()
        .chain(composed)
        .chain(profile.context_files.iter().map(|c| c.text.as_str()));
    if input.trust == Trust::Untrusted && imported.any(imports_outside) {
        return Err(PlanError::ImportNeedsTrust);
    }
    let mut owned = Owned::default();
    let mut writes = Vec::new();
    match layout.job {
        Some(composed) => writes.extend(job_instructions(
            input,
            composed,
            layout.agents_md,
            &mut owned,
        )?),
        None => writes.extend(plan_claude_md(
            input,
            claude_md,
            layout.ctx_dir,
            &mut owned,
        )?),
    }
    unit_writes(input, layout.ctx_dir, &mut owned, &mut writes);
    let mut removes: Vec<String> = input
        .owned
        .files
        .difference(&owned.files)
        .chain(input.owned.skill_dirs.difference(&owned.skill_dirs))
        .filter(|old| {
            !owned
                .files
                .iter()
                .chain(&owned.skill_dirs)
                .any(|new| same_path(old, new))
        })
        .cloned()
        .collect();
    if input.owned.claude_md == Some(ClaudeMdOwnership::Whole) && owned.claude_md.is_none() {
        removes.push(CLAUDE_MD.to_owned());
    }
    if layout.job.is_some() {
        return Ok(Plan {
            writes,
            removes,
            settings: None,
            owned,
            withheld_allow: Vec::new(),
            permissions: Some(permission_intent(profile)),
        });
    }
    let (settings, withheld_allow) = plan_settings(input, &mut owned)?;
    Ok(Plan {
        writes,
        removes,
        settings,
        owned,
        withheld_allow,
        permissions: None,
    })
}

fn unit_writes(
    input: &PlanInput<'_>,
    ctx_dir: &str,
    owned: &mut Owned,
    writes: &mut Vec<UnitWrite>,
) {
    let profile = input.profile;
    let inline_skills = profile.skills.iter().map(|skill| {
        let files: Vec<(&str, &str)> = skill
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.text.as_str()))
            .collect();
        (skill.name.as_str(), files)
    });
    let legacy_skills = legacy_of(input.legacy, CatalogKind::Skill)
        .map(|item| (item.name(), vec![(SKILL_FILE, item.body())]));
    for (name, files) in inline_skills.chain(legacy_skills) {
        let unit = format!("{SKILLS_DIR}/{name}");
        let files: Vec<FileWrite> = files
            .into_iter()
            .map(|(path, text)| FileWrite {
                path: format!("{unit}/{path}"),
                bytes: text.as_bytes().to_vec(),
            })
            .collect();
        let prior = skill_prior(input, &unit, &files);
        owned.skill_dirs.insert(unit.clone());
        writes.push(UnitWrite { unit, files, prior });
    }
    let agents = profile
        .subagents
        .iter()
        .map(|s| (agent_path(s.name()), s.body()))
        .chain(
            legacy_of(input.legacy, CatalogKind::Subagent)
                .map(|item| (agent_path(item.name()), item.body())),
        );
    let contexts = profile
        .context_files
        .iter()
        .map(|c| (format!("{}/{}", ctx_dir, c.path), c.text.as_str()))
        .chain(
            legacy_of(input.legacy, CatalogKind::Context)
                .map(|item| (format!("{}/{}.md", ctx_dir, item.name()), item.body())),
        );
    for (path, text) in agents.chain(contexts) {
        let prior = file_prior(input, &path, text.as_bytes());
        owned.files.insert(path.clone());
        writes.push(UnitWrite {
            unit: path.clone(),
            files: vec![FileWrite {
                path,
                bytes: text.as_bytes().to_vec(),
            }],
            prior,
        });
    }
}

/// The `CLAUDE.md` line that imports the context file at `path` under `ctx_dir`.
///
/// The User Target imports from [`USER_CTX_DIR`] and a Job bundle from [`JOB_CTX_DIR`].
pub fn import_line(ctx_dir: &str, path: &str) -> String {
    format!("@{ctx_dir}/{path}\n")
}

struct Layout<'a> {
    ctx_dir: &'static str,
    agents_md: bool,
    job: Option<&'a Composed>,
}

impl<'a> Layout<'a> {
    fn of(input: &PlanInput<'a>) -> Result<Self, PlanError> {
        match input.kind {
            TargetKind::User if input.legacy.is_empty() => Ok(Self {
                ctx_dir: USER_CTX_DIR,
                agents_md: false,
                job: None,
            }),
            TargetKind::JobBundle { runner } if *input.owned == Owned::default() => Ok(Self {
                ctx_dir: JOB_CTX_DIR,
                agents_md: runner != RunnerKind::Claude,
                job: Some(input.composed.ok_or(PlanError::KindMismatch)?),
            }),
            _ => Err(PlanError::KindMismatch),
        }
    }
}

fn legacy_of(legacy: &[CatalogItem], kind: CatalogKind) -> impl Iterator<Item = &CatalogItem> {
    legacy.iter().filter(move |item| item.kind() == kind)
}

fn permission_intent(profile: &Profile) -> PermissionIntent {
    let mut intent = PermissionIntent {
        allow: profile.allow.clone(),
        deny: profile.deny.clone(),
    };
    if let Some(permissions) = profile
        .settings
        .as_ref()
        .and_then(|s| s.permissions.as_ref())
    {
        intent.allow.extend(permissions.allow.iter().cloned());
        intent.deny.extend(permissions.deny.iter().cloned());
    }
    intent
}

fn job_instructions(
    input: &PlanInput<'_>,
    composed: &Composed,
    agents_md: bool,
    owned: &mut Owned,
) -> Result<Vec<UnitWrite>, PlanError> {
    if agents_md && composed.agents_md.len() > MAX_INSTRUCTION_BYTES {
        return Err(PlanError::ComposedTooLarge);
    }
    let text = composed.claude_md.as_str();
    owned.claude_md = Some(ClaudeMdOwnership::Whole);
    let mut writes = vec![claude_write(
        text.to_owned(),
        file_prior(input, CLAUDE_MD, text.as_bytes()),
    )];
    if agents_md {
        let bytes = composed.agents_md.as_bytes().to_vec();
        owned.files.insert(AGENTS_MD.to_owned());
        writes.push(UnitWrite {
            unit: AGENTS_MD.to_owned(),
            prior: file_prior(input, AGENTS_MD, &bytes),
            files: vec![FileWrite {
                path: AGENTS_MD.to_owned(),
                bytes,
            }],
        });
    }
    Ok(writes)
}

fn skill_units(profile: &Profile, legacy: &[CatalogItem]) -> Result<Vec<LocalPath>, PlanError> {
    profile
        .skills
        .iter()
        .map(|s| s.name.as_str())
        .chain(legacy_of(legacy, CatalogKind::Skill).map(CatalogItem::name))
        .map(|name| {
            SkillName::new(name)?;
            LocalPath::new(&format!("{SKILLS_DIR}/{name}"))
        })
        .collect::<Result<_, _>>()
        .map_err(PlanError::Path)
}

enum Area<'a> {
    ClaudeMd,
    Context(&'a str),
    Skill(&'a str),
    Agent(&'a str),
}

impl<'a> Area<'a> {
    fn of(path: &'a str) -> Option<Self> {
        if path == CLAUDE_MD {
            return Some(Self::ClaudeMd);
        }
        let (head, rest) = path.split_once('/')?;
        match head {
            CTX_DIR => Some(Self::Context(rest)),
            SKILLS_DIR => Some(Self::Skill(rest)),
            AGENTS_DIR => Some(Self::Agent(rest)),
            _ => None,
        }
    }
}

fn drop_item(item: &str, reason: DropReason) -> Dropped {
    Dropped {
        item: sanitise_name(item),
        reason,
    }
}

fn sanitise_name(item: &str) -> String {
    sanitise_text(
        &Redactor::new(Vec::<String>::new()),
        item,
        Cap::Bytes(MAX_PATH_BYTES),
    )
    .text
}

fn capture_skill_file(rest: &str) -> Result<(&str, &str), DropReason> {
    let (name, file) = rest.split_once('/').ok_or(DropReason::NotInSkill)?;
    SkillName::new(name).map_err(DropReason::SkillName)?;
    LocalPath::new(file).map_err(DropReason::Path)?;
    Ok((name, file))
}

fn capture_subagent(rest: &str, text: &str) -> Result<Subagent, DropReason> {
    let name = rest
        .strip_suffix(AGENT_SUFFIX)
        .filter(|name| !name.contains('/'))
        .ok_or(DropReason::NotSubagentFile)?;
    Subagent::new(name, text).map_err(|err| match err {
        SubagentError::InvalidBody => DropReason::SubagentBody,
        SubagentError::InvalidName => DropReason::SubagentName,
    })
}

fn agent_path(name: &str) -> String {
    format!("{AGENTS_DIR}/{name}{AGENT_SUFFIX}")
}

fn capture_settings(
    settings: &Value,
    profile: &mut Profile,
    dropped: &mut Vec<Dropped>,
) -> Result<(), CaptureError> {
    let object = settings.as_object().ok_or(CaptureError::SettingsShape)?;
    for (key, value) in object {
        match key.as_str() {
            "model" => match value.as_str() {
                Some(model) => profile.model = Some(model.to_owned()),
                None => dropped.push(drop_item(key, DropReason::SettingsShape)),
            },
            "attribution" => match serde_json::from_value::<Attribution>(value.clone()) {
                Ok(attribution) => {
                    profile.settings = Some(Settings {
                        attribution: Some(attribution),
                        ..Settings::default()
                    });
                }
                Err(_) => dropped.push(drop_item(key, DropReason::SettingsShape)),
            },
            "permissions" => capture_permissions(value, profile, dropped),
            "hooks" => dropped.push(drop_item(key, DropReason::Hooks)),
            "mcpServers" => dropped.push(drop_item(key, DropReason::McpServers)),
            "env" => dropped.push(drop_item(key, DropReason::Env)),
            "apiKeyHelper" => dropped.push(drop_item(key, DropReason::ApiKeyHelper)),
            _ => dropped.push(drop_item(key, DropReason::UnknownKey)),
        }
    }
    Ok(())
}

fn capture_permissions(value: &Value, profile: &mut Profile, dropped: &mut Vec<Dropped>) {
    let Some(object) = value.as_object() else {
        dropped.push(drop_item("permissions", DropReason::SettingsShape));
        return;
    };
    for (key, value) in object {
        let item = format!("permissions.{key}");
        let target = match key.as_str() {
            "allow" => &mut profile.allow,
            "deny" => &mut profile.deny,
            _ => {
                dropped.push(drop_item(&item, DropReason::UnknownKey));
                continue;
            }
        };
        match string_list(value) {
            Some(rules) => *target = rules,
            None => dropped.push(drop_item(&item, DropReason::SettingsShape)),
        }
    }
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn fixed_paths(
    legacy: &[CatalogItem],
    agents_md: bool,
) -> Result<Vec<LocalPath>, LocalPathRefusal> {
    let mut paths = vec![LocalPath::new(CLAUDE_MD)?];
    if agents_md {
        paths.push(LocalPath::new(AGENTS_MD)?);
    }
    for item in legacy {
        let key = match item.kind() {
            CatalogKind::Skill => format!("{SKILLS_DIR}/{}/{SKILL_FILE}", item.name()),
            CatalogKind::Subagent => agent_path(item.name()),
            CatalogKind::Context => format!("{USER_CTX_DIR}/{}.md", item.name()),
            CatalogKind::Tool => continue,
        };
        paths.push(LocalPath::new(&key)?);
    }
    Ok(paths)
}

/// Checks the composed path set of a Profile and returns it after `paths`.
///
/// Each context path passes [`LocalPath::new`] and is keyed under `ctx_dir`, or as-is when
/// `ctx_dir` is `None`. Each skill name passes [`SkillName::new`], each skill file path passes
/// [`LocalPath::new`] and is keyed `skills/<name>/<path>`, and each subagent is keyed
/// `agents/<name>.md`. [`check_collisions`] then runs over `paths` and these keys. Pull and
/// both projection entry points call this one guard.
///
/// # Errors
///
/// Returns the first [`LocalPathRefusal`] of a refused path, name or collision.
pub(crate) fn guard_profile_paths(
    profile: &Profile,
    ctx_dir: Option<&str>,
    mut paths: Vec<LocalPath>,
) -> Result<Vec<LocalPath>, LocalPathRefusal> {
    for context in &profile.context_files {
        let path = LocalPath::new(&context.path)?;
        paths.push(match ctx_dir {
            Some(dir) => LocalPath::new(&format!("{dir}/{}", context.path))?,
            None => path,
        });
    }
    for skill in &profile.skills {
        let name = SkillName::new(&skill.name)?;
        for file in &skill.files {
            LocalPath::new(&file.path)?;
            paths.push(LocalPath::new(&format!(
                "{SKILLS_DIR}/{}/{}",
                name.as_str(),
                file.path
            ))?);
        }
    }
    for subagent in &profile.subagents {
        paths.push(LocalPath::new(&agent_path(subagent.name()))?);
    }
    check_collisions(&paths)?;
    Ok(paths)
}

/// A grant in the frontmatter of a skill file or a subagent file (ADR-0077).
///
/// Claude Code reads these keys from the leading `---` block of `SKILL.md` and
/// `agents/<name>.md`. Each widens what the agent may do, so the CLI treats each like an
/// `allow` rule and applies it only with `--trust`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FrontmatterGrant {
    /// `allowed-tools` or a case and separator variant of it.
    AllowedTools,
    /// `permissionMode` or a case and separator variant of it.
    PermissionMode,
    /// `hooks` or a case variant of it.
    Hooks,
    /// Frontmatter the scan cannot read: a key with a backslash escape, a YAML parse error, a
    /// key that is not a scalar, or more aliases or nesting than the caps allow.
    Unreadable,
}

/// Reports the frontmatter grants in the Profile skill files and subagent files.
///
/// The scan fails closed and over-reports. A leading BOM is skipped. Frontmatter opens at
/// the first non-blank line when that line trims to `---`, with lines split at LF, CR, NEL,
/// U+2028 and U+2029, so a consumer that splits at fewer separators sees no wider opening.
///
/// The closing line follows the strictest rule a consumer could use, so a fake closing line
/// inside a YAML scalar never ends the scan early. Lines split at LF only. The closing line
/// starts at column 0 right after an LF and is exactly `---`, optionally followed by one
/// `\r`. `...` never closes. These sibling variants do not close, so the scan runs past
/// them and over-refuses: `---` followed by spaces or a tab, `---` followed by any other
/// text such as `--- # comment`, an indented `---`, `----`, and `---` after a bare CR, NEL,
/// U+2028 or U+2029. Unclosed frontmatter runs to the end of the file.
///
/// Two scans read that region and the result is their union, so a difference between them
/// only refuses more. The line scan splits lines at LF, CR, NEL, U+2028 and U+2029, splits
/// each line at `,`, `{` and `[`, and takes the text before the first `:` of each part as a
/// key. The YAML scan parses the region with `yaml-rust2` and takes every mapping key at
/// every depth, with an alias key resolved to its anchored scalar. A key folds to its
/// lowercase ASCII letters and digits and is reported when it contains `allowedtools`,
/// `permissionmode` or `hooks`.
///
/// [`FrontmatterGrant::Unreadable`] is reported for a line-scan key with a backslash, a YAML
/// parse error, a key that is not a scalar, more than [`MAX_YAML_ALIASES`] aliases, or
/// collections nested deeper than [`MAX_YAML_DEPTH`]. Aliases are never expanded. Text after
/// the closing line is body and is not scanned.
#[must_use]
pub fn frontmatter_grants(profile: &Profile) -> BTreeSet<FrontmatterGrant> {
    let skill_texts = profile
        .skills
        .iter()
        .flat_map(|s| s.files.iter().map(|f| f.text.as_str()));
    let agent_texts = profile.subagents.iter().map(Subagent::body);
    let mut grants = BTreeSet::new();
    for text in skill_texts.chain(agent_texts) {
        let Some(region) = frontmatter_region(text) else {
            continue;
        };
        for line in region.split(LINE_BREAKS) {
            line_grants(line, &mut grants);
        }
        match yaml_keys(region) {
            Some(keys) => keys.iter().for_each(|key| key_grants(key, &mut grants)),
            None => {
                grants.insert(FrontmatterGrant::Unreadable);
            }
        }
    }
    grants
}

/// The most YAML aliases a frontmatter block may use before the scan reports
/// [`FrontmatterGrant::Unreadable`].
pub const MAX_YAML_ALIASES: usize = 64;

/// The deepest YAML collection nesting a frontmatter block may reach before the scan
/// reports [`FrontmatterGrant::Unreadable`].
pub const MAX_YAML_DEPTH: usize = 64;

const LINE_BREAKS: [char; 5] = ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'];

fn frontmatter_region(text: &str) -> Option<&str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let start = frontmatter_start(text)?;
    let region = text.get(start..).unwrap_or_default();
    let end = closing_line(text, start).map_or(region.len(), |at| at - start);
    Some(region.get(..end).unwrap_or(region))
}

enum YamlFrame {
    Mapping { key_next: bool },
    Sequence,
}

fn yaml_keys(region: &str) -> Option<Vec<String>> {
    let mut parser = Parser::new_from_str(region);
    let mut anchors: HashMap<usize, String> = HashMap::new();
    let mut stack: Vec<YamlFrame> = Vec::new();
    let mut keys = Vec::new();
    let mut aliases = 0_usize;
    loop {
        let (event, _) = parser.next_token().ok()?;
        let at_key = matches!(stack.last(), Some(YamlFrame::Mapping { key_next: true }));
        let opened = match event {
            Event::StreamEnd => return Some(keys),
            Event::Scalar(value, _, anchor, _) => {
                if at_key {
                    keys.push(value.clone());
                }
                if anchor > 0 {
                    anchors.insert(anchor, value);
                }
                None
            }
            Event::Alias(anchor) => {
                aliases += 1;
                if aliases > MAX_YAML_ALIASES {
                    return None;
                }
                if at_key {
                    keys.push(anchors.get(&anchor)?.clone());
                }
                None
            }
            Event::MappingStart(..) => Some(YamlFrame::Mapping { key_next: true }),
            Event::SequenceStart(..) => Some(YamlFrame::Sequence),
            Event::MappingEnd | Event::SequenceEnd => {
                stack.pop();
                continue;
            }
            _ => continue,
        };
        if let Some(YamlFrame::Mapping { key_next }) = stack.last_mut() {
            *key_next = !*key_next;
        }
        if let Some(frame) = opened {
            if at_key || stack.len() >= MAX_YAML_DEPTH {
                return None;
            }
            stack.push(frame);
        }
    }
}

fn frontmatter_start(text: &str) -> Option<usize> {
    let mut at = 0;
    for line in text.split(LINE_BREAKS) {
        let next = at + line.len();
        if !line.trim().is_empty() {
            return (line.trim() == "---").then(|| {
                text.get(next..)
                    .and_then(|rest| rest.chars().next())
                    .map_or(next, |c| next + c.len_utf8())
            });
        }
        at = next
            + text
                .get(next..)
                .and_then(|rest| rest.chars().next())
                .map_or(0, char::len_utf8);
    }
    None
}

fn closing_line(text: &str, start: usize) -> Option<usize> {
    let mut at = start;
    for line in text.get(start..)?.split_inclusive('\n') {
        let after_lf = at > 0 && text.as_bytes().get(at - 1) == Some(&b'\n');
        let body = line.strip_suffix('\n').unwrap_or(line);
        if after_lf && matches!(body, "---" | "---\r") {
            return Some(at);
        }
        at += line.len();
    }
    None
}

fn line_grants(line: &str, grants: &mut BTreeSet<FrontmatterGrant>) {
    for part in line.split([',', '{', '[']) {
        let key = part.split(':').next().unwrap_or(part);
        if key.contains('\\') {
            grants.insert(FrontmatterGrant::Unreadable);
        }
        key_grants(key, grants);
    }
}

fn key_grants(key: &str, grants: &mut BTreeSet<FrontmatterGrant>) {
    let folded: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    for (name, grant) in [
        ("allowedtools", FrontmatterGrant::AllowedTools),
        ("permissionmode", FrontmatterGrant::PermissionMode),
        ("hooks", FrontmatterGrant::Hooks),
    ] {
        if folded.contains(name) {
            grants.insert(grant);
        }
    }
}

fn is_marker(line: &str) -> bool {
    let line = line.trim();
    line == BLOCK_BEGIN || line == BLOCK_END
}

fn has_marker(text: &str) -> bool {
    text.lines().any(is_marker)
}

fn imports_outside(text: &str) -> bool {
    text.char_indices()
        .filter(|&(at, c)| c == '@' && opens_import(text.get(..at).and_then(|h| h.chars().last())))
        .filter_map(|(at, _)| text.get(at + 1..)?.split(char::is_whitespace).next())
        .map(|token| match token.trim_end_matches(TRAILING_PUNCTUATION) {
            "" => token,
            path => path,
        })
        .any(|path| !path.is_empty() && (path.starts_with('~') || LocalPath::new(path).is_err()))
}

const TRAILING_PUNCTUATION: &[char] = &['.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\''];

fn opens_import(before: Option<char>) -> bool {
    before.is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '.' | '_' | '%' | '+' | '-'))
}

fn same_path(a: &str, b: &str) -> bool {
    PathKey::of_unchecked(a) == PathKey::of_unchecked(b)
}

fn within(path: &str, unit: &str) -> bool {
    PathKey::of_unchecked(path).starts_with(&PathKey::of_unchecked(unit))
}

fn plan_claude_md(
    input: &PlanInput<'_>,
    claude_md: Option<&str>,
    ctx_dir: &str,
    owned: &mut Owned,
) -> Result<Option<UnitWrite>, PlanError> {
    let imports: String = input
        .profile
        .context_files
        .iter()
        .map(|context| import_line(ctx_dir, &context.path))
        .collect();
    let block = input
        .composed
        .map(|c| c.claude_md.clone())
        .or_else(|| (!imports.is_empty()).then_some(imports));
    let current = input.target.files.get(CLAUDE_MD);
    let was = input.owned.claude_md;
    let kept = match (was, current) {
        (Some(ClaudeMdOwnership::Whole), _) | (_, None) => None,
        (None, Some(_)) if claude_md.is_some() => None,
        (_, Some(bytes)) => Some(
            std::str::from_utf8(bytes)
                .ok()
                .and_then(|text| ClaudeMd::parse(text).ok())
                .ok_or(PlanError::ManagedBlock)?,
        ),
    };
    let (doc, ownership) = if let Some(prefix) = claude_md {
        let user = if input.composed.is_some() { "" } else { prefix };
        let doc = ClaudeMd::parse(user).map_err(|_| PlanError::MarkerInText)?;
        (doc.with_block(block), ClaudeMdOwnership::Whole)
    } else {
        let base = kept.clone().unwrap_or_default();
        if block.is_none() {
            if was == Some(ClaudeMdOwnership::Block) && current.is_some() {
                return Ok(Some(claude_write(
                    base.with_block(None).render(),
                    Prior::BlockEdit,
                )));
            }
            return Ok(None);
        }
        (base.with_block(block), ClaudeMdOwnership::Block)
    };
    let text = doc.render();
    owned.claude_md = Some(ownership);
    let prior = match (ownership, was, current) {
        (_, _, None) => Prior::Absent,
        (ClaudeMdOwnership::Whole, Some(ClaudeMdOwnership::Block), Some(bytes)) => {
            let outside = kept.as_ref().map(ClaudeMd::outside).unwrap_or_default();
            if outside.is_empty() {
                Prior::Owned
            } else if bytes == text.as_bytes() {
                Prior::Identical
            } else {
                Prior::Conflict
            }
        }
        (_, Some(_), Some(_)) => Prior::Owned,
        (ClaudeMdOwnership::Block, None, Some(_)) => Prior::BlockEdit,
        (ClaudeMdOwnership::Whole, None, Some(bytes)) if bytes == text.as_bytes() => {
            Prior::Identical
        }
        (ClaudeMdOwnership::Whole, None, Some(_)) => Prior::Conflict,
    };
    Ok(Some(claude_write(text, prior)))
}

fn claude_write(text: String, prior: Prior) -> UnitWrite {
    UnitWrite {
        unit: CLAUDE_MD.to_owned(),
        files: vec![FileWrite {
            path: CLAUDE_MD.to_owned(),
            bytes: text.into_bytes(),
        }],
        prior,
    }
}

fn file_prior(input: &PlanInput<'_>, path: &str, bytes: &[u8]) -> Prior {
    let current: Vec<&[u8]> = input
        .target
        .files
        .iter()
        .filter(|(p, _)| same_path(p, path))
        .map(|(_, b)| b.as_slice())
        .collect();
    if current.is_empty() {
        Prior::Absent
    } else if input.owned.files.iter().any(|o| same_path(o, path)) {
        Prior::Owned
    } else if current.iter().all(|c| *c == bytes) {
        Prior::Identical
    } else {
        Prior::Conflict
    }
}

fn skill_prior(input: &PlanInput<'_>, unit: &str, files: &[FileWrite]) -> Prior {
    let existing: Vec<(&str, &[u8])> = input
        .target
        .files
        .iter()
        .filter(|(path, _)| within(path, unit))
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let identical = existing.len() == files.len()
        && files.iter().all(|f| {
            existing
                .iter()
                .any(|(path, bytes)| same_path(path, &f.path) && *bytes == f.bytes)
        });
    if existing.is_empty() {
        Prior::Absent
    } else if input.owned.skill_dirs.iter().any(|o| same_path(o, unit)) {
        Prior::Owned
    } else if identical {
        Prior::Identical
    } else {
        Prior::BaselineFirst
    }
}

fn plan_settings(
    input: &PlanInput<'_>,
    owned: &mut Owned,
) -> Result<(Option<Value>, Vec<String>), PlanError> {
    let profile = input.profile;
    let before = input.target.settings.clone();
    let mut root = match &before {
        None => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(PlanError::SettingsShape),
    };
    let model = profile
        .model
        .clone()
        .or_else(|| profile.settings.as_ref().and_then(|s| s.model.clone()));
    if let Some(model) = model {
        root.insert("model".to_owned(), Value::String(model));
        owned.model = true;
    } else if input.owned.model {
        root.remove("model");
    }
    let attribution = profile
        .settings
        .as_ref()
        .and_then(|s| s.attribution.as_ref());
    if let Some(attribution) = attribution {
        let value = serde_json::to_value(attribution).map_err(|_| PlanError::SettingsShape)?;
        root.insert("attribution".to_owned(), value);
        owned.attribution = true;
    } else if input.owned.attribution {
        root.remove("attribution");
    }
    let permissions = profile
        .settings
        .as_ref()
        .and_then(|s| s.permissions.as_ref());
    let mut allow: Vec<String> = profile.allow.clone();
    let mut deny: Vec<String> = profile.deny.clone();
    if let Some(permissions) = permissions {
        allow.extend(permissions.allow.iter().cloned());
        deny.extend(permissions.deny.iter().cloned());
    }
    let withheld_allow = if input.trust == Trust::Trusted {
        Vec::new()
    } else {
        std::mem::take(&mut allow)
    };
    let mut perms = match root.remove("permissions") {
        None => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(PlanError::SettingsShape),
    };
    owned.allow = merge_rules(&mut perms, "allow", &input.owned.allow, &allow)?;
    owned.deny = merge_rules(&mut perms, "deny", &input.owned.deny, &deny)?;
    if !perms.is_empty() {
        root.insert("permissions".to_owned(), Value::Object(perms));
    }
    let after = Value::Object(root);
    let unchanged = before.as_ref().map_or_else(
        || after.as_object().is_some_and(Map::is_empty),
        |b| *b == after,
    );
    Ok(((!unchanged).then_some(after), withheld_allow))
}

fn merge_rules(
    perms: &mut Map<String, Value>,
    key: &str,
    released: &[String],
    wanted: &[String],
) -> Result<Vec<String>, PlanError> {
    let mut rules = match perms.remove(key) {
        None => Vec::new(),
        Some(value) => string_list(&value).ok_or(PlanError::SettingsShape)?,
    };
    for rule in released {
        if let Some(index) = rules.iter().position(|r| r == rule) {
            rules.remove(index);
        }
    }
    let mut owned = Vec::new();
    for rule in wanted {
        if !rules.contains(rule) {
            rules.push(rule.clone());
            owned.push(rule.clone());
        }
    }
    if !rules.is_empty() {
        perms.insert(
            key.to_owned(),
            Value::Array(rules.into_iter().map(Value::String).collect()),
        );
    }
    Ok(owned)
}

#[cfg(test)]
mod tests {
    use super::within;

    #[test]
    fn within_folds_a_case_variant_head_over_a_trailing_dot_file() {
        assert!(within("SKILL/x.md.", "skill"));
    }

    #[test]
    fn within_folds_a_case_variant_head_over_a_bidi_mark_file() {
        assert!(within("SKILL/a\u{200E}b", "skill"));
    }

    #[test]
    fn within_refuses_a_longer_sibling_name() {
        assert!(!within("skills/x", "skill"));
    }
}
