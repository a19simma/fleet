//! Ask specs, outcomes, states and caps (ADR-0101).
//!
//! A job submits an [`AskSpec`] as canonical JSON. [`AskSpec::from_json`] is the one boundary:
//! it filters every job-supplied string through [`crate::text`] (ADR-0063), checks every cap and
//! cross-reference, and refuses with an [`AskError`] whose message is fixed and never echoes the
//! input. The spec types are `#[non_exhaustive]`, so outside this crate a value comes only from
//! the constructor. Performs no IO.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Redactor;
use crate::image_meta::ImageHash;
use crate::text::{self, Cap};

/// Whether Ask images are accepted. Wave 1 is text only: an image reference is refused.
pub const IMAGES_ENABLED: bool = false;

/// Largest spec JSON, in bytes. The Job socket frame cap is 64 KiB (ADR-0039), so the channel lane checks the escaped form.
pub const MAX_SPEC_JSON_BYTES: usize = 48 * 1024;

/// Largest outcome JSON, in bytes.
pub const MAX_OUTCOME_JSON_BYTES: usize = 32 * 1024;

/// Longest key, in bytes.
pub const MAX_KEY_BYTES: usize = 32;

/// Most chars of a decision question.
pub const MAX_QUESTION_CHARS: usize = 500;

/// Most chars of a decision's `why`.
pub const MAX_WHY_CHARS: usize = 2000;

/// Fewest options a decision holds.
pub const MIN_OPTIONS: usize = 2;

/// Most options a decision holds.
pub const MAX_OPTIONS: usize = 5;

/// Most chars of an option label.
pub const MAX_LABEL_CHARS: usize = 80;

/// Most chars of an option detail.
pub const MAX_DETAIL_CHARS: usize = 1000;

/// Most chars of an option consequence.
pub const MAX_CONSEQUENCE_CHARS: usize = 1000;

/// Most chars of a plan summary.
pub const MAX_SUMMARY_CHARS: usize = 1000;

/// Most steps in a plan.
pub const MAX_STEPS: usize = 30;

/// Most chars of a step title.
pub const MAX_STEP_TITLE_CHARS: usize = 120;

/// Most chars of a step detail.
pub const MAX_STEP_DETAIL_CHARS: usize = 2000;

/// Most files a step names.
pub const MAX_STEP_FILES: usize = 20;

/// Most chars of a file path a step names.
pub const MAX_FILE_CHARS: usize = 200;

/// Most steps one step depends on.
pub const MAX_DEPENDS_ON: usize = 8;

/// Most prose sections in a plan.
pub const MAX_SECTIONS: usize = 10;

/// Most chars of a prose section.
pub const MAX_SECTION_CHARS: usize = 4000;

/// Most risks in a plan.
pub const MAX_RISKS: usize = 20;

/// Most chars of a risk.
pub const MAX_RISK_CHARS: usize = 500;

/// Most decisions embedded in a plan.
pub const MAX_OPEN_DECISIONS: usize = 5;

/// Most step keys one embedded decision affects.
pub const MAX_AFFECTS_STEPS: usize = 30;

/// Most bytes of a plan file path.
pub const MAX_PLAN_FILE_BYTES: usize = 512;

/// Longest image alt text, in chars.
pub const MAX_ALT_CHARS: usize = 200;

/// Most chars of a user note on a pick or a decision answer.
pub const MAX_NOTE_CHARS: usize = 500;

/// Most chars of reroll feedback.
pub const MAX_FEEDBACK_CHARS: usize = 1000;

/// Most chars of a steer text.
pub const MAX_STEER_CHARS: usize = 2000;

/// Most chars of a step edit instruction.
pub const MAX_EDIT_CHARS: usize = 1000;

/// Most chars of a reject reason.
pub const MAX_REJECT_REASON_CHARS: usize = 200;

/// Most rerolls of one Ask. A cap of 3 means three rerolls.
pub const MAX_REROLLS: u32 = 3;

/// Most open Asks of one Job.
pub const MAX_OPEN_ASKS_PER_JOB: usize = 3;

/// Most Asks of one Job over its lifetime.
pub const MAX_ASKS_PER_JOB: usize = 20;

/// Most open Asks of one User.
pub const MAX_OPEN_ASKS_PER_USER: usize = 50;

/// Fewest seconds between two submits of one Job.
pub const MIN_SUBMIT_INTERVAL_S: u32 = 10;

/// Fewest seconds an Ask lives.
pub const MIN_TTL_S: u32 = 60;

/// Default seconds a decision lives: 30 minutes.
pub const DEFAULT_DECISION_TTL_S: u32 = 30 * 60;

