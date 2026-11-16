//! The instruction layers of a Job at setup (ADR-0080).
//!
//! fleetd fetches the Platform and Box layer versions the Job pins over `GetJobLayers`, checks
//! each text against the hash in the reply, and composes them with the Profile text through
//! [`fleet_core::layer::compose`]. Every refusal is a fixed reason that never echoes layer text
//! or a server string, and a refused Job writes no instruction file.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use fleet_core::Profile;
use fleet_core::catalog::RunnerKind;
use fleet_core::layer::{
    BoxLayer, BoxLayerMode, LayerHash, MAX_LAYER_TEXT_BYTES, PlatformLayerText, compose,
};
use fleet_core::profile::PlatformLayer;
use fleet_core::profile::projection::{
    JOB_CTX_DIR, Owned, PlanInput, TargetKind, TargetSnapshot, Trust, apply_plan,
};
use fleet_proto::v1 as pb;
use fleet_proto::v1::GetJobLayersReply;
use tonic::{Code, Status};

use crate::agent_config::Bundle;

const CLAUDE_MD: &str = "CLAUDE.md";
const HASH_HEX_LEN: usize = 64;

/// The verified Platform and Box layers a Job pins. Either may be absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobLayers {
    platform: Option<PlatformLayerText>,
    box_layer: Option<BoxLayer>,
}

impl JobLayers {
    /// The Platform layer, when the Job pins one.
    #[must_use]
    pub const fn platform(&self) -> Option<&PlatformLayerText> {
        self.platform.as_ref()
    }

    /// The Box layer, when the Job pins one.
    #[must_use]
    pub const fn box_layer(&self) -> Option<&BoxLayer> {
        self.box_layer.as_ref()
    }
}

/// The verified layers of a Job and the runner whose instruction files they become.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instructions {
    /// The verified layers.
    pub layers: JobLayers,
    /// The runner of the Job; any runner other than claude also gets `AGENTS.md`.
    pub runner: RunnerKind,
}

impl Default for Instructions {
    fn default() -> Self {
        Self {
            layers: JobLayers::default(),
            runner: RunnerKind::Claude,
        }
    }
}

/// Why the layers of a Job were refused. Each reason is a fixed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LayerRefusal {
    /// The `GetJobLayers` call failed for a reason other than the two below.
    Fetch,
    /// The server answered `NOT_FOUND`: the lease or the Job is gone.
    NotFound,
    /// The server answered `FAILED_PRECONDITION`, or a layer text hashes to another value than
    /// the reply hash.
    PinMismatch,
    /// A reply hash is not 64 lowercase hex characters.
    Hash,
    /// The Box layer carries no known mode.
    Mode,
    /// A layer text is longer than [`MAX_LAYER_TEXT_BYTES`].
    TooLarge,
    /// The composed instructions exceed the cap or do not form a valid bundle.
    Compose,
}

impl LayerRefusal {
    /// The fixed failure text the Job ends with.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Fetch => "instruction layers could not be fetched",
            Self::NotFound => "instruction layers were not found for this job",
            Self::PinMismatch => "instruction layer does not match its pin",
            Self::Hash => "instruction layer hash is malformed",
            Self::Mode => "box layer mode is not set",
            Self::TooLarge => "instruction layer is too large",
            Self::Compose => "instructions could not be composed",
        }
    }
}

impl fmt::Display for LayerRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for LayerRefusal {}

/// Maps a failed `GetJobLayers` call to its refusal. Only the code is read.
#[must_use]
pub fn status_refusal(status: &Status) -> LayerRefusal {
    match status.code() {
        Code::NotFound => LayerRefusal::NotFound,
        Code::FailedPrecondition => LayerRefusal::PinMismatch,
        _ => LayerRefusal::Fetch,
    }
}

fn check_hash(hash: &str, actual: LayerHash) -> Result<(), LayerRefusal> {
    if hash.len() != HASH_HEX_LEN || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(LayerRefusal::Hash);
    }
    if actual.to_string() != hash {
        return Err(LayerRefusal::PinMismatch);
    }
    Ok(())
}

