//! The instruction layers of a Job at setup (ADR-0080).
//!
//! fleetd fetches the Platform and Box layer versions the Job pins over `GetJobLayers`, checks
//! each text against the hash in the reply and each reply layer against the pin the claim
//! stored on the Job (`Job.layer_pins`), and composes them with the Profile text through
//! [`fleet_core::layer::compose`]. Every refusal is a fixed reason that never echoes layer text
//! or a server string, and a refused Job writes no instruction file.

use std::fmt;

use fleet_core::catalog::RunnerKind;
use fleet_core::layer::{
    BoxLayer, BoxLayerMode, LayerHash, MAX_LAYER_TEXT_BYTES, PlatformLayerText,
};
use fleet_proto::v1 as pb;
use fleet_proto::v1::GetJobLayersReply;
use fleet_proto::{LayerPins, PinnedLayer};
use tonic::{Code, Status};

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
    /// The server answered `FAILED_PRECONDITION`, a layer text hashes to another value than
    /// the reply hash, or a reply layer differs from the Job pin or has no pin.
    PinMismatch,
    /// The Job pins a layer the reply does not carry, or the server does not implement
    /// `GetJobLayers` while the Job pins a layer.
    Missing,
    /// The layer pins on the Job are malformed.
    Pins,
    /// A judge Job carries a Profile.
    JudgeProfile,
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
            Self::Missing => "pinned instruction layer is missing",
            Self::Pins => "instruction layer pins are malformed",
            Self::JudgeProfile => "judge job must not carry a profile",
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

/// The layer pins the claim stored on `job`. An unset field is a Job with no pins.
///
/// # Errors
///
/// Returns [`LayerRefusal::Pins`] for a zero version, a malformed hash or a Platform pin
/// beside `platform_off`.
pub fn job_pins(job: &pb::Job) -> Result<LayerPins, LayerRefusal> {
    job.layer_pins
        .as_ref()
        .map(fleet_proto::layer_pins_from_wire)
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|_| LayerRefusal::Pins)
}

fn check_pin(
    pin: Option<&PinnedLayer>,
    version: Option<i32>,
    hash: Option<LayerHash>,
) -> Result<(), LayerRefusal> {
    match (pin, version, hash) {
        (None, None, _) => Ok(()),
        (Some(_), None, _) => Err(LayerRefusal::Missing),
        (Some(pin), Some(version), Some(hash))
            if u32::try_from(version) == Ok(pin.version()) && pin.matches(&hash) =>
        {
            Ok(())
        }
        _ => Err(LayerRefusal::PinMismatch),
    }
}

/// Checks each layer of `reply` against its own hash and against `pins`, and returns them.
///
/// A text over [`MAX_LAYER_TEXT_BYTES`] is refused before it is copied. Each text is hashed
/// again and must equal the reply hash. Each reply layer must carry the version and hash of
/// its pin through [`PinnedLayer::matches`], a pinned layer must be in the reply, and a reply
/// layer without a pin is refused. A Box layer without a known mode is refused.
///
/// # Errors
///
/// Returns [`LayerRefusal::TooLarge`], [`LayerRefusal::Hash`], [`LayerRefusal::PinMismatch`],
/// [`LayerRefusal::Missing`] or [`LayerRefusal::Mode`] for the first layer that fails.
pub fn verify(reply: &GetJobLayersReply, pins: &LayerPins) -> Result<JobLayers, LayerRefusal> {
    let platform = reply.platform.as_ref().map(platform_of).transpose()?;
    check_pin(
        pins.platform(),
        reply.platform.as_ref().map(|layer| layer.version),
        platform.as_ref().map(PlatformLayerText::hash),
    )?;
    let box_layer = reply.box_layer.as_ref().map(box_of).transpose()?;
    check_pin(
        pins.box_layer(),
        reply.box_layer.as_ref().map(|layer| layer.version),
        box_layer.as_ref().map(BoxLayer::hash),
    )?;
    Ok(JobLayers {
        platform,
        box_layer,
    })
}

/// Checks the outcome of a `GetJobLayers` call against `pins`.
///
/// A reply goes through [`verify`]. `UNIMPLEMENTED` from a server without the RPC is no layers
/// only when `pins` holds no Platform and no Box pin; with a pin it is
/// [`LayerRefusal::Missing`]. Every other status maps through [`status_refusal`].
///
/// # Errors
///
/// Returns the [`LayerRefusal`] of the failed call or check.
pub fn fetched(
    outcome: Result<GetJobLayersReply, Status>,
    pins: &LayerPins,
) -> Result<JobLayers, LayerRefusal> {
    match outcome {
        Ok(reply) => verify(&reply, pins),
        Err(status) if status.code() == Code::Unimplemented => {
            if pins.platform().is_none() && pins.box_layer().is_none() {
                Ok(JobLayers::default())
            } else {
                Err(LayerRefusal::Missing)
            }
        }
        Err(status) => Err(status_refusal(&status)),
    }
}