/// Default seconds a plan lives: 2 hours.
pub const DEFAULT_PLAN_TTL_S: u32 = 2 * 60 * 60;

/// Most seconds any Ask lives: 4 hours.
pub const MAX_TTL_S: u32 = 4 * 60 * 60;

/// Longest `wait_s` of one `PollAsk`.
pub const MAX_POLL_WAIT_S: u32 = 25;

/// Longest idempotency key, in bytes.
pub const MAX_IDEMPOTENCY_KEY_BYTES: usize = 64;

/// Why a spec or an outcome is refused. Every message is fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AskError {
    /// The JSON is over its byte cap.
    TooLarge,
    /// The JSON does not parse into the expected shape.
    Malformed,
    /// A required text is empty after filtering.
    Empty(&'static str),
    /// A text is over its cap.
    TooLong(&'static str),
    /// A list is outside its size bounds.
    Count(&'static str),
    /// A key is outside `[a-z0-9][a-z0-9_-]{0,31}`.
    BadKey(&'static str),
    /// Two entries of one list share a key.
    DuplicateKey(&'static str),
    /// A reference names a key that is not in the spec.
    UnknownKey(&'static str),
    /// A step depends on itself or on a later step.
    BadDependency,
    /// An image reference arrived while images are off.
    ImagesDisabled,
    /// An alt text is empty or reads as a file name.
    BadAlt,
    /// An image hash is not 64 lowercase hex digits.
    BadHash,
    /// The outcome does not fit the spec's kind.
    WrongKind,
    /// The server alone makes this outcome.
    ServerOnly,
}

impl fmt::Display for AskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("ask json is too large"),
            Self::Malformed => f.write_str("ask json is malformed"),
            Self::Empty(field) => write!(f, "{field} is empty"),
            Self::TooLong(field) => write!(f, "{field} is too long"),
            Self::Count(field) => write!(f, "{field} has too few or too many entries"),
            Self::BadKey(field) => write!(f, "{field} is not a valid key"),
            Self::DuplicateKey(field) => write!(f, "{field} repeats a key"),
            Self::UnknownKey(field) => write!(f, "{field} names an unknown key"),
            Self::BadDependency => f.write_str("a step depends on itself or a later step"),
            Self::ImagesDisabled => f.write_str("ask images are not accepted"),
            Self::BadAlt => f.write_str("alt text is empty or a file name"),
            Self::BadHash => f.write_str("image hash is malformed"),
            Self::WrongKind => f.write_str("outcome does not fit the ask kind"),
            Self::ServerOnly => f.write_str("outcome is set by the server"),
        }
    }
}

impl std::error::Error for AskError {}

/// The kind of an Ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AskKind {
    /// Options to choose from.
    Decision,
    /// A plan to approve, steer or reject.
    Plan,
}

impl AskKind {
    /// The stored name of the kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Plan => "plan",
        }
    }

    /// Parses a stored name. Any other string yields `None`.
    pub fn parse(raw: &str) -> Option<Self> {
        [Self::Decision, Self::Plan]
            .into_iter()
            .find(|kind| kind.as_str() == raw)
    }

    /// Seconds an Ask of this kind lives when the job names no time.
    pub const fn default_ttl_s(self) -> u32 {
        match self {
            Self::Decision => DEFAULT_DECISION_TTL_S,
            Self::Plan => DEFAULT_PLAN_TTL_S,
        }
    }

    /// The seconds an Ask lives: the request clamped to [`MIN_TTL_S`] and [`MAX_TTL_S`], or the
    /// kind's default when the request is `None` or zero.
    pub fn ttl_s(self, requested: Option<u32>) -> u32 {
        match requested {
            Some(secs) if secs > 0 => secs.clamp(MIN_TTL_S, MAX_TTL_S),
            _ => self.default_ttl_s(),
        }
    }
}

/// The state of an Ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AskState {
    /// Waiting for an answer. The phone shows only these.
    Open,
    /// Waiting for the job to submit version `n + 1`.
    Rerolling,
    /// The user picked, approved or steered.
    Answered,
    /// The user dismissed a decision or rejected a plan.
    Dismissed,
    /// The time to live passed.
    Expired,
    /// The Job ended or went `LOST`.
    Cancelled,
}

impl AskState {
    /// Every state.
    pub const ALL: [Self; 6] = [
        Self::Open,
        Self::Rerolling,
        Self::Answered,
        Self::Dismissed,
        Self::Expired,
        Self::Cancelled,
    ];

