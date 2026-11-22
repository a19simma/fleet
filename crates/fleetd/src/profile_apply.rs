//! A validated Profile laid over the default [`Bundle`], as a pure function.
//!
//! No IO, clock or environment is read here. [`apply_profile`] returns the effective bundle,
//! the argv pieces and the final prompt (ADR-0034). [`load`] first checks the blob the server
//! sent against the Job's `ProfileRef` and fails closed (ADR-0035): the runner calls it before
//! the clone and never falls back to the default bundle.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Cursor;
use std::path::PathBuf;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use fleet_core::Profile;
use fleet_core::ProfileInvalid;
use fleet_core::catalog::{CatalogEntry, CatalogItem, CatalogKind};
use fleet_core::layer::compose;
use fleet_core::model_allowlist::ModelAllowlist;
use fleet_core::profile::local_path::LocalPathRefusal;
use fleet_core::profile::projection::{
    JOB_CTX_DIR, Owned, PlanError, PlanInput, TargetKind, TargetSnapshot, Trust, apply_plan,
};
use fleet_core::profile::pull::{
    Fetched, ProfilePin, ProfileSource, PullError, Pulled, SnapshotItem, SnapshotPolicy,
    SourceError, pull,
};
use fleet_core::tools::ToolSpec;
use fleet_proto::catalog_kind_from_wire;
use fleet_proto::v1::{GetProfileBlobReply, ProfileRef};
use serde_json::{Map, Value, json};
use tonic::{Code, Status};

use crate::agent_config::{Bundle, BundleError};
use crate::floor::{self, BoxCeilings};
use crate::layers::{Instructions, LayerRefusal};

const CLAUDE_MD: &str = "CLAUDE.md";
const SETTINGS: &str = "settings.json";
const SKILLS_DIR: &str = "skills";
const AGENTS_DIR: &str = "agents";
const SKILL_FILE: &str = "SKILL.md";
const PLACEHOLDER: &str = "{prompt}";

/// Why a Profile could not be laid over the bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApplyError {
    /// Two overlay paths are equal, or equal after case folding or Unicode normalization.
    Collision,
    /// An overlay path or legacy item name is refused by the strict path guard.
    Path,
    /// The core apply plan refused the composed input.
    Plan,
    /// A context file path holds whitespace, which an `@` import line cannot carry.
    ImportPath,
    /// A catalog item would overwrite a file of the default bundle.
    DefaultPath,
    /// A subagent file has frontmatter outside the strict allowlist, or lists a tool the Floor
    /// denies.
    Subagent,
    /// A catalog tool is not a registry pin, or a tool is pinned twice.
    Tool,
    /// The assembled files were rejected by [`Bundle::from_files`].
    Bundle(BundleError),
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Collision => f.write_str("profile paths collide when compared without case"),
            Self::Path => f.write_str("profile path or item name is refused by the path guard"),
            Self::Plan => f.write_str("profile could not be planned"),
            Self::ImportPath => f.write_str("profile context file path holds whitespace"),
            Self::DefaultPath => f.write_str("catalog item path collides with the default bundle"),
            Self::Subagent => f.write_str("catalog subagent loosens the floor"),
            Self::Tool => f.write_str("catalog tool is not a valid or unique pin"),
            Self::Bundle(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for ApplyError {}

impl From<BundleError> for ApplyError {
    fn from(err: BundleError) -> Self {
        Self::Bundle(err)
    }
}

/// The result of laying a Profile over the default bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The effective bundle.
    pub bundle: Bundle,
    /// The Profile-driven flags: `--model`, `--allowedTools`, `--disallowedTools`,
    /// `--max-turns` and `--max-budget-usd`. `--model` and `--allowedTools` are omitted when
    /// they hold no value.
    pub argv: Vec<String>,
    /// The Profile prefix followed by the template with the job prompt substituted once.
    pub prompt: String,
    /// The allow entries the Floor removed, without repeats.
    pub dropped_allows: Vec<String>,
    /// The permission mode of the Effective settings, always [`floor::PERMISSION_MODE`].
    pub permission_mode: &'static str,
    /// The validated tool pins in canonical order, empty when the Profile has none. Nothing
    /// from the tool section reaches the settings, the overlay or the argv.
    pub tools: Vec<ToolSpec>,
}

fn sorted_tools(tools: &[ToolSpec]) -> Vec<ToolSpec> {
    let mut sorted = tools.to_vec();
    sorted.sort_by(|a, b| (a.name(), a.version().as_str()).cmp(&(b.name(), b.version().as_str())));
    sorted
}

fn dollars(cents: u64) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}

fn default_permission(default: &Bundle, key: &str) -> Vec<String> {
    default
        .files()
        .get(std::path::Path::new(SETTINGS))
        .and_then(|raw| serde_json::from_slice::<Value>(raw).ok())
        .and_then(|value| value.get("permissions")?.get(key).cloned())
        .and_then(|list| serde_json::from_value(list).ok())
        .unwrap_or_default()
}

fn default_allow(default: &Bundle) -> Vec<String> {
    default_permission(default, "allow")
}

/// The `settings.json` bytes. With `keep_permissions` the bundle's other `permissions` keys
/// stay and only `allow` and `deny` are set; without it `permissions` holds those two alone.
fn settings_json(
    default: &Bundle,
    profile: &Profile,
    allow: &[String],
    deny: &[String],
    keep_permissions: bool,
) -> Vec<u8> {
    let mut root: Map<String, Value> = default
        .files()
        .get(std::path::Path::new(SETTINGS))
        .and_then(|raw| serde_json::from_slice(raw).ok())
        .unwrap_or_default();
    let mut permissions = match root.remove("permissions") {
        Some(Value::Object(kept)) if keep_permissions => kept,
        _ => Map::new(),
    };
    permissions.insert("allow".to_owned(), json!(allow));
    permissions.insert("deny".to_owned(), json!(deny));
    root.insert("permissions".to_owned(), Value::Object(permissions));
    if let Some(model) = &profile.model {
        root.insert("model".to_owned(), json!(model));
    }
    if let Some(attribution) = profile
        .settings
        .as_ref()
        .and_then(|s| s.attribution.as_ref())
    {
        root.insert("attribution".to_owned(), json!(attribution));
    }
    let mut out = serde_json::to_vec_pretty(&Value::Object(root)).unwrap_or_default();
    out.push(b'\n');
    out
}

fn item_path(item: &CatalogItem) -> Option<PathBuf> {
    match item.kind() {
        CatalogKind::Skill => Some(PathBuf::from(format!(
            "{SKILLS_DIR}/{}/{SKILL_FILE}",
            item.name()
        ))),
        CatalogKind::Subagent => Some(PathBuf::from(format!("{AGENTS_DIR}/{}.md", item.name()))),
        CatalogKind::Context => Some(PathBuf::from(format!("{JOB_CTX_DIR}/{}.md", item.name()))),
        CatalogKind::Tool => None,
    }
}

const SUBAGENT_KEYS: [&str; 4] = ["name", "description", "color", "tools"];
const SCALAR_FORBIDDEN: &str = "#&*!|>{}[]\"'`";
const SCALAR_FIRST_FORBIDDEN: &str = "-?:,%@";

/// A YAML plain scalar on one line, narrowed to printable ASCII. `ns-plain-first` excludes the
/// indicators `- ? : , [ ] { } # & * ! | > ' " % @` and the backtick; `ns-plain-char` excludes
/// `: ` and ` #`. This also refuses every flow, quote, anchor, alias, tag and block-scalar
/// indicator anywhere in the value, a leading or trailing space, and a trailing colon.
fn plain_scalar(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return false;
    };
    value.chars().all(|c| matches!(c, ' '..='~'))
        && !value.starts_with(' ')
        && !value.ends_with([' ', ':'])
        && !value.contains(": ")
        && !SCALAR_FIRST_FORBIDDEN.contains(first)
        && !value.chars().any(|c| SCALAR_FORBIDDEN.contains(c))
}