fn platform_of(layer: &pb::PlatformLayer) -> Result<PlatformLayerText, LayerRefusal> {
    if layer.text.len() > MAX_LAYER_TEXT_BYTES {
        return Err(LayerRefusal::TooLarge);
    }
    let text = PlatformLayerText::new(layer.text.clone()).map_err(|_| LayerRefusal::TooLarge)?;
    check_hash(&layer.hash, text.hash())?;
    Ok(text)
}

fn box_of(layer: &pb::BoxLayer) -> Result<BoxLayer, LayerRefusal> {
    if layer.text.len() > MAX_LAYER_TEXT_BYTES {
        return Err(LayerRefusal::TooLarge);
    }
    let mode = match pb::BoxLayerMode::try_from(layer.mode) {
        Ok(pb::BoxLayerMode::Append) => BoxLayerMode::Append,
        Ok(pb::BoxLayerMode::Replace) => BoxLayerMode::Replace,
        Ok(pb::BoxLayerMode::Unspecified) | Err(_) => return Err(LayerRefusal::Mode),
    };
    let built = BoxLayer::new(mode, layer.text.clone()).map_err(|_| LayerRefusal::TooLarge)?;
    check_hash(&layer.hash, built.hash())?;
    Ok(built)
}

/// Checks each layer of `reply` and returns them.
///
/// A text over [`MAX_LAYER_TEXT_BYTES`] is refused before it is copied. Each text is hashed
/// again and must equal the reply hash, which the server sets to the Job pin. A Box layer
/// without a known mode is refused.
///
/// # Errors
///
/// Returns [`LayerRefusal::TooLarge`], [`LayerRefusal::Hash`], [`LayerRefusal::PinMismatch`]
/// or [`LayerRefusal::Mode`] for the first layer that fails.
pub fn verify(reply: &GetJobLayersReply) -> Result<JobLayers, LayerRefusal> {
    let platform = reply.platform.as_ref().map(platform_of).transpose()?;
    let box_layer = reply.box_layer.as_ref().map(box_of).transpose()?;
    Ok(JobLayers {
        platform,
        box_layer,
    })
}

/// The bundle of a Job without a Profile: `default` with its `CLAUDE.md` composed with the
/// layers of `instructions`, and for a runner other than claude an `AGENTS.md` of the same
/// text.
///
/// The Platform layer applies when present, as the Profile toggle defaults to on. The files
/// come from the core apply plan for a [`TargetKind::JobBundle`] of the Job runner.
///
/// # Errors
///
/// Returns [`LayerRefusal::Compose`] when the composed text is over the cap, the plan refuses
/// it or the bundle rejects the files.
pub fn layered_default(
    default: &Bundle,
    instructions: &Instructions,
) -> Result<Bundle, LayerRefusal> {
    let layers = &instructions.layers;
    let default_md = default
        .files()
        .get(std::path::Path::new(CLAUDE_MD))
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .unwrap_or_default();
    let composed = compose(
        layers.platform(),
        PlatformLayer::On,
        &default_md,
        layers.box_layer(),
        JOB_CTX_DIR,
        &[],
    )
    .map_err(|_| LayerRefusal::Compose)?;
    let plan = apply_plan(&PlanInput {
        kind: TargetKind::JobBundle {
            runner: instructions.runner,
        },
        profile: &Profile::default(),
        target: &TargetSnapshot::default(),
        owned: &Owned::default(),
        trust: Trust::Trusted,
        composed: Some(&composed),
        legacy: &[],
    })
    .map_err(|_| LayerRefusal::Compose)?;
    let mut files: BTreeMap<PathBuf, Vec<u8>> = default
        .files()
        .iter()
        .map(|(path, data)| (path.clone(), data.clone()))
        .collect();
    for write in plan.writes {
        for file in write.files {
            files.insert(PathBuf::from(file.path), file.bytes);
        }
    }
    Bundle::from_files(files).map_err(|_| LayerRefusal::Compose)
}