    /// The stored name of the state.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Rerolling => "rerolling",
            Self::Answered => "answered",
            Self::Dismissed => "dismissed",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parses a stored name. Any other string yields `None`.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == raw)
    }

    /// Whether the state ends the Ask. An expired plan may still be reopened
    /// ([`Self::can_reopen`]).
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Open | Self::Rerolling)
    }

    /// Whether the Ask may move from this state to `next`, not counting a reopen.
    pub const fn can_become(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Open,
                Self::Answered
                    | Self::Rerolling
                    | Self::Dismissed
                    | Self::Expired
                    | Self::Cancelled
            ) | (
                Self::Rerolling,
                Self::Open | Self::Expired | Self::Cancelled
            )
        )
    }

    /// Whether `Reopen` applies: an expired plan, while rerolls remain. The move is to
    /// [`Self::Rerolling`] and counts as one reroll.
    pub const fn can_reopen(self, kind: AskKind, reroll_count: u32) -> bool {
        matches!((self, kind), (Self::Expired, AskKind::Plan)) && reroll_count < MAX_REROLLS
    }
}

/// Whether an Ask with `reroll_count` rerolls may take another.
pub const fn reroll_allowed(reroll_count: u32) -> bool {
    reroll_count < MAX_REROLLS
}

/// A key naming an option, a step or a decision: `[a-z0-9][a-z0-9_-]{0,31}`.
///
/// An agent reuses a key across versions of one Ask for an unchanged thing, so the phone can
/// diff steps and carry decision answers over a reroll.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct AskKey(String);

impl AskKey {
    /// Validates a key. `field` names the place for the error.
    ///
    /// # Errors
    ///
    /// Returns [`AskError::BadKey`] for any other shape.
    pub fn new(raw: &str, field: &'static str) -> Result<Self, AskError> {
        let mut bytes = raw.bytes();
        let first = bytes.next().ok_or(AskError::BadKey(field))?;
        let ok = raw.len() <= MAX_KEY_BYTES
            && (first.is_ascii_lowercase() || first.is_ascii_digit())
            && bytes
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        if ok {
            Ok(Self(raw.to_owned()))
        } else {
            Err(AskError::BadKey(field))
        }
    }

    /// The key as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AskKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An image on an option or a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ImageRef {
    /// Content address of the stored image.
    pub hash: ImageHash,
    /// What the image shows, 1 to 200 chars.
    pub alt: String,
}

/// One option of a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct DecisionOption {
    /// Key, unique in the decision.
    pub key: AskKey,
    /// Short name.
    pub label: String,
    /// What the option is.
    pub detail: String,
    /// What follows if it is chosen.
    pub consequence: String,
    /// An optional image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageRef>,
}

/// A decision: a question with two to five options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct DecisionSpec {
    /// Stable key. Answers carry over a reroll when the key and the option keys match.
    pub key: AskKey,
    /// What the job needs decided.
    pub question: String,
    /// Why it arose now.
    pub why: String,
    /// Two to five options.
    pub options: Vec<DecisionOption>,
    /// The job's recommendation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_key: Option<AskKey>,
    /// The option taken if the Ask expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_key: Option<AskKey>,
    /// Requested seconds to live. The server clamps it with [`AskKind::ttl_s`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_s: Option<u32>,
}

/// How risky a plan step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    /// Easy to undo.
    Low,
    /// Needs care.
    Medium,
    /// Hard to undo or wide in effect.
    High,
}

/// One step of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PlanStep {
    /// Key, unique in the plan and reused across versions for an unchanged step.
    pub key: AskKey,
    /// Short name.
    pub title: String,
    /// What the step does.
    pub detail: String,
    /// Files the step touches.
    pub files: Vec<String>,
    /// Risk of the step.
    pub risk: Risk,
    /// Earlier steps this one needs.
    pub depends_on: Vec<AskKey>,
    /// An optional image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageRef>,
}

/// A decision embedded in a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct EmbeddedDecision {
    /// The decision.
    #[serde(flatten)]
    pub decision: DecisionSpec,
    /// Steps the decision changes.
    pub affects_step_keys: Vec<AskKey>,
}

/// A plan: steps, risks and embedded decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PlanSpec {
    /// Short overview.
    pub summary: String,
    /// One to 30 steps.
    pub steps: Vec<PlanStep>,
    /// Prose sections.
    pub sections: Vec<String>,
    /// Known risks.
    pub risks: Vec<String>,
    /// Decisions the user answers before approving.
    pub open_decisions: Vec<EmbeddedDecision>,
    /// The plan file path when the plan came through the `ExitPlanMode` hook.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_file: Option<String>,
    /// Requested seconds to live. The server clamps it with [`AskKind::ttl_s`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_s: Option<u32>,
}