fn tool_name(entry: &str) -> bool {
    !entry.is_empty()
        && entry
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn tool_denied(entry: &str) -> bool {
    floor::FLOOR_DENY
        .iter()
        .any(|deny| deny.eq_ignore_ascii_case(entry))
}

fn fence_candidate(body: &str) -> bool {
    body.trim_start().starts_with("---")
}

/// Whether a subagent body stays inside the Floor. The claude runner parses the frontmatter as
/// YAML, so only a strict subset is accepted and everything else is refused. The body must start
/// with `---\n`, then hold one line per key, each `key: value` with the key one of
/// [`SUBAGENT_KEYS`] at most once and the value a [`plain_scalar`], then a `---\n` line that no
/// further `---` line follows. No CR, tab, NUL, indentation, blank line or second document start can occur in that region, so no
/// line break YAML knows (CR, NEL, U+2028, U+2029) hides a key. `tools` is a comma-separated
/// list of tool names, none in the Floor deny set. A body with no frontmatter is accepted only
/// when it has no BOM and its first non-whitespace line does not start with `---`.
fn subagent_within_floor(body: &str) -> bool {
    let Some(rest) = body.strip_prefix("---\n") else {
        return !body.starts_with('\u{feff}') && !fence_candidate(body);
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut consumed = 0;
    for raw in rest.split_inclusive('\n') {
        let Some(line) = raw.strip_suffix('\n') else {
            return false;
        };
        if line == "---" {
            let after = &rest[consumed + raw.len()..];
            return !seen.is_empty() && !after.starts_with("---");
        }
        consumed += raw.len();
        let Some((key, value)) = line.split_once(": ") else {
            return false;
        };
        if !SUBAGENT_KEYS.contains(&key) || seen.contains(&key) || !plain_scalar(value) {
            return false;
        }
        if key == "tools"
            && value
                .split(',')
                .map(str::trim)
                .any(|entry| !tool_name(entry) || tool_denied(entry))
        {
            return false;
        }
        seen.push(key);
    }
    false
}

fn catalog_tools(items: &[CatalogItem]) -> Result<Vec<ToolSpec>, ApplyError> {
    items
        .iter()
        .filter(|item| item.kind() == CatalogKind::Tool)
        .map(|item| ToolSpec::new(item.name(), item.body()).map_err(|_| ApplyError::Tool))
        .collect()
}

fn plan_error(err: PlanError) -> ApplyError {
    match err {
        PlanError::Path(
            LocalPathRefusal::CaseCollision
            | LocalPathRefusal::NormalizationCollision
            | LocalPathRefusal::Duplicate,
        ) => ApplyError::Collision,
        PlanError::Path(_) => ApplyError::Path,
        PlanError::ComposedTooLarge => ApplyError::Bundle(BundleError::TooLarge),
        _ => ApplyError::Plan,
    }
}

fn overlay(
    default: &Bundle,
    profile: &Profile,
    items: &[CatalogItem],
    settings: Vec<u8>,
    instructions: &Instructions,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, ApplyError> {
    if profile
        .context_files
        .iter()
        .any(|file| file.path.chars().any(char::is_whitespace))
    {
        return Err(ApplyError::ImportPath);
    }
    let taken: BTreeSet<String> = default
        .files()
        .keys()
        .map(|path| path.to_string_lossy().to_lowercase())
        .collect();
    let subagents = profile
        .subagents
        .iter()
        .map(fleet_core::Subagent::body)
        .chain(
            items
                .iter()
                .filter(|i| i.kind() == CatalogKind::Subagent)
                .map(CatalogItem::body),
        );
    for body in subagents {
        if !subagent_within_floor(body) {
            return Err(ApplyError::Subagent);
        }
    }
    for path in items.iter().filter_map(item_path) {
        if taken.contains(&path.to_string_lossy().to_lowercase()) {
            return Err(ApplyError::DefaultPath);
        }
    }
    let default_md = default
        .files()
        .get(std::path::Path::new(CLAUDE_MD))
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .unwrap_or_default();
    let legacy: Vec<(String, &str)> = items
        .iter()
        .filter(|i| i.kind() == CatalogKind::Context)
        .map(|i| (format!("{}.md", i.name()), i.body()))
        .collect();
    let context: Vec<(&str, &str)> = profile
        .context_files
        .iter()
        .map(|file| (file.path.as_str(), file.text.as_str()))
        .chain(legacy.iter().map(|(path, body)| (path.as_str(), *body)))
        .collect();
    let composed = compose(
        instructions.layers.platform(),
        profile.platform_layer,
        profile.claude_md.as_deref().unwrap_or(&default_md),
        instructions.layers.box_layer(),
        JOB_CTX_DIR,
        &context,
    )
    .map_err(|_| ApplyError::Bundle(BundleError::TooLarge))?;
    let plan = apply_plan(&PlanInput {
        kind: TargetKind::JobBundle {
            runner: instructions.runner,
        },
        profile,
        target: &TargetSnapshot::default(),
        owned: &Owned::default(),
        trust: Trust::Trusted,
        composed: Some(&composed),
        legacy: items,
    })
    .map_err(plan_error)?;
    let mut files: BTreeMap<PathBuf, Vec<u8>> = default
        .files()
        .iter()
        .map(|(path, data)| (path.clone(), data.clone()))
        .collect();
    files.insert(PathBuf::from(SETTINGS), settings);
    for write in plan.writes {
        for file in write.files {
            files.insert(PathBuf::from(file.path), file.bytes);
        }
    }
    Ok(files)
}

/// Lays `profile` over `default` and derives the argv pieces and the prompt for `job_prompt`.
///
/// The files come from the core apply plan for a [`TargetKind::JobBundle`]: `CLAUDE.md` is the
/// [`compose`] text of the Profile text, or the default bundle's when absent, followed by one
/// `@.claude/ctx/<path>` line per context file. Context files land at `.claude/ctx/<path>`,
/// skill files at `skills/<name>/<path>` and inline subagents at `agents/<name>.md`, all inside
/// the bundle root. `settings.json` is generated here: permissions from [`floor::apply`], the
/// Profile model and attribution. Rules in `settings.permissions` join `allow` and `deny` before
/// the Floor. A Profile with no allow rules left after the Floor drops its own keeps the default
/// bundle's allow list, which includes bare `Bash`.
///
/// The plan runs with [`Trust::Trusted`], so `@` imports outside the bundle in Profile text
/// land as written. Every path passes the strict path guard, which also refuses case-fold and
/// NFC collisions and Windows device names. The returned [`Applied`] carries no permission
/// mode: the runner adds `dontAsk` itself. Skill discovery under `CLAUDE_CONFIG_DIR` and the
/// relative `@.claude/ctx` import are unverified against a live `claude`.
///
/// # Errors
///
/// Returns [`ApplyError`] when two paths collide, the path guard refuses a path, a context path
/// holds whitespace, an inline subagent loosens the Floor, or [`Bundle::from_files`] rejects
/// the files.
pub fn apply_profile(
    profile: &Profile,
    default: &Bundle,
    ceilings: &BoxCeilings,
    job_prompt: &str,
) -> Result<Applied, ApplyError> {
    apply_effective(profile, &[], default, ceilings, job_prompt)
}

/// Lays `profile` and the frozen effective set `items` over `default`.
///
/// `items` is the set the server froze at submit; it is applied as given and never resolved
/// again. A skill lands at `skills/<name>/SKILL.md`, a subagent at `agents/<name>.md` and a
/// context item at `.claude/ctx/<name>.md` with an `@` import line in `CLAUDE.md`, each with the
/// item body as the file text. A tool item joins [`Applied::tools`] as a pin. Item names have
/// the [`CatalogItem`] id shape, so no name holds a separator, dot, space or non-ASCII byte.
///
/// # Errors
///
/// Returns [`ApplyError`] as [`apply_profile`] does, [`ApplyError::DefaultPath`] when an item
/// would overwrite a default bundle file, [`ApplyError::Path`] for an item name the path guard
/// refuses, such as a Windows device name, [`ApplyError::Subagent`] for a subagent whose
/// frontmatter is not the strict allowlist of `name`, `description`, `color` and `tools`
/// plain-scalar lines, sets `model` (only the Profile model is checked against the box
/// allowlist), or lists a tool in [`floor::FLOOR_DENY`], and [`ApplyError::Tool`] for a
/// catalog tool that is not a valid registry pin or a tool pinned twice.
pub fn apply_effective(
    profile: &Profile,
    items: &[CatalogItem],
    default: &Bundle,
    ceilings: &BoxCeilings,
    job_prompt: &str,
) -> Result<Applied, ApplyError> {
    apply_layered(
        profile,
        items,
        default,
        ceilings,
        job_prompt,
        &Instructions::default(),
    )
}

/// Lays `profile` and `items` over `default` as [`apply_effective`] does, with `CLAUDE.md`
/// composed from the Platform layer, the Profile text and the Box layer of `instructions`.
///
/// The Platform layer applies only when it is present and the Profile toggle is on. A runner
/// other than claude also gets `AGENTS.md`: the Composed text with the context files inline,
/// where `CLAUDE.md` imports them with `@` lines.
///
/// With [`Profile::default`] and no items, the no-profile case, the Floor applies to the
/// bundle's own `allow` and `deny`, and every other `permissions` key of the bundle stays.
///
/// # Errors
///
/// Returns [`ApplyError`] as [`apply_effective`] does.
pub fn apply_layered(
    profile: &Profile,
    items: &[CatalogItem],
    default: &Bundle,
    ceilings: &BoxCeilings,
    job_prompt: &str,
    instructions: &Instructions,
) -> Result<Applied, ApplyError> {
    let mut tools = profile.tools.clone();
    tools.extend(catalog_tools(items)?);
    let mut names = BTreeSet::new();
    if !tools.iter().all(|tool| names.insert(tool.name())) {
        return Err(ApplyError::Tool);
    }
    let no_profile = *profile == Profile::default() && items.is_empty();
    let mut merged = profile.clone();
    if no_profile {
        merged.allow = default_permission(default, "allow");
        merged.deny = default_permission(default, "deny");
    }
    if let Some(perms) = profile
        .settings
        .as_ref()
        .and_then(|s| s.permissions.as_ref())
    {
        merged.allow.extend(perms.allow.iter().cloned());
        merged.deny.extend(perms.deny.iter().cloned());
    }
    let mut effective = floor::apply(&merged, ceilings);
    if effective.allow.is_empty() && !no_profile {
        effective.allow = default_allow(default);
    }
    let settings_allow = floor::with_floor_allow(&effective.allow);
    let settings = settings_json(
        default,
        profile,
        &settings_allow,
        &effective.deny,
        no_profile,
    );
    let bundle = Bundle::from_files(overlay(default, profile, items, settings, instructions)?)?;
    let mut argv = Vec::new();
    if let Some(model) = &effective.model {
        argv.extend(["--model".to_owned(), model.clone()]);
    }
    if !effective.allow.is_empty() {
        argv.push("--allowedTools".to_owned());
        argv.extend(effective.allow.iter().cloned());
    }
    argv.push("--disallowedTools".to_owned());
    argv.extend(effective.deny.iter().cloned());
    argv.extend([
        "--max-turns".to_owned(),
        effective.max_turns.to_string(),
        "--max-budget-usd".to_owned(),
        dollars(effective.max_budget_cents),
    ]);
    let template = profile.prompt_template.as_deref().unwrap_or(PLACEHOLDER);
    let prompt = format!(
        "{}{}",
        profile.prompt_prefix.as_deref().unwrap_or(""),
        template.replacen(PLACEHOLDER, job_prompt, 1)
    );
    Ok(Applied {
        bundle,
        argv,
        prompt,
        dropped_allows: effective.dropped_allows,
        permission_mode: effective.permission_mode,
        tools: sorted_tools(&tools),
    })
}

/// Why a Profile blob was refused. Every reason is a fixed message that starts with
/// `profile invalid:` and never echoes the blob, the name or the hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoadError {
    /// The blob could not be fetched from the server.
    Fetch,
    /// The reply names another Profile than the Job's `ProfileRef`.
    Mismatch,
    /// The hash in the Job's `ProfileRef` is not 64 lowercase hex characters.
    RefHash,
    /// The catalog snapshot holds an item the core rules refuse, other than a name or body.
    Catalog,
    /// The catalog snapshot holds more than
    /// [`MAX_BLOB_CATALOG_ITEMS`](fleet_core::profile::pull::MAX_BLOB_CATALOG_ITEMS) items or
    /// more than [`MAX_BLOB_CATALOG_BYTES`](fleet_core::profile::pull::MAX_BLOB_CATALOG_BYTES)
    /// content bytes.
    CatalogTooLarge,
    /// The catalog snapshot names one item id twice.
    CatalogDuplicate,
    /// An item digest differs from the digest of its fields.
    CatalogDigest,
    /// An item name is empty, over-long or outside the name shape.
    CatalogName,
    /// An item body is empty or over-long.
    CatalogBody,
    /// The blob is longer than
    /// [`MAX_PROFILE_JSON_BYTES`](fleet_core::profile::pull::MAX_PROFILE_JSON_BYTES).
    TooLarge,
    /// A `tools` entry names a tool outside the registry, has a version that is not an exact
    /// pin, or is not a `{name, version}` pair.
    ToolEntry,
    /// The blob is not Profile JSON.
    Malformed,
    /// The blob is not the canonical JSON of its Profile.
    NotCanonical,
    /// The Profile hash differs from the hash in the Job's `ProfileRef`.
    HashMismatch,
    /// The shared validator refused the Profile.
    Invalid(ProfileInvalid),
    /// The Profile model is outside the box allowlist, [`floor::MODEL_DENIED_REASON`].
    ModelDenied,
    /// The Profile holds tools and the server did not stamp them granted,
    /// [`floor::TOOLS_DENIED_REASON`].
    ToolsNotGranted,
    /// The Profile could not be laid over the bundle.
    Apply(ApplyError),
    /// The instruction layers of the Job were refused.
    Layers(LayerRefusal),
}

const TOOL_ENTRY_REASON: &str =
    "profile invalid: a profile tool is not in the registry or its version is not an exact pin";
const TOO_MANY_TOOLS_REASON: &str = "profile invalid: a profile holds too many tools";
const DUPLICATE_TOOL_REASON: &str = "profile invalid: a profile names a tool twice";

fn tool_entry_refused(content: &[u8]) -> bool {
    serde_json::from_slice::<Value>(content)
        .ok()
        .and_then(|v| v.get("tools").and_then(|t| t.as_array().cloned()))
        .is_some_and(|entries| {
            entries
                .into_iter()
                .any(|e| serde_json::from_value::<ToolSpec>(e).is_err())
        })
}

fn invalid_reason(err: ProfileInvalid) -> &'static str {
    match err {
        ProfileInvalid::TooManyEntries => "profile invalid: profile holds too many files",
        ProfileInvalid::TotalTooLarge => "profile invalid: profile text is too large",
        ProfileInvalid::FileTooLarge => "profile invalid: a profile file is too large",
        ProfileInvalid::NulByte => "profile invalid: profile text holds a NUL byte",
        ProfileInvalid::Model => "profile invalid: profile model name is not allowed",
        ProfileInvalid::MaxTurns => "profile invalid: profile max_turns is out of range",
        ProfileInvalid::Budget => "profile invalid: profile max_budget_usd is out of range",
        ProfileInvalid::Path => "profile invalid: a profile path or skill name is not allowed",
        ProfileInvalid::Duplicate => "profile invalid: a profile path or skill name is repeated",
        ProfileInvalid::Template => "profile invalid: profile prompt_template is not allowed",
        ProfileInvalid::Rule => "profile invalid: a profile permission rule is not allowed",
        ProfileInvalid::McpRule => "profile invalid: a profile permission rule names an MCP tool",
        ProfileInvalid::CredentialPath => {
            "profile invalid: a profile path or rule references a credential location"
        }
        ProfileInvalid::EnvName => "profile invalid: a profile env flag name is not allowed",
        ProfileInvalid::ModelMismatch => {
            "profile invalid: profile settings.model differs from model"
        }
        ProfileInvalid::SecretLike => "profile invalid: profile text looks like a secret",
        ProfileInvalid::TooManyTools => TOO_MANY_TOOLS_REASON,
        ProfileInvalid::DuplicateTool => DUPLICATE_TOOL_REASON,
        _ => "profile invalid: profile failed validation",
    }
}

impl LoadError {
    /// The fixed reason a failed Job reports.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Fetch => "profile invalid: profile could not be fetched",
            Self::Mismatch => "profile invalid: server sent another profile than the job names",
            Self::RefHash => "profile invalid: job profile hash is malformed",
            Self::Catalog => "profile invalid: the catalog snapshot is not valid",
            Self::CatalogTooLarge => "profile invalid: the catalog snapshot is too large",
            Self::CatalogDuplicate => "profile invalid: the catalog snapshot repeats an item id",
            Self::CatalogDigest => "profile invalid: a catalog item digest does not match",
            Self::CatalogName => "profile invalid: a catalog item name is not allowed",
            Self::CatalogBody => "profile invalid: a catalog item body is not allowed",
            Self::TooLarge => "profile invalid: profile blob is too large",
            Self::ToolEntry => TOOL_ENTRY_REASON,
            Self::Malformed => "profile invalid: profile blob is not profile JSON",
            Self::NotCanonical => "profile invalid: profile blob is not canonical",
            Self::HashMismatch => "profile invalid: profile hash does not match the job",
            Self::Invalid(err) => invalid_reason(*err),
            Self::ModelDenied => floor::MODEL_DENIED_REASON,
            Self::ToolsNotGranted => floor::TOOLS_DENIED_REASON,
            Self::Apply(ApplyError::Collision) => {
                "profile invalid: profile paths collide when compared without case"
            }
            Self::Apply(ApplyError::ImportPath) => {
                "profile invalid: profile context file path holds whitespace"
            }
            Self::Apply(ApplyError::Path) => invalid_reason(ProfileInvalid::Path),
            Self::Apply(_) => "profile invalid: profile could not be laid over the bundle",
            Self::Layers(refusal) => refusal.reason(),
        }
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for LoadError {}

impl LoadError {
    /// Maps a refused [`pull`] to the load error whose reason fleetd reports.
    ///
    /// `content` is the blob the source read, empty when none arrived. A blob the pull calls
    /// malformed is [`LoadError::ToolEntry`] when its `tools` list holds an entry outside the
    /// registry. A path the strict guard refuses keeps the reason the validator or the overlay
    /// gave it: a case or normalization collision is [`ApplyError::Collision`], a repeat is
    /// [`ProfileInvalid::Duplicate`], a credential location is
    /// [`ProfileInvalid::CredentialPath`] and any other refusal is [`ProfileInvalid::Path`].
    #[must_use]
    pub fn from_pull(err: PullError, content: &[u8]) -> Self {
        match err {
            PullError::NotFound
            | PullError::PermissionDenied
            | PullError::Unavailable
            | PullError::Read => Self::Fetch,
            PullError::TooLarge => Self::TooLarge,
            PullError::RefHash => Self::RefHash,
            PullError::Malformed if tool_entry_refused(content) => Self::ToolEntry,
            PullError::Malformed => Self::Malformed,
            PullError::NotCanonical => Self::NotCanonical,
            PullError::HashMismatch => Self::HashMismatch,
            PullError::PinMismatch => Self::Mismatch,
            PullError::Invalid(invalid) => Self::Invalid(invalid),
            PullError::Path(
                LocalPathRefusal::CaseCollision | LocalPathRefusal::NormalizationCollision,
            ) => Self::Apply(ApplyError::Collision),
            PullError::Path(LocalPathRefusal::Duplicate) => {
                Self::Invalid(ProfileInvalid::Duplicate)
            }
            PullError::Path(LocalPathRefusal::Credential) => {
                Self::Invalid(ProfileInvalid::CredentialPath)
            }
            PullError::Path(_) => Self::Invalid(ProfileInvalid::Path),
            PullError::CatalogTooLarge => Self::CatalogTooLarge,
            PullError::CatalogDuplicate => Self::CatalogDuplicate,
            PullError::CatalogDigest => Self::CatalogDigest,
            PullError::CatalogName => Self::CatalogName,
            PullError::CatalogBody => Self::CatalogBody,
            _ => Self::Catalog,
        }
    }
}

/// The pin a Job's `ProfileRef` names.
#[must_use]
pub fn job_pin(reference: &ProfileRef) -> ProfilePin {
    ProfilePin {
        name: reference.name.clone(),
        version: reference.version,
        hash: reference.hash.clone(),
    }
}

/// The [`SourceError`] of a failed `GetProfileBlob` call.
///
/// `NOT_FOUND` and `PERMISSION_DENIED` keep their meaning; every other code is
/// [`SourceError::Unavailable`].
#[must_use]
pub fn source_error(status: &Status) -> SourceError {
    match status.code() {
        Code::NotFound => SourceError::NotFound,
        Code::PermissionDenied => SourceError::PermissionDenied,
        _ => SourceError::Unavailable,
    }
}

/// Turns a `GetProfileBlob` reply into what a [`ProfileSource`] returns.
///
/// A wire kind the core does not know becomes a [`SnapshotItem`] without a kind, which the
/// pull refuses as [`PullError::Catalog`].
///
/// # Errors
///
/// Returns [`SourceError::NotFound`] for a reply that names no Profile.
pub fn fetched(reply: GetProfileBlobReply) -> Result<Fetched<Cursor<Vec<u8>>>, SourceError> {
    let reference = reply.profile.ok_or(SourceError::NotFound)?;
    let snapshot = reply
        .catalog
        .into_iter()
        .map(|raw| SnapshotItem {
            kind: catalog_kind_from_wire(raw.kind).ok(),
            id: raw.id,
            name: raw.name,
            content: raw.content,
            digest: raw.digest,
            admin_enabled: raw.admin_enabled,
        })
        .collect();
    Ok(Fetched {
        pin: ProfilePin {
            name: reference.name,
            version: reference.version,
            hash: reference.hash,
        },
        body: Cursor::new(reply.content),
        snapshot,
    })
}

fn effective_items(profile: &Profile, snapshot: &[CatalogEntry]) -> Vec<CatalogItem> {
    let mut kept = Vec::new();
    for entry in snapshot {
        let item = entry.item();
        let off = profile.selection.ids().any(|id| id == item.id());
        if entry.enabled() && !off {
            kept.push(item.clone());
        }
    }
    kept.sort_by(|a, b| (a.kind(), a.name(), a.id()).cmp(&(b.kind(), b.name(), b.id())));
    kept
}

/// Lays a Profile the core [`pull`] verified over `default` with [`apply_effective`].
///
/// The legacy snapshot in `pulled` is the effective set frozen at submit and is applied as
/// sent. An item that is not admin-enabled or that the Profile selection switched off is left
/// out again here, so a snapshot cannot carry one in. A tool item needs the tools stamp like a
/// Profile tool.
///
/// `tools_granted` is the Job's `profile_tools_granted`. A Profile with tools and `false` is
/// refused with [`LoadError::ToolsNotGranted`] before the model check, the overlay or any
/// install. Then `allowlist` re-checks the Profile model with [`floor::check_model`] before the
/// overlay is built, so a refused model leaves no bundle, argv or prompt behind (ADR-0054).
///
/// # Errors
///
/// Returns [`LoadError::ToolsNotGranted`] for unstamped tools, [`LoadError::ModelDenied`] for
/// a model outside `allowlist` and [`LoadError::Apply`] when the overlay fails.
pub fn apply_pulled(
    pulled: &Pulled,
    default: &Bundle,
    ceilings: &BoxCeilings,
    allowlist: Option<&ModelAllowlist>,
    tools_granted: bool,
    job_prompt: &str,
    instructions: &Instructions,
) -> Result<Applied, LoadError> {
    let profile = &pulled.profile;
    let items = effective_items(profile, &pulled.snapshot);
    let has_tools =
        !profile.tools.is_empty() || items.iter().any(|item| item.kind() == CatalogKind::Tool);
    floor::check_tools_stamp(has_tools, tools_granted).map_err(|_| {
        tracing::warn!("profile tools carry no server stamp");
        LoadError::ToolsNotGranted
    })?;
    floor::check_model(allowlist, profile.model.as_deref()).map_err(|denied| {
        tracing::warn!(
            model = denied.model(),
            "profile model is outside the box allowlist"
        );
        LoadError::ModelDenied
    })?;
    apply_layered(profile, &items, default, ceilings, job_prompt, instructions)
        .map_err(LoadError::Apply)
}

struct Reply<'a>(&'a GetProfileBlobReply);