/// A validated Ask spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
#[non_exhaustive]
pub enum AskSpec {
    /// A decision.
    Decision(DecisionSpec),
    /// A plan.
    Plan(PlanSpec),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageInput {
    hash: String,
    alt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionInput {
    key: String,
    label: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    consequence: String,
    image: Option<ImageInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionInput {
    key: String,
    question: String,
    #[serde(default)]
    why: String,
    options: Vec<OptionInput>,
    recommended_key: Option<String>,
    default_key: Option<String>,
    expires_in_s: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepInput {
    key: String,
    title: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    files: Vec<String>,
    risk: Risk,
    #[serde(default)]
    depends_on: Vec<String>,
    image: Option<ImageInput>,
}

struct EmbeddedInput {
    decision: DecisionInput,
    affects_step_keys: Vec<String>,
}

impl<'de> Deserialize<'de> for EmbeddedInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = serde_json::Map::deserialize(deserializer)?;
        let affects_step_keys = match map.remove("affects_step_keys") {
            Some(value) => serde_json::from_value(value).map_err(serde::de::Error::custom)?,
            None => Vec::new(),
        };
        let decision =
            serde_json::from_value(Value::Object(map)).map_err(serde::de::Error::custom)?;
        Ok(Self {
            decision,
            affects_step_keys,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanInput {
    summary: String,
    steps: Vec<StepInput>,
    #[serde(default)]
    sections: Vec<String>,
    #[serde(default)]
    risks: Vec<String>,
    #[serde(default)]
    open_decisions: Vec<EmbeddedInput>,
    plan_file: Option<String>,
    expires_in_s: Option<u32>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum SpecInput {
    Decision(DecisionInput),
    Plan(PlanInput),
}

const BLANK_FILLER_RANGES: &[(u32, u32)] = &[
    (0x34F, 0x34F),
    (0x115F, 0x1160),
    (0x17B4, 0x17B5),
    (0x3164, 0x3164),
    (0xFE00, 0xFE0F),
    (0xFFA0, 0xFFA0),
    (0xE0100, 0xE01EF),
];

fn is_blank_filler(c: char) -> bool {
    let code = u32::from(c);
    BLANK_FILLER_RANGES
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&code))
}

struct Clean<'a>(&'a Redactor);

impl Clean<'_> {
    fn line(&self, raw: &str, max: usize, field: &'static str) -> Result<String, AskError> {
        self.text(raw, max, field, false)
    }

    fn lines(&self, raw: &str, max: usize, field: &'static str) -> Result<String, AskError> {
        self.text(raw, max, field, true)
    }

    fn text(
        &self,
        raw: &str,
        max: usize,
        field: &'static str,
        keep_lines: bool,
    ) -> Result<String, AskError> {
        if raw.len() > max.saturating_mul(4) {
            return Err(AskError::TooLong(field));
        }
        let clean = if keep_lines {
            text::sanitise_lines(self.0, raw, Cap::Chars(max))
        } else {
            text::sanitise_text(self.0, raw, Cap::Chars(max))
        };
        if clean.cut {
            return Err(AskError::TooLong(field));
        }
        Ok(clean
            .text
            .chars()
            .filter(|c| !is_blank_filler(*c))
            .collect::<String>()
            .trim()
            .to_owned())
    }

    fn required(&self, raw: &str, max: usize, field: &'static str) -> Result<String, AskError> {
        let value = self.line(raw, max, field)?;
        if value.chars().all(|c| c == '\u{2800}' || c.is_whitespace()) {
            Err(AskError::Empty(field))
        } else {
            Ok(value)
        }
    }

    fn required_lines(
        &self,
        raw: &str,
        max: usize,
        field: &'static str,
    ) -> Result<String, AskError> {
        let value = self.lines(raw, max, field)?;
        if value.is_empty() {
            Err(AskError::Empty(field))
        } else {
            Ok(value)
        }
    }

    fn image(&self, input: Option<ImageInput>) -> Result<Option<ImageRef>, AskError> {
        let Some(input) = input else {
            return Ok(None);
        };
        if !IMAGES_ENABLED {
            return Err(AskError::ImagesDisabled);
        }
        let hash = ImageHash::parse(&input.hash).map_err(|_| AskError::BadHash)?;
        let alt = self.line(&input.alt, MAX_ALT_CHARS, "alt")?;
        if alt.is_empty() || looks_like_file_name(&alt) {
            return Err(AskError::BadAlt);
        }
        Ok(Some(ImageRef { hash, alt }))
    }
}

fn looks_like_file_name(alt: &str) -> bool {
    let lower = alt.to_ascii_lowercase();
    !lower.contains(char::is_whitespace)
        && [".png", ".jpg", ".jpeg", ".webp"]
            .iter()
            .any(|ext| lower.ends_with(ext))
}

fn keys<'a>(
    raw: impl IntoIterator<Item = &'a String>,
    field: &'static str,
) -> Result<Vec<AskKey>, AskError> {
    let keys = raw
        .into_iter()
        .map(|key| AskKey::new(key, field))
        .collect::<Result<Vec<_>, _>>()?;
    let unique: HashSet<&AskKey> = keys.iter().collect();
    if unique.len() == keys.len() {
        Ok(keys)
    } else {
        Err(AskError::DuplicateKey(field))
    }
}

fn known(set: &HashSet<&AskKey>, key: &AskKey, field: &'static str) -> Result<(), AskError> {
    if set.contains(key) {
        Ok(())
    } else {
        Err(AskError::UnknownKey(field))
    }
}

fn decision(clean: &Clean<'_>, input: DecisionInput) -> Result<DecisionSpec, AskError> {
    if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&input.options.len()) {
        return Err(AskError::Count("options"));
    }
    let key = AskKey::new(&input.key, "decision key")?;
    let question = clean.required(&input.question, MAX_QUESTION_CHARS, "question")?;
    let why = clean.lines(&input.why, MAX_WHY_CHARS, "why")?;
    let mut options = Vec::with_capacity(input.options.len());
    for option in input.options {
        options.push(DecisionOption {
            key: AskKey::new(&option.key, "option key")?,
            label: clean.required(&option.label, MAX_LABEL_CHARS, "label")?,
            detail: clean.lines(&option.detail, MAX_DETAIL_CHARS, "detail")?,
            consequence: clean.lines(&option.consequence, MAX_CONSEQUENCE_CHARS, "consequence")?,
            image: clean.image(option.image)?,
        });
    }
    let mut seen = HashSet::new();
    if !options.iter().all(|option| seen.insert(&option.key)) {
        return Err(AskError::DuplicateKey("options"));
    }
    let recommended_key = input
        .recommended_key
        .map(|raw| AskKey::new(&raw, "recommended key"))
        .transpose()?;
    let default_key = input
        .default_key
        .map(|raw| AskKey::new(&raw, "default key"))
        .transpose()?;
    for chosen in [&recommended_key, &default_key].into_iter().flatten() {
        known(&seen, chosen, "recommended or default key")?;
    }
    Ok(DecisionSpec {
        key,
        question,
        why,
        options,
        recommended_key,
        default_key,
        expires_in_s: input.expires_in_s,
    })
}

fn plan(clean: &Clean<'_>, input: PlanInput) -> Result<PlanSpec, AskError> {
    if !(1..=MAX_STEPS).contains(&input.steps.len()) {
        return Err(AskError::Count("steps"));
    }
    if input.sections.len() > MAX_SECTIONS {
        return Err(AskError::Count("sections"));
    }
    if input.risks.len() > MAX_RISKS {
        return Err(AskError::Count("risks"));
    }
    if input.open_decisions.len() > MAX_OPEN_DECISIONS {
        return Err(AskError::Count("open decisions"));
    }
    let summary = clean.required_lines(&input.summary, MAX_SUMMARY_CHARS, "summary")?;
    let mut steps: Vec<PlanStep> = Vec::with_capacity(input.steps.len());
    for step in input.steps {
        steps.push(plan_step(clean, step, &steps)?);
    }
    let step_keys: HashSet<&AskKey> = steps.iter().map(|step| &step.key).collect();
    let mut open_decisions = Vec::with_capacity(input.open_decisions.len());
    let mut decision_keys = HashSet::new();
    for embedded in input.open_decisions {
        if embedded.affects_step_keys.len() > MAX_AFFECTS_STEPS {
            return Err(AskError::Count("affects step keys"));
        }
        let affects_step_keys = keys(&embedded.affects_step_keys, "affects step keys")?;
        for key in &affects_step_keys {
            known(&step_keys, key, "affects step keys")?;
        }
        let decision = decision(clean, embedded.decision)?;
        if !decision_keys.insert(decision.key.clone()) {
            return Err(AskError::DuplicateKey("open decisions"));
        }
        open_decisions.push(EmbeddedDecision {
            decision,
            affects_step_keys,
        });
    }
    let sections = input
        .sections
        .iter()
        .map(|raw| clean.required_lines(raw, MAX_SECTION_CHARS, "section"))
        .collect::<Result<_, _>>()?;
    let risks = input
        .risks
        .iter()
        .map(|raw| clean.required(raw, MAX_RISK_CHARS, "risk"))
        .collect::<Result<_, _>>()?;
    let plan_file = input
        .plan_file
        .map(|raw| clean.required(&raw, MAX_PLAN_FILE_BYTES, "plan file"))
        .transpose()?;
    if plan_file
        .as_ref()
        .is_some_and(|path| path.len() > MAX_PLAN_FILE_BYTES)
    {
        return Err(AskError::TooLong("plan file"));
    }
    Ok(PlanSpec {
        summary,
        steps,
        sections,
        risks,
        open_decisions,
        plan_file,
        expires_in_s: input.expires_in_s,
    })
}

fn plan_step(
    clean: &Clean<'_>,
    input: StepInput,
    earlier: &[PlanStep],
) -> Result<PlanStep, AskError> {
    if input.files.len() > MAX_STEP_FILES {
        return Err(AskError::Count("files"));
    }
    if input.depends_on.len() > MAX_DEPENDS_ON {
        return Err(AskError::Count("depends on"));
    }
    let key = AskKey::new(&input.key, "step key")?;
    if earlier.iter().any(|step| step.key == key) {
        return Err(AskError::DuplicateKey("steps"));
    }
    let depends_on = keys(&input.depends_on, "depends on")?;
    let before: HashSet<&AskKey> = earlier.iter().map(|step| &step.key).collect();
    if depends_on.iter().any(|dep| !before.contains(dep)) {
        return Err(AskError::BadDependency);
    }
    let files = input
        .files
        .iter()
        .map(|raw| clean.required(raw, MAX_FILE_CHARS, "file"))
        .collect::<Result<_, _>>()?;
    Ok(PlanStep {
        key,
        title: clean.required(&input.title, MAX_STEP_TITLE_CHARS, "title")?,
        detail: clean.lines(&input.detail, MAX_STEP_DETAIL_CHARS, "step detail")?,
        files,
        risk: input.risk,
        depends_on,
        image: clean.image(input.image)?,
    })
}

impl AskSpec {
    /// Parses and validates a spec.
    ///
    /// Every string passes [`text::sanitise_text`] or [`text::sanitise_lines`] and is refused,
    /// never cut, when it exceeds its cap. Unknown JSON fields are refused.
    ///
    /// # Errors
    ///
    /// Returns an [`AskError`] for an oversize or malformed document, a missing, empty or
    /// over-long text, a list outside its bounds, a bad, repeated or unknown key, a step that
    /// depends on itself or a later step, and an image reference while [`IMAGES_ENABLED`] is
    /// false.
    pub fn from_json(bytes: &[u8], redactor: &Redactor) -> Result<Self, AskError> {
        if bytes.len() > MAX_SPEC_JSON_BYTES {
            return Err(AskError::TooLarge);
        }
        let input: SpecInput = serde_json::from_slice(bytes).map_err(|_| AskError::Malformed)?;
        let clean = Clean(redactor);
        match input {
            SpecInput::Decision(input) => decision(&clean, input).map(Self::Decision),
            SpecInput::Plan(input) => plan(&clean, input).map(Self::Plan),
        }
    }