impl ProfileSource for Reply<'_> {
    type Body = Cursor<Vec<u8>>;

    fn fetch(&self) -> impl Future<Output = Result<Fetched<Self::Body>, SourceError>> + Send {
        std::future::ready(fetched(self.0.clone()))
    }
}

fn settle<F: Future>(future: F) -> Option<F::Output> {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(out) => Some(out),
        Poll::Pending => None,
    }
}

/// Verifies a blob `reply` the caller already holds against the Job's `expected` reference
/// with the core [`pull`], then lays it over `default` with [`apply_pulled`].
///
/// The pull refuses a malformed pin hash, a blob over the cap, bytes that are not the
/// canonical JSON of a Profile or that hash to another value, a reply that names another
/// Profile than `expected`, a Profile the shared validator or the strict path guard refuses,
/// and a legacy snapshot that fails its caps, ids or digests. [`LoadError::from_pull`] keeps
/// the reason fleetd reported before the pull moved to the core.
///
/// The pull runs over the reply in hand and must finish on its first poll. A pull that
/// returns `Pending` there maps to [`LoadError::Fetch`].
///
/// # Errors
///
/// Returns the [`LoadError`] of the first check that fails, and [`LoadError::Fetch`] when the
/// pull returns `Pending`.
pub fn load_stamped(
    expected: &ProfileRef,
    reply: &GetProfileBlobReply,
    default: &Bundle,
    ceilings: &BoxCeilings,
    allowlist: Option<&ModelAllowlist>,
    tools_granted: bool,
    job_prompt: &str,
) -> Result<Applied, LoadError> {
    let pin = job_pin(expected);
    let pulled = settle(pull(&Reply(reply), Some(&pin), SnapshotPolicy::Verify))
        .ok_or(LoadError::Fetch)?
        .map_err(|err| LoadError::from_pull(err, &reply.content))?;
    apply_pulled(
        &pulled,
        default,
        ceilings,
        allowlist,
        tools_granted,
        job_prompt,
        &Instructions::default(),
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use fleet_core::profile::pull::{
        MAX_BLOB_CATALOG_BYTES, MAX_BLOB_CATALOG_ITEMS, verify_snapshot,
    };
    use fleet_core::{ContextFile, Skill, Subagent};
    use fleet_proto::v1;

    use super::*;

    fn validated_catalog(wire: &[v1::CatalogItem]) -> Result<Vec<CatalogEntry>, LoadError> {
        let reply = GetProfileBlobReply {
            profile: Some(ProfileRef::default()),
            content: Vec::new(),
            catalog: wire.to_vec(),
        };
        let snapshot = fetched(reply)
            .map_err(|err| LoadError::from_pull(err.into(), &[]))?
            .snapshot;
        verify_snapshot(&snapshot).map_err(|err| LoadError::from_pull(err, &[]))
    }

    macro_rules! maps {
        ($($name:ident: $err:expr, $content:expr => $want:expr;)*) => {
            $(
                #[test]
                fn $name() {
                    assert_eq!(LoadError::from_pull($err, $content), $want);
                }
            )*
        };
    }

    maps! {
        pull_not_found_is_fetch: PullError::NotFound, b"" => LoadError::Fetch;
        pull_permission_denied_is_fetch: PullError::PermissionDenied, b"" => LoadError::Fetch;
        pull_unavailable_is_fetch: PullError::Unavailable, b"" => LoadError::Fetch;
        pull_read_is_fetch: PullError::Read, b"" => LoadError::Fetch;
        pull_normalization_collision_is_apply_collision:
            PullError::Path(LocalPathRefusal::NormalizationCollision), b""
            => LoadError::Apply(ApplyError::Collision);
        pull_duplicate_path_is_invalid_duplicate:
            PullError::Path(LocalPathRefusal::Duplicate), b""
            => LoadError::Invalid(ProfileInvalid::Duplicate);
        pull_credential_path_is_invalid_credential_path:
            PullError::Path(LocalPathRefusal::Credential), b""
            => LoadError::Invalid(ProfileInvalid::CredentialPath);
        pull_leading_dot_path_is_invalid_path:
            PullError::Path(LocalPathRefusal::LeadingDot), b""
            => LoadError::Invalid(ProfileInvalid::Path);
    }

    #[test]
    fn grpc_codes_map_to_source_errors() {
        for (code, want) in [
            (Code::NotFound, SourceError::NotFound),
            (Code::PermissionDenied, SourceError::PermissionDenied),
            (Code::Unavailable, SourceError::Unavailable),
            (Code::Unimplemented, SourceError::Unavailable),
        ] {
            assert_eq!(source_error(&Status::new(code, "x")), want, "{code:?}");
        }
    }

    #[test]
    fn a_context_path_with_a_leading_dot_is_refused_at_the_pull() {
        let profile = Profile {
            context_files: vec![file(".github/x.md", "x")],
            ..Profile::default()
        };
        let (reference, reply) = blob(&profile);
        assert_eq!(
            loaded(&reference, &reply),
            Err(LoadError::Invalid(ProfileInvalid::Path))
        );
    }

    #[test]
    fn a_windows_device_name_only_the_strict_guard_refuses_fails_the_load() {
        let profile = Profile {
            context_files: vec![file("notes/CON.md", "x")],
            ..Profile::default()
        };
        let (reference, reply) = blob(&profile);
        assert_eq!(
            loaded(&reference, &reply),
            Err(LoadError::Invalid(ProfileInvalid::Path))
        );
    }

    fn stamped(
        reference: &ProfileRef,
        reply: &GetProfileBlobReply,
        granted: bool,
    ) -> Result<Applied, LoadError> {
        load_stamped(
            reference,
            reply,
            &Bundle::default(),
            &ceilings(),
            None,
            granted,
            "fix it",
        )
    }

    fn ceilings() -> BoxCeilings {
        BoxCeilings {
            default_max_turns: 30,
            max_turns: 50,
            default_max_budget_cents: 500,
            max_budget_cents: 1000,
        }
    }

    fn file(path: &str, text: &str) -> ContextFile {
        ContextFile {
            path: path.to_owned(),
            text: text.to_owned(),
        }
    }

    fn run(profile: &Profile) -> Result<Applied, ApplyError> {
        apply_profile(profile, &Bundle::default(), &ceilings(), "fix it")
    }

    fn body(applied: &Applied, path: &str) -> Option<String> {
        applied
            .bundle
            .files()
            .get(Path::new(path))
            .map(|raw| String::from_utf8_lossy(raw).into_owned())
    }

    fn full() -> Profile {
        Profile {
            claude_md: Some("be brief".to_owned()),
            context_files: vec![file("a/x.md", "X"), file("y.md", "Y")],
            prompt_prefix: Some("PRE ".to_owned()),
            prompt_template: Some("do: {prompt}!".to_owned()),
            skills: vec![Skill {
                name: "lint".to_owned(),
                files: vec![file("SKILL.md", "S"), file("ref/r.md", "R")],
            }],
            allow: vec!["Read".to_owned(), "Bash(git push*)".to_owned()],
            deny: vec!["Bash(rm *)".to_owned()],
            model: Some("opus".to_owned()),
            max_turns: Some(900),
            max_budget_usd: Some(250),
            ..Profile::default()
        }
    }

    #[test]
    fn argv_and_prompt_match_the_spec() -> Result<(), ApplyError> {
        let applied = run(&full())?;
        let mut want: Vec<String> = ["--model", "opus", "--allowedTools", "Read"]
            .map(str::to_owned)
            .to_vec();
        want.push("--disallowedTools".to_owned());
        want.extend(floor::FLOOR_DENY.iter().map(|d| (*d).to_owned()));
        want.push("Bash(rm *)".to_owned());
        want.extend(["--max-turns", "50", "--max-budget-usd", "2.50"].map(str::to_owned));
        assert_eq!(applied.argv, want);
        assert_eq!(applied.prompt, "PRE do: fix it!");
        assert_eq!(applied.dropped_allows, vec!["Bash(git push*)".to_owned()]);
        Ok(())
    }

    #[test]
    fn the_job_prompt_is_substituted_once_and_not_rescanned() -> Result<(), ApplyError> {
        let profile = Profile {
            prompt_template: Some("{prompt}".to_owned()),
            ..Profile::default()
        };
        let applied = apply_profile(
            &profile,
            &Bundle::default(),
            &ceilings(),
            "{prompt}{prompt}",
        )?;
        assert_eq!(applied.prompt, "{prompt}{prompt}");
        Ok(())
    }

    #[test]
    fn the_bundle_sha_differs_from_the_default() -> Result<(), ApplyError> {
        let default = Bundle::default().sha256();
        assert_ne!(run(&full())?.bundle.sha256(), default);
        assert_ne!(run(&Profile::default())?.bundle.sha256(), default);
        Ok(())
    }

    #[test]
    fn context_and_skill_files_land_under_their_roots() -> Result<(), ApplyError> {
        let applied = run(&full())?;
        assert_eq!(body(&applied, ".claude/ctx/a/x.md").as_deref(), Some("X"));
        assert_eq!(body(&applied, ".claude/ctx/y.md").as_deref(), Some("Y"));
        assert_eq!(body(&applied, "skills/lint/SKILL.md").as_deref(), Some("S"));
        assert_eq!(body(&applied, "skills/lint/ref/r.md").as_deref(), Some("R"));
        Ok(())
    }

    #[test]
    fn settings_allow_always_holds_the_floor_allow_with_or_without_a_profile_allow()
    -> Result<(), ApplyError> {
        for profile in [
            Profile::default(),
            full(),
            Profile {
                allow: vec!["Bash(fleetd fetch *)".to_owned(), "Edit".to_owned()],
                ..Profile::default()
            },
        ] {
            let applied = run(&profile)?;
            let raw = body(&applied, "settings.json").unwrap_or_default();
            let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            let allow = value["permissions"]["allow"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert_eq!(
                allow
                    .iter()
                    .filter(|entry| **entry == json!("Bash(fleetd fetch *)"))
                    .count(),
                1
            );
            assert!(!allow.contains(&json!("Edit")));
        }
        let defaults = body(&run(&Profile::default())?, "settings.json").unwrap_or_default();
        assert!(defaults.contains("\"Glob\""));
        Ok(())
    }

    #[test]
    fn no_profile_allow_keeps_the_default_allow_list() -> Result<(), ApplyError> {
        let applied = run(&Profile::default())?;
        assert!(
            applied
                .argv
                .windows(2)
                .any(|w| w == ["--allowedTools", "Read"])
        );
        Ok(())
    }

    #[test]
    fn the_broker_allow_is_in_settings_only_never_in_the_allowed_tools_argv()
    -> Result<(), ApplyError> {
        for profile in [
            Profile::default(),
            Profile {
                allow: vec!["Read".to_owned(), "Bash(gh *)".to_owned()],
                ..Profile::default()
            },
        ] {
            let applied = run(&profile)?;
            assert!(applied.argv.iter().all(|arg| !arg.contains("broker")));
            let raw = body(&applied, "settings.json").unwrap_or_default();
            let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            assert!(
                value["permissions"]["allow"]
                    .as_array()
                    .is_some_and(|allow| allow.contains(&json!("Bash(fleetd broker *)")))
            );
            let deny = value["permissions"]["deny"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(deny.contains(&json!("Bash(git push *)")));
            assert!(deny.contains(&json!("Bash(gh *)")));
        }
        Ok(())
    }

    #[test]
    fn a_no_profile_bundle_allow_only_the_floor_covers_keeps_the_floor_allow_alone()
    -> Result<(), ApplyError> {
        let default =
            Bundle::from_files([(SETTINGS, br#"{"permissions":{"allow":["Edit"]}}"#.to_vec())])?;
        let applied = apply_profile(&Profile::default(), &default, &ceilings(), "fix it")?;
        let raw = body(&applied, SETTINGS).unwrap_or_default();
        let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let want: Vec<Value> = floor::FLOOR_ALLOW.iter().map(|a| json!(a)).collect();
        assert_eq!(value["permissions"]["allow"], Value::Array(want));
        assert!(!applied.argv.iter().any(|arg| arg == "--allowedTools"));
        assert_eq!(applied.dropped_allows, vec!["Edit".to_owned()]);
        Ok(())
    }

    #[test]
    fn dropped_allows_have_no_repeats() -> Result<(), ApplyError> {
        let profile = Profile {
            allow: vec!["Edit".to_owned(), "Edit".to_owned()],
            ..Profile::default()
        };
        assert_eq!(run(&profile)?.dropped_allows, vec!["Edit".to_owned()]);
        Ok(())
    }

    #[test]
    fn bundle_caps_still_apply() {
        let profile = Profile {
            context_files: (0..70).map(|i| file(&format!("f{i}.md"), "x")).collect(),
            ..Profile::default()
        };
        assert_eq!(run(&profile), Err(ApplyError::Bundle(BundleError::TooMany)));
    }

    fn blob(profile: &Profile) -> (ProfileRef, GetProfileBlobReply) {
        let reference = ProfileRef {
            name: "p".to_owned(),
            version: 1,
            hash: profile.hash().to_string(),
        };
        let reply = GetProfileBlobReply {
            profile: Some(reference.clone()),
            content: profile.canonical_json(),
            catalog: Vec::new(),
        };
        (reference, reply)
    }

    fn loaded(reference: &ProfileRef, reply: &GetProfileBlobReply) -> Result<Applied, LoadError> {
        stamped(reference, reply, true)
    }

    fn loaded_with(
        reference: &ProfileRef,
        reply: &GetProfileBlobReply,
        allowlist: Option<&ModelAllowlist>,
    ) -> Result<Applied, LoadError> {
        load_stamped(
            reference,
            reply,
            &Bundle::default(),
            &ceilings(),
            allowlist,
            true,
            "fix it",
        )
    }

    fn allow(entries: &[&str]) -> ModelAllowlist {
        ModelAllowlist::new(entries.iter().copied()).unwrap_or_else(|e| panic!("{e}"))
    }

    fn with_model(model: &str) -> Profile {
        Profile {
            model: Some(model.to_owned()),
            ..Profile::default()
        }
    }

    #[test]
    fn no_box_allowlist_trusts_the_server() -> Result<(), LoadError> {
        let (reference, reply) = blob(&with_model("claude-haiku-4-5"));
        loaded_with(&reference, &reply, None)?;
        loaded(&reference, &reply)?;
        Ok(())
    }

    #[test]
    fn a_profile_without_a_model_passes_a_box_allowlist() -> Result<(), LoadError> {
        let (reference, reply) = blob(&Profile::default());
        let list = allow(&["claude-opus-4-1"]);
        let applied = loaded_with(&reference, &reply, Some(&list))?;
        assert!(!applied.argv.iter().any(|a| a == "--model"));
        Ok(())
    }

    #[test]
    fn a_blob_that_matches_its_ref_is_applied_with_the_floor_last() -> Result<(), LoadError> {
        let (reference, reply) = blob(&full());
        let applied = loaded(&reference, &reply)?;
        assert_eq!(applied.permission_mode, floor::PERMISSION_MODE);
        assert_eq!(applied.prompt, "PRE do: fix it!");
        assert_eq!(applied.dropped_allows, vec!["Bash(git push*)".to_owned()]);
        assert!(applied.argv.windows(2).any(|w| w == ["--max-turns", "50"]));
        Ok(())
    }

    #[test]
    fn a_flipped_byte_never_applies() {
        let (reference, reply) = blob(&full());
        for at in 0..reply.content.len() {
            let mut tampered = reply.clone();
            tampered.content[at] ^= 1;
            assert!(loaded(&reference, &tampered).is_err(), "byte {at}");
        }
    }

    fn tool_profile(tools: &[(&str, &str)]) -> Profile {
        Profile {
            model: Some("opus".to_owned()),
            tools: tools
                .iter()
                .map(|(n, v)| ToolSpec::new(n, v).expect("spec"))
                .collect(),
            ..Profile::default()
        }
    }

    fn tool_blob(tools_json: &str) -> (ProfileRef, GetProfileBlobReply) {
        let content = format!("{{\"model\":\"opus\",\"tools\":{tools_json}}}").into_bytes();
        let reference = ProfileRef {
            name: "p".to_owned(),
            version: 1,
            hash: "0".repeat(64),
        };
        let reply = GetProfileBlobReply {
            profile: Some(reference.clone()),
            content,
            catalog: Vec::new(),
        };
        (reference, reply)
    }

    fn pairs(applied: &Applied) -> Vec<(String, String)> {
        applied
            .tools
            .iter()
            .map(|t| {
                (
                    t.name().as_str().to_owned(),
                    t.version().as_str().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn a_profile_with_tools_surfaces_the_validated_list() -> Result<(), LoadError> {
        let profile = tool_profile(&[("node", "20.11.1"), ("jq", "1.7.1")]);
        let (reference, reply) = blob(&profile);
        let applied = loaded(&reference, &reply)?;
        assert_eq!(
            pairs(&applied),
            vec![
                ("node".to_owned(), "20.11.1".to_owned()),
                ("jq".to_owned(), "1.7.1".to_owned())
            ]
        );
        Ok(())
    }

    #[test]
    fn no_tools_load_with_or_without_the_stamp() -> Result<(), LoadError> {
        let (reference, reply) = blob(&full());
        assert_eq!(
            stamped(&reference, &reply, false)?.tools,
            Vec::<ToolSpec>::new()
        );
        assert_eq!(
            stamped(&reference, &reply, true)?.tools,
            Vec::<ToolSpec>::new()
        );
        Ok(())
    }

    #[test]
    fn a_profile_without_tools_has_an_empty_list() -> Result<(), LoadError> {
        let (reference, reply) = blob(&full());
        assert_eq!(loaded(&reference, &reply)?.tools, Vec::<ToolSpec>::new());
        Ok(())
    }

    #[test]
    fn tools_never_reach_the_settings_or_the_overlay() -> Result<(), LoadError> {
        let plain = Profile {
            model: Some("opus".to_owned()),
            ..Profile::default()
        };
        let with = tool_profile(&[("node", "20.11.1")]);
        let (r1, b1) = blob(&plain);
        let (r2, b2) = blob(&with);
        let a = loaded(&r1, &b1)?;
        let b = loaded(&r2, &b2)?;
        assert_eq!(a.bundle, b.bundle);
        assert_eq!(a.argv, b.argv);
        assert_eq!(a.prompt, b.prompt);
        assert_eq!(
            body(&a, ".claude/settings.json"),
            body(&b, ".claude/settings.json")
        );
        for raw in b.bundle.files().values() {
            assert!(!String::from_utf8_lossy(raw).contains("20.11.1"));
        }
        Ok(())
    }

    #[test]
    fn a_hostile_tool_entry_is_a_fixed_error() {
        let long = "1".repeat(300);
        let over_name = "n".repeat(300);
        let versions = [
            "",
            "latest",
            "1/2",
            "1..2",
            "1\\u0000",
            "1\\n",
            "1.0\\u00e9",
            "1 ",
            "v1",
            "x",
            &long,
        ];
        let names = [
            "",
            "emacs",
            "NODE",
            "Node",
            "no/de",
            "..",
            "node\\u0000",
            "node\\n",
            "n\\u00f6de",
            &over_name,
        ];
        let mut rows: Vec<String> = Vec::new();
        for v in versions {
            rows.push(format!(r#"[{{"name":"node","version":"{v}"}}]"#));
        }
        for n in names {
            rows.push(format!(r#"[{{"name":"{n}","version":"1.0.0"}}]"#));
        }
        rows.push(r#"[{"name":"node"}]"#.to_owned());
        rows.push(r#"[{"name":"node","version":"1","x":1}]"#.to_owned());
        rows.push(r#"[{"name":"node","version":1}]"#.to_owned());
        for row in rows {
            let (reference, reply) = tool_blob(&row);
            assert_eq!(
                loaded(&reference, &reply),
                Err(LoadError::ToolEntry),
                "{row}"
            );
        }
        assert_eq!(
            LoadError::ToolEntry.reason(),
            "profile invalid: a profile tool is not in the registry or its version is not an exact pin"
        );
    }

    #[test]
    fn duplicate_and_excess_tools_are_fixed_errors() {
        let dup = tool_profile(&[("node", "20.11.1"), ("node", "18.0.0")]);
        let (reference, reply) = blob(&dup);
        assert_eq!(
            loaded(&reference, &reply),
            Err(LoadError::Invalid(ProfileInvalid::DuplicateTool))
        );
        assert_eq!(
            LoadError::Invalid(ProfileInvalid::DuplicateTool).reason(),
            "profile invalid: a profile names a tool twice"
        );
        let names = fleet_core::tools::ToolName::ALL;
        let many = Profile {
            tools: (0..=fleet_core::MAX_TOOLS)
                .map(|i| ToolSpec::new(names[i % names.len()].as_str(), "1.0.0").expect("spec"))
                .collect(),
            ..Profile::default()
        };
        let (reference, reply) = blob(&many);
        assert_eq!(
            loaded(&reference, &reply),
            Err(LoadError::Invalid(ProfileInvalid::TooManyTools))
        );
        assert_eq!(
            LoadError::Invalid(ProfileInvalid::TooManyTools).reason(),
            "profile invalid: a profile holds too many tools"
        );
    }

    fn wire(kind: i32, id: &str, name: &str, content: &str, enabled: bool) -> v1::CatalogItem {
        v1::CatalogItem {
            id: id.to_owned(),
            kind,
            name: name.to_owned(),
            content: content.to_owned(),
            digest: digest_of(kind, id, name, content),
            admin_enabled: enabled,
        }
    }

    fn digest_of(kind: i32, id: &str, name: &str, content: &str) -> Vec<u8> {
        catalog_kind_from_wire(kind)
            .ok()
            .and_then(|k| CatalogItem::new(k, id, name, content).ok())
            .map(|item| item.digest().to_vec())
            .unwrap_or_default()
    }

    const SKILL: i32 = v1::CatalogKind::Skill as i32;
    const SUBAGENT: i32 = v1::CatalogKind::Subagent as i32;
    const TOOL: i32 = v1::CatalogKind::Tool as i32;
    const CONTEXT: i32 = v1::CatalogKind::Context as i32;

    fn with_catalog(
        profile: &Profile,
        catalog: Vec<v1::CatalogItem>,
        granted: bool,
    ) -> Result<Applied, LoadError> {
        let (reference, mut reply) = blob(profile);
        reply.catalog = catalog;
        stamped(&reference, &reply, granted)
    }

    #[test]
    fn a_context_item_after_profile_context_files_keeps_import_order() -> Result<(), LoadError> {
        let profile = Profile {
            claude_md: Some("base".to_owned()),
            context_files: vec![file("y.md", "Y")],
            ..Profile::default()
        };
        let applied = with_catalog(
            &profile,
            vec![wire(CONTEXT, "c1", "rules", "C", true)],
            true,
        )?;
        assert_eq!(
            body(&applied, "CLAUDE.md").as_deref(),
            Some("base\n@.claude/ctx/y.md\n@.claude/ctx/rules.md\n")
        );
        let only = with_catalog(
            &Profile {
                claude_md: Some("base".to_owned()),
                ..Profile::default()
            },
            vec![wire(CONTEXT, "c1", "rules", "C", true)],
            true,
        )?;
        assert_eq!(
            body(&only, "CLAUDE.md").as_deref(),
            Some("base\n@.claude/ctx/rules.md\n")
        );
        Ok(())
    }

    fn hostile_names() -> Vec<String> {
        [
            "",
            "a\r",
            "a\r\nb",
            "a\nb",
            "a\u{85}b",
            "a\u{2028}b",
            "a\\b",
            "a/b",
            "../x",
            "..",
            ".",
            "a\0b",
            " a",
            "a b",
            "a\tb",
            "caf\u{e9}",
            "\u{ff41}",
            "Abc",
            "ABC",
            "a.b",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([String::from_utf8(vec![b'a'; 65]).unwrap_or_default()])
        .collect()
    }

    #[test]
    fn hostile_item_names_and_ids_fail_closed() {
        for kind in [SKILL, SUBAGENT, CONTEXT, TOOL] {
            for raw in hostile_names() {
                let by_name = vec![wire(kind, "ok", &raw, "1.0.0", true)];
                assert_eq!(
                    with_catalog(&Profile::default(), by_name, true).err(),
                    Some(LoadError::CatalogName),
                    "name {raw:?} kind {kind}"
                );
                let by_id = vec![wire(kind, &raw, "jq", "1.0.0", true)];
                assert_eq!(
                    with_catalog(&Profile::default(), by_id, true).err(),
                    Some(LoadError::Catalog),
                    "id {raw:?} kind {kind}"
                );
            }
        }
    }

    #[test]
    fn a_bad_kind_body_tool_or_repeated_id_fails_closed() {
        let cases = [
            vec![wire(0, "a", "a", "x", true)],
            vec![wire(9, "a", "a", "x", true)],
            vec![wire(TOOL, "a", "jq", "latest", true)],
            vec![wire(TOOL, "a", "not-a-tool", "1.0.0", true)],
        ];
        for catalog in cases {
            assert_eq!(
                with_catalog(&Profile::default(), catalog, true).err(),
                Some(LoadError::Catalog)
            );
        }
        assert_eq!(
            with_catalog(
                &Profile::default(),
                vec![wire(SKILL, "a", "a", "", true)],
                true
            )
            .err(),
            Some(LoadError::CatalogBody)
        );
        assert_eq!(
            LoadError::Catalog.reason(),
            "profile invalid: the catalog snapshot is not valid"
        );
    }

    fn skills(count: usize) -> Vec<v1::CatalogItem> {
        (0..count)
            .map(|n| wire(SKILL, &format!("s{n}"), &format!("n{n}"), "x", true))
            .collect()
    }

    #[test]
    fn a_catalog_at_the_item_cap_loads() -> Result<(), LoadError> {
        let entries = validated_catalog(&skills(MAX_BLOB_CATALOG_ITEMS))?;
        assert_eq!(entries.len(), MAX_BLOB_CATALOG_ITEMS);
        assert_eq!(entries[0].item().id().as_str(), "s0");
        Ok(())
    }

    #[test]
    fn a_catalog_one_item_over_the_cap_is_refused() {
        assert_eq!(
            validated_catalog(&skills(MAX_BLOB_CATALOG_ITEMS + 1)).err(),
            Some(LoadError::CatalogTooLarge)
        );
        assert_eq!(
            with_catalog(
                &Profile::default(),
                skills(MAX_BLOB_CATALOG_ITEMS + 1),
                true
            )
            .err(),
            Some(LoadError::CatalogTooLarge)
        );
    }

    #[test]
    fn a_catalog_at_the_byte_cap_loads_and_one_byte_over_is_refused() -> Result<(), LoadError> {
        let per = MAX_BLOB_CATALOG_BYTES / 16;
        let at: Vec<_> = (0..16)
            .map(|n| {
                wire(
                    SKILL,
                    &format!("s{n}"),
                    &format!("n{n}"),
                    &"x".repeat(per),
                    true,
                )
            })
            .collect();
        validated_catalog(&at)?;
        let mut over = at;
        over[0] = wire(SKILL, "s0", "n0", &"x".repeat(per + 1), true);
        assert_eq!(
            validated_catalog(&over).err(),
            Some(LoadError::CatalogTooLarge)
        );
        Ok(())
    }

    #[test]
    fn a_repeated_id_is_refused_with_its_own_reason() {
        let twice = vec![
            wire(SKILL, "a", "one", "x", true),
            wire(SKILL, "a", "two", "x", true),
        ];
        let mixed = vec![
            wire(SKILL, "a", "one", "x", false),
            wire(SKILL, "a", "two", "x", true),
        ];
        assert_eq!(
            with_catalog(&Profile::default(), mixed, true).err(),
            Some(LoadError::CatalogDuplicate)
        );
        assert_eq!(
            validated_catalog(&twice).err(),
            Some(LoadError::CatalogDuplicate)
        );
        assert_eq!(
            LoadError::CatalogDuplicate.reason(),
            "profile invalid: the catalog snapshot repeats an item id"
        );
    }

    #[test]
    fn a_name_at_the_limit_loads_and_one_byte_over_is_refused() -> Result<(), LoadError> {
        let at = "a".repeat(fleet_core::catalog::MAX_NAME_BYTES);
        validated_catalog(&[wire(SKILL, "a", &at, "x", true)])?;
        let over = "a".repeat(fleet_core::catalog::MAX_NAME_BYTES + 1);
        assert_eq!(
            validated_catalog(&[wire(SKILL, "a", &over, "x", true)]).err(),
            Some(LoadError::CatalogName)
        );
        assert_eq!(
            LoadError::CatalogName.reason(),
            "profile invalid: a catalog item name is not allowed"
        );
        Ok(())
    }

    #[test]
    fn hostile_names_get_the_name_reason() {
        for raw in hostile_names() {
            assert_eq!(
                validated_catalog(&[wire(SKILL, "a", &raw, "x", true)]).err(),
                Some(LoadError::CatalogName),
                "name {raw:?}"
            );
        }
    }

    #[test]
    fn a_body_at_the_limit_loads_and_one_byte_over_is_refused() -> Result<(), LoadError> {
        let at = "x".repeat(fleet_core::catalog::MAX_BODY_BYTES);
        validated_catalog(&[wire(SKILL, "a", "one", &at, true)])?;
        let over = "x".repeat(fleet_core::catalog::MAX_BODY_BYTES + 1);
        assert_eq!(
            validated_catalog(&[wire(SKILL, "a", "one", &over, true)]).err(),
            Some(LoadError::CatalogBody)
        );
        assert_eq!(
            validated_catalog(&[wire(SKILL, "a", "one", "", true)]).err(),
            Some(LoadError::CatalogBody)
        );
        assert_eq!(
            LoadError::CatalogBody.reason(),
            "profile invalid: a catalog item body is not allowed"
        );
        Ok(())
    }

    #[test]
    fn item_paths_collide_with_profile_paths_without_case() {
        let profile = Profile {
            context_files: vec![file("rules.md", "Y")],
            ..Profile::default()
        };
        assert_eq!(
            with_catalog(&profile, vec![wire(CONTEXT, "c", "rules", "C", true)], true).err(),
            Some(LoadError::Apply(ApplyError::Collision))
        );
        let skills = Profile {
            skills: vec![Skill {
                name: "lint".to_owned(),
                files: vec![file("SKILL.md", "S")],
            }],
            ..Profile::default()
        };
        assert_eq!(
            with_catalog(&skills, vec![wire(SKILL, "s", "lint", "C", true)], true).err(),
            Some(LoadError::Apply(ApplyError::Collision))
        );
    }

    #[test]
    fn catalog_tools_need_the_stamp_and_never_repeat_a_pin() {
        let tool = vec![wire(TOOL, "t", "jq", "1.7.1", true)];
        assert_eq!(
            with_catalog(&Profile::default(), tool.clone(), false).err(),
            Some(LoadError::ToolsNotGranted)
        );
        let off = vec![wire(TOOL, "t", "jq", "1.7.1", false)];
        assert!(with_catalog(&Profile::default(), off, false).is_ok());
        let pinned = Profile {
            tools: vec![ToolSpec::new("jq", "1.7.1").unwrap_or_else(|e| panic!("{e}"))],
            ..Profile::default()
        };
        assert_eq!(
            with_catalog(&pinned, tool, true).err(),
            Some(LoadError::Apply(ApplyError::Tool))
        );
        let forward = vec![
            wire(TOOL, "t2", "node", "20.11.1", true),
            wire(TOOL, "t1", "jq", "1.7.1", true),
        ];
        let mut backward = forward.clone();
        backward.reverse();
        let a = with_catalog(&Profile::default(), forward, true).map(|a| a.tools);
        let b = with_catalog(&Profile::default(), backward, true).map(|a| a.tools);
        assert_eq!(a.as_ref().map(Vec::len), Ok(2));
        assert_eq!(a, b);
    }

    #[test]
    fn an_empty_catalog_changes_nothing() -> Result<(), LoadError> {
        let plain = with_catalog(&full(), Vec::new(), false)?;
        let (reference, reply) = blob(&full());
        assert_eq!(plain, loaded(&reference, &reply)?);
        assert_eq!(
            plain
                .bundle
                .files()
                .keys()
                .filter(|p| p.starts_with("agents"))
                .count(),
            0
        );
        Ok(())
    }

    #[test]
    fn an_inline_subagent_lands_in_the_agents_directory() -> Result<(), ApplyError> {
        let profile = Profile {
            subagents: vec![
                Subagent::new("review", "---\nname: review\n---\nrev")
                    .map_err(|_| ApplyError::Subagent)?,
            ],
            ..Profile::default()
        };
        assert_eq!(
            body(&run(&profile)?, "agents/review.md").as_deref(),
            Some("---\nname: review\n---\nrev")
        );
        Ok(())
    }

    #[test]
    fn an_outside_import_in_profile_text_lands_as_today() -> Result<(), ApplyError> {
        let profile = Profile {
            claude_md: Some("see @~/notes.md and @../up.md".to_owned()),
            context_files: vec![file("y.md", "read @/etc/hosts")],
            ..Profile::default()
        };
        let applied = run(&profile)?;
        assert_eq!(
            body(&applied, "CLAUDE.md").as_deref(),
            Some("see @~/notes.md and @../up.md\n@.claude/ctx/y.md\n")
        );
        assert_eq!(
            body(&applied, ".claude/ctx/y.md").as_deref(),
            Some("read @/etc/hosts")
        );
        Ok(())
    }

    #[test]
    fn each_plan_refusal_maps_to_its_apply_error() {
        for (err, want) in [
            (
                PlanError::Path(LocalPathRefusal::CaseCollision),
                ApplyError::Collision,
            ),
            (
                PlanError::Path(LocalPathRefusal::NormalizationCollision),
                ApplyError::Collision,
            ),
            (
                PlanError::Path(LocalPathRefusal::Duplicate),
                ApplyError::Collision,
            ),
            (
                PlanError::Path(LocalPathRefusal::WindowsReserved),
                ApplyError::Path,
            ),
            (PlanError::KindMismatch, ApplyError::Plan),
        ] {
            assert_eq!(plan_error(err), want, "{err:?}");
        }
    }
}