    /// The kind of the spec.
    pub const fn kind(&self) -> AskKind {
        match self {
            Self::Decision(_) => AskKind::Decision,
            Self::Plan(_) => AskKind::Plan,
        }
    }

    /// The seconds the Ask lives, from the requested time and the kind.
    pub fn ttl_s(&self) -> u32 {
        let requested = match self {
            Self::Decision(spec) => spec.expires_in_s,
            Self::Plan(spec) => spec.expires_in_s,
        };
        self.kind().ttl_s(requested)
    }

    /// The canonical JSON of the validated spec: fixed field order, no whitespace. Parsing it
    /// again with [`Self::from_json`] yields an equal spec.
    ///
    /// # Errors
    ///
    /// Returns [`AskError::Malformed`] when serialisation fails, which a validated spec never
    /// does.
    pub fn to_canonical_json(&self) -> Result<Vec<u8>, AskError> {
        serde_json::to_vec(self).map_err(|_| AskError::Malformed)
    }

    /// Every image the spec references.
    pub fn images(&self) -> Vec<&ImageRef> {
        match self {
            Self::Decision(spec) => spec
                .options
                .iter()
                .filter_map(|option| option.image.as_ref())
                .collect(),
            Self::Plan(spec) => spec
                .steps
                .iter()
                .filter_map(|step| step.image.as_ref())
                .chain(spec.open_decisions.iter().flat_map(|embedded| {
                    embedded
                        .decision
                        .options
                        .iter()
                        .filter_map(|option| option.image.as_ref())
                }))
                .collect(),
        }
    }
}

/// What a user did to one step of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum StepAction {
    /// Keep the step as written.
    Keep,
    /// Skip the step.
    Skip,
    /// Do the step with an added instruction. The plan text is unchanged.
    Edit {
        /// The instruction.
        text: String,
    },
}

/// A user's change to one plan step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct StepEdit {
    /// The step.
    pub key: AskKey,
    /// What to do with it.
    #[serde(flatten)]
    pub action: StepAction,
}

/// A user's answer to a decision embedded in a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct DecisionAnswer {
    /// The embedded decision.
    pub decision_key: AskKey,
    /// The chosen option.
    pub key: AskKey,
    /// An optional note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// How an Ask ended or moved on. An outcome is data for the model, never a permission grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "lowercase")]
#[non_exhaustive]
pub enum Outcome {
    /// Decision: the user chose an option.
    Pick {
        /// The option.
        key: AskKey,
        /// An optional note.
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Decision or plan: the job must submit a new version.
    Reroll {
        /// Optional feedback for the next round.
        #[serde(skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    /// Decision: the job decides and records its assumption.
    Dismiss,
    /// Server only. Decision: the default option or none. Plan: never an approval.
    Expired {
        /// The default option of a decision that names one.
        #[serde(skip_serializing_if = "Option::is_none")]
        default_key: Option<AskKey>,
    },
    /// Plan: proceed.
    Approve,
    /// Plan: proceed with the user's changes.
    Steer {
        /// Optional overall instruction.
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// Per-step changes.
        step_edits: Vec<StepEdit>,
        /// Answers to the embedded decisions.
        decision_answers: Vec<DecisionAnswer>,
    },
    /// Plan: do not implement.
    Reject {
        /// Optional reason.
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

struct StepEditInput {
    key: String,
    action: ActionInput,
}

impl<'de> Deserialize<'de> for StepEditInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = serde_json::Map::deserialize(deserializer)?;
        let Some(Value::String(key)) = map.remove("key") else {
            return Err(serde::de::Error::custom("key"));
        };
        let action =
            serde_json::from_value(Value::Object(map)).map_err(serde::de::Error::custom)?;
        Ok(Self { key, action })
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum ActionInput {
    Keep {},
    Skip {},
    Edit { text: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerInput {
    decision_key: String,
    key: String,
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "lowercase")]
enum OutcomeInput {
    Pick {
        key: String,
        note: Option<String>,
    },
    Reroll {
        feedback: Option<String>,
    },
    Dismiss,
    Expired,
    Approve,
    Steer {
        text: Option<String>,
        #[serde(default)]
        step_edits: Vec<StepEditInput>,
        #[serde(default)]
        decision_answers: Vec<AnswerInput>,
    },
    Reject {
        reason: Option<String>,
    },
}

fn optional(
    clean: &Clean<'_>,
    raw: Option<String>,
    max: usize,
    field: &'static str,
) -> Result<Option<String>, AskError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value = clean.lines(&raw, max, field)?;
    Ok((!value.is_empty()).then_some(value))
}

fn pick_in(decision: &DecisionSpec, key: &str, field: &'static str) -> Result<AskKey, AskError> {
    let key = AskKey::new(key, field)?;
    if decision.options.iter().any(|option| option.key == key) {
        Ok(key)
    } else {
        Err(AskError::UnknownKey(field))
    }
}

impl Outcome {
    /// Parses and validates a user's outcome against the spec it answers.
    ///
    /// # Errors
    ///
    /// Returns an [`AskError`] for an oversize or malformed document, an outcome that does not
    /// fit the kind ([`AskError::WrongKind`]), `expired` ([`AskError::ServerOnly`]), an unknown,
    /// repeated or malformed key, and an over-long text.
    pub fn from_json(bytes: &[u8], spec: &AskSpec, redactor: &Redactor) -> Result<Self, AskError> {
        if bytes.len() > MAX_OUTCOME_JSON_BYTES {
            return Err(AskError::TooLarge);
        }
        let input: OutcomeInput = serde_json::from_slice(bytes).map_err(|_| AskError::Malformed)?;
        let clean = Clean(redactor);
        match (input, spec) {
            (OutcomeInput::Expired, _) => Err(AskError::ServerOnly),
            (OutcomeInput::Reroll { feedback }, _) => Ok(Self::Reroll {
                feedback: optional(&clean, feedback, MAX_FEEDBACK_CHARS, "feedback")?,
            }),
            (OutcomeInput::Pick { key, note }, AskSpec::Decision(decision)) => Ok(Self::Pick {
                key: pick_in(decision, &key, "pick")?,
                note: optional(&clean, note, MAX_NOTE_CHARS, "note")?,
            }),
            (OutcomeInput::Dismiss, AskSpec::Decision(_)) => Ok(Self::Dismiss),
            (OutcomeInput::Approve, AskSpec::Plan(_)) => Ok(Self::Approve),
            (OutcomeInput::Reject { reason }, AskSpec::Plan(_)) => Ok(Self::Reject {
                reason: optional(&clean, reason, MAX_REJECT_REASON_CHARS, "reason")?,
            }),
            (
                OutcomeInput::Steer {
                    text,
                    step_edits,
                    decision_answers,
                },
                AskSpec::Plan(plan),
            ) => steer(&clean, plan, text, step_edits, decision_answers),
            _ => Err(AskError::WrongKind),
        }
    }

    /// The outcome the server records when the time to live passes. A decision carries its
    /// default option. A plan never carries an approval.
    pub fn expired(spec: &AskSpec) -> Self {
        Self::Expired {
            default_key: match spec {
                AskSpec::Decision(decision) => decision.default_key.clone(),
                AskSpec::Plan(_) => None,
            },
        }
    }

    /// The stored name of the outcome.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Pick { .. } => "pick",
            Self::Reroll { .. } => "reroll",
            Self::Dismiss => "dismiss",
            Self::Expired { .. } => "expired",
            Self::Approve => "approve",
            Self::Steer { .. } => "steer",
            Self::Reject { .. } => "reject",
        }
    }

    /// The state an Ask takes when this outcome is recorded.
    pub const fn resulting_state(&self) -> AskState {
        match self {
            Self::Pick { .. } | Self::Approve | Self::Steer { .. } => AskState::Answered,
            Self::Reroll { .. } => AskState::Rerolling,
            Self::Dismiss | Self::Reject { .. } => AskState::Dismissed,
            Self::Expired { .. } => AskState::Expired,
        }
    }

    /// The canonical JSON of the outcome.
    ///
    /// # Errors
    ///
    /// Returns [`AskError::Malformed`] when serialisation fails, which a validated outcome never
    /// does.
    pub fn to_canonical_json(&self) -> Result<Vec<u8>, AskError> {
        serde_json::to_vec(self).map_err(|_| AskError::Malformed)
    }
}

fn steer(
    clean: &Clean<'_>,
    plan: &PlanSpec,
    text: Option<String>,
    step_edits: Vec<StepEditInput>,
    decision_answers: Vec<AnswerInput>,
) -> Result<Outcome, AskError> {
    if step_edits.len() > plan.steps.len() {
        return Err(AskError::Count("step edits"));
    }
    if decision_answers.len() > plan.open_decisions.len() {
        return Err(AskError::Count("decision answers"));
    }
    let step_keys: HashSet<&AskKey> = plan.steps.iter().map(|step| &step.key).collect();
    let mut edited = HashSet::new();
    let mut edits = Vec::with_capacity(step_edits.len());
    for edit in step_edits {
        let key = AskKey::new(&edit.key, "step edit")?;
        known(&step_keys, &key, "step edit")?;
        if !edited.insert(key.clone()) {
            return Err(AskError::DuplicateKey("step edits"));
        }
        let action = match edit.action {
            ActionInput::Keep {} => StepAction::Keep,
            ActionInput::Skip {} => StepAction::Skip,
            ActionInput::Edit { text } => StepAction::Edit {
                text: clean.required_lines(&text, MAX_EDIT_CHARS, "edit text")?,
            },
        };
        edits.push(StepEdit { key, action });
    }
    let mut answered = HashSet::new();
    let mut answers = Vec::with_capacity(decision_answers.len());
    for answer in decision_answers {
        let decision_key = AskKey::new(&answer.decision_key, "decision answer")?;
        let embedded = plan
            .open_decisions
            .iter()
            .find(|embedded| embedded.decision.key == decision_key)
            .ok_or(AskError::UnknownKey("decision answer"))?;
        if !answered.insert(decision_key.clone()) {
            return Err(AskError::DuplicateKey("decision answers"));
        }
        answers.push(DecisionAnswer {
            decision_key,
            key: pick_in(&embedded.decision, &answer.key, "decision answer")?,
            note: optional(clean, answer.note, MAX_NOTE_CHARS, "note")?,
        });
    }
    Ok(Outcome::Steer {
        text: optional(clean, text, MAX_STEER_CHARS, "steer text")?,
        step_edits: edits,
        decision_answers: answers,
    })
}
