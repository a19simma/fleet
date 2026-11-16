//! Tests for `fleetd::layers`: the layer pin check, the composition into `CLAUDE.md` and
//! `AGENTS.md`, and the fetch at job setup.

use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use fleet_core::catalog::RunnerKind;
use fleet_core::layer::{BoxLayer as CoreBox, BoxLayerMode as CoreMode, PlatformLayerText};
use fleet_core::profile::PlatformLayer;
use fleet_core::{Profile, Redactor};
use fleet_proto::v1::{
    BoxLayer, BoxLayerMode, GetJobLayersReply, GetJobLayersRequest, GetProfileBlobReply,
    GetProfileBlobRequest, Job, JobKind, PlatformLayer as WirePlatform, ProfileRef, ReportJobReply,
    ReportJobRequest,
};
use fleet_proto::{LayerPins, PinnedLayer, layer_pins_to_wire};
use fleetd::agent_config::{Bundle, JobDir};
use fleetd::floor::BoxCeilings;
use fleetd::layers::{self, Instructions, JobLayers, LayerRefusal};
use fleetd::profile_apply::{LoadError, apply_layered};
use fleetd::runner::{AgentRunner, Reporter, RunConfig};
use tempfile::TempDir;
use tonic::{Code, Status};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const PLATFORM_TEXT: &str = "platform rules";
const BOX_TEXT: &str = "box rules";
const PROFILE_TEXT: &str = "profile rules";

fn platform_hash(text: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(PlatformLayerText::new(text.to_owned())?.hash().to_string())
}

fn box_hash(text: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(CoreBox::new(CoreMode::Append, text.to_owned())?
        .hash()
        .to_string())
}

fn platform(text: &str) -> Result<WirePlatform, Box<dyn std::error::Error>> {
    Ok(WirePlatform {
        version: 1,
        text: text.to_owned(),
        hash: platform_hash(text)?,
    })
}

fn box_layer(mode: BoxLayerMode, text: &str) -> Result<BoxLayer, Box<dyn std::error::Error>> {
    Ok(BoxLayer {
        version: 1,
        mode: mode.into(),
        text: text.to_owned(),
        hash: box_hash(text)?,
    })
}

fn both(mode: BoxLayerMode) -> Result<GetJobLayersReply, Box<dyn std::error::Error>> {
    Ok(GetJobLayersReply {
        platform: Some(platform(PLATFORM_TEXT)?),
        box_layer: Some(box_layer(mode, BOX_TEXT)?),
    })
}

fn pin(version: i32, hash: &str) -> Option<PinnedLayer> {
    PinnedLayer::new(u32::try_from(version).ok()?, hash).ok()
}

fn pins_of(reply: &GetJobLayersReply) -> LayerPins {
    LayerPins::new(
        reply
            .platform
            .as_ref()
            .and_then(|l| pin(l.version, &l.hash)),
        false,
        reply
            .box_layer
            .as_ref()
            .and_then(|l| pin(l.version, &l.hash)),
    )
    .unwrap_or_default()
}

fn verify_own(reply: &GetJobLayersReply) -> Result<JobLayers, LayerRefusal> {
    layers::verify(reply, &pins_of(reply))
}

fn instructions(
    reply: &GetJobLayersReply,
    runner: RunnerKind,
) -> Result<Instructions, LayerRefusal> {
    Ok(Instructions {
        layers: verify_own(reply)?,
        runner,
    })
}

fn layered(
    reply: &GetJobLayersReply,
    runner: RunnerKind,
) -> Result<Bundle, Box<dyn std::error::Error>> {
    Ok(apply_layered(
        &Profile::default(),
        &[],
        &Bundle::default(),
        &ceilings(),
        "do it",
        &instructions(reply, runner)?,
    )?
    .bundle)
}

fn file(bundle: &Bundle, name: &str) -> Option<String> {
    let root = TempDir::new().ok()?;
    let dir = JobDir::create(root.path(), "job1", bundle).ok()?;
    std::fs::read_to_string(dir.home().join(".claude").join(name)).ok()
}

fn tree_text(bundle: &Bundle) -> Result<String, Box<dyn std::error::Error>> {
    let root = TempDir::new()?;
    let dir = JobDir::create(root.path(), "job1", bundle)?;
    let mut out = String::new();
    let mut stack = vec![dir.path().to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(next)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push_str(&String::from_utf8_lossy(&std::fs::read(path)?));
            }
        }
    }
    Ok(out)
}

fn default_md() -> String {
    file(&Bundle::default(), "CLAUDE.md").unwrap_or_default()
}

fn ceilings() -> BoxCeilings {
    BoxCeilings {
        default_max_turns: 30,
        max_turns: 50,
        default_max_budget_cents: 500,
        max_budget_cents: 1000,
    }
}

#[test]
fn verify_keeps_both_layers() -> TestResult {
    let layers = verify_own(&both(BoxLayerMode::Append)?)?;
    assert_eq!(
        layers.platform().map(PlatformLayerText::text),
        Some(PLATFORM_TEXT)
    );
    assert_eq!(layers.box_layer().map(CoreBox::text), Some(BOX_TEXT));
    assert_eq!(
        layers.box_layer().map(CoreBox::mode),
        Some(CoreMode::Append)
    );
    Ok(())
}

#[test]
fn verify_keeps_the_platform_layer_alone() -> TestResult {
    let reply = GetJobLayersReply {
        platform: Some(platform(PLATFORM_TEXT)?),
        box_layer: None,
    };
    let layers = verify_own(&reply)?;
    assert_eq!(
        layers.platform().map(PlatformLayerText::text),
        Some(PLATFORM_TEXT)
    );
    assert_eq!(layers.box_layer(), None);
    Ok(())
}

#[test]
fn verify_keeps_the_box_layer_alone_in_replace_mode() -> TestResult {
    let reply = GetJobLayersReply {
        platform: None,
        box_layer: Some(box_layer(BoxLayerMode::Replace, BOX_TEXT)?),
    };
    let layers = verify_own(&reply)?;
    assert_eq!(layers.platform(), None);
    assert_eq!(
        layers.box_layer().map(CoreBox::mode),
        Some(CoreMode::Replace)
    );
    Ok(())
}

#[test]
fn verify_of_an_empty_reply_is_no_layers() -> TestResult {
    assert_eq!(
        verify_own(&GetJobLayersReply::default())?,
        JobLayers::default()
    );
    Ok(())
}

#[test]
fn a_platform_text_that_differs_from_its_pin_is_refused() -> TestResult {
    let mut reply = both(BoxLayerMode::Append)?;
    if let Some(layer) = reply.platform.as_mut() {
        layer.text.push('!');
    }
    assert_eq!(verify_own(&reply), Err(LayerRefusal::PinMismatch));
    Ok(())
}

#[test]
fn a_box_text_that_differs_from_its_pin_is_refused() -> TestResult {
    let mut reply = both(BoxLayerMode::Append)?;
    if let Some(layer) = reply.box_layer.as_mut() {
        layer.hash = platform_hash("another text")?;
    }
    assert_eq!(verify_own(&reply), Err(LayerRefusal::PinMismatch));
    Ok(())
}

#[test]
fn a_malformed_hash_is_refused() -> TestResult {
    let good = platform_hash(PLATFORM_TEXT)?;
    for hash in [
        good.to_uppercase(),
        good[..63].to_owned(),
        format!("{good}0"),
        String::new(),
        format!("{}g", &good[..63]),
    ] {
        let reply = GetJobLayersReply {
            platform: Some(WirePlatform {
                version: 1,
                text: PLATFORM_TEXT.to_owned(),
                hash,
            }),
            box_layer: None,
        };
        assert_eq!(verify_own(&reply), Err(LayerRefusal::Hash));
    }
    Ok(())
}

#[test]
fn a_box_layer_without_a_known_mode_is_refused() -> TestResult {
    for mode in [BoxLayerMode::Unspecified as i32, 7] {
        let mut layer = box_layer(BoxLayerMode::Append, BOX_TEXT)?;
        layer.mode = mode;
        let reply = GetJobLayersReply {
            platform: None,
            box_layer: Some(layer),
        };
        assert_eq!(verify_own(&reply), Err(LayerRefusal::Mode));
    }
    Ok(())
}

#[test]
fn a_layer_text_over_the_cap_is_refused() -> TestResult {
    let text = "a".repeat(fleet_core::layer::MAX_LAYER_TEXT_BYTES + 1);
    let reply = GetJobLayersReply {
        platform: Some(WirePlatform {
            version: 1,
            text,
            hash: platform_hash(PLATFORM_TEXT)?,
        }),
        box_layer: None,
    };
    assert_eq!(verify_own(&reply), Err(LayerRefusal::TooLarge));
    Ok(())
}

fn other_platform(text: &str, version: i32) -> Result<WirePlatform, Box<dyn std::error::Error>> {
    Ok(WirePlatform {
        version,
        ..platform(text)?
    })
}

#[test]
fn a_reply_layer_that_differs_from_the_job_pin_is_refused() -> TestResult {
    let pinned = both(BoxLayerMode::Append)?;
    let pins = pins_of(&pinned);
    let mut other_text = pinned.clone();
    other_text.platform = Some(platform("other platform rules")?);
    let mut other_version = pinned.clone();
    other_version.platform = Some(other_platform(PLATFORM_TEXT, 2)?);
    let mut other_box = pinned.clone();
    other_box.box_layer = Some(box_layer(BoxLayerMode::Append, "other box rules")?);
    let mut negative_version = pinned.clone();
    negative_version.platform = Some(other_platform(PLATFORM_TEXT, -1)?);
    for reply in [other_text, other_version, other_box, negative_version] {
        assert_eq!(
            layers::verify(&reply, &pins),
            Err(LayerRefusal::PinMismatch)
        );
    }
    assert_eq!(layers::verify(&pinned, &pins), Ok(verify_own(&pinned)?));
    Ok(())
}

#[test]
fn a_reply_layer_without_a_pin_is_refused() -> TestResult {
    let reply = both(BoxLayerMode::Append)?;
    let full = pins_of(&reply);
    let no_box = LayerPins::new(full.platform().cloned(), false, None)?;
    let platform_off = LayerPins::new(None, true, full.box_layer().cloned())?;
    for pins in [LayerPins::default(), no_box, platform_off] {
        assert_eq!(
            layers::verify(&reply, &pins),
            Err(LayerRefusal::PinMismatch)
        );
    }
    Ok(())
}

#[test]
fn a_pinned_layer_missing_from_the_reply_is_refused() -> TestResult {
    let pins = pins_of(&both(BoxLayerMode::Append)?);
    let mut no_platform = both(BoxLayerMode::Append)?;
    no_platform.platform = None;
    let mut no_box = both(BoxLayerMode::Append)?;
    no_box.box_layer = None;
    for reply in [no_platform, no_box, GetJobLayersReply::default()] {
        let got = layers::verify(&reply, &pins);
        assert_eq!(got, Err(LayerRefusal::Missing));
        assert_eq!(
            got.err().map(LayerRefusal::reason),
            Some("pinned instruction layer is missing")
        );
    }
    Ok(())
}

#[test]
fn unimplemented_is_no_layers_only_for_a_job_without_pins() -> TestResult {
    let unimplemented = || Err(Status::unimplemented("secret server text"));
    assert_eq!(
        layers::fetched(unimplemented(), &LayerPins::default()),
        Ok(JobLayers::default())
    );
    let off = LayerPins::new(None, true, None)?;
    assert_eq!(
        layers::fetched(unimplemented(), &off),
        Ok(JobLayers::default())
    );
    Ok(())
}

#[test]
fn unimplemented_with_a_pin_is_refused() -> TestResult {
    let full = pins_of(&both(BoxLayerMode::Append)?);
    let platform_only = LayerPins::new(full.platform().cloned(), false, None)?;
    let box_only = LayerPins::new(None, false, full.box_layer().cloned())?;
    for pins in [full, platform_only, box_only] {
        let got = layers::fetched(Err(Status::unimplemented("secret server text")), &pins);
        assert_eq!(got, Err(LayerRefusal::Missing));
    }
    Ok(())
}

#[test]
fn malformed_job_pins_are_refused() -> TestResult {
    let hash = platform_hash(PLATFORM_TEXT)?;
    let good = fleet_proto::v1::LayerPin {
        version: 1,
        hash: hash.clone(),
    };
    let rows = [
        fleet_proto::v1::JobLayerPins {
            platform: Some(fleet_proto::v1::LayerPin {
                version: 0,
                hash: hash.clone(),
            }),
            ..Default::default()
        },
        fleet_proto::v1::JobLayerPins {
            box_layer: Some(fleet_proto::v1::LayerPin {
                version: 1,
                hash: hash.to_uppercase(),
            }),
            ..Default::default()
        },
        fleet_proto::v1::JobLayerPins {
            platform: Some(good.clone()),
            platform_off: true,
            box_layer: None,
        },
    ];
    for pins in rows {
        let job = Job {
            layer_pins: Some(pins),
            ..Job::default()
        };
        assert_eq!(layers::job_pins(&job), Err(LayerRefusal::Pins));
    }
    let job = Job {
        layer_pins: Some(fleet_proto::v1::JobLayerPins {
            platform: Some(good),
            ..Default::default()
        }),
        ..Job::default()
    };
    assert!(layers::job_pins(&job)?.platform().is_some());
    assert_eq!(layers::job_pins(&Job::default()), Ok(LayerPins::default()));
    Ok(())
}

#[test]
fn each_failed_status_maps_to_a_fixed_refusal() {
    let rows = [
        (Code::NotFound, LayerRefusal::NotFound),
        (Code::FailedPrecondition, LayerRefusal::PinMismatch),
        (Code::Unavailable, LayerRefusal::Fetch),
        (Code::Unimplemented, LayerRefusal::Fetch),
    ];
    for (code, want) in rows {
        let status = Status::new(code, "secret server text");
        let got = layers::status_refusal(&status);
        assert_eq!(got, want);
        assert!(!got.reason().contains("secret"));
    }
}

#[test]
fn a_job_without_a_profile_composes_the_default_text_between_the_layers() -> TestResult {
    let bundle = layered(&both(BoxLayerMode::Append)?, RunnerKind::Claude)?;
    let want = format!(
        "{PLATFORM_TEXT}\n{}{BOX_TEXT}",
        ensure_newline(&default_md())
    );
    assert_eq!(file(&bundle, "CLAUDE.md"), Some(want));
    assert_eq!(file(&bundle, "AGENTS.md"), None);
    Ok(())
}

fn ensure_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

#[test]
fn a_replace_box_layer_drops_the_default_text_and_keeps_the_platform_layer() -> TestResult {
    let bundle = layered(&both(BoxLayerMode::Replace)?, RunnerKind::Claude)?;
    assert_eq!(
        file(&bundle, "CLAUDE.md"),
        Some(format!("{PLATFORM_TEXT}\n{BOX_TEXT}"))
    );
    Ok(())
}

#[test]
fn no_layers_keep_the_default_instructions_for_claude() -> TestResult {
    let bundle = layered(&GetJobLayersReply::default(), RunnerKind::Claude)?;
    assert_eq!(file(&bundle, "CLAUDE.md"), Some(default_md()));
    assert_eq!(file(&bundle, "AGENTS.md"), None);
    Ok(())
}

#[test]
fn codex_and_kimi_get_agents_md_with_the_claude_md_bytes() -> TestResult {
    for runner in [RunnerKind::Codex, RunnerKind::Kimi] {
        let bundle = layered(&both(BoxLayerMode::Append)?, runner)?;
        let claude = file(&bundle, "CLAUDE.md");
        assert!(
            claude
                .as_deref()
                .is_some_and(|t| t.starts_with(PLATFORM_TEXT))
        );
        assert_eq!(file(&bundle, "AGENTS.md"), claude);
    }
    Ok(())
}

fn profile(toggle: PlatformLayer) -> Profile {
    Profile {
        claude_md: Some(PROFILE_TEXT.to_owned()),
        platform_layer: toggle,
        ..Profile::default()
    }
}

#[test]
fn a_profile_composes_platform_profile_and_box_in_order() -> TestResult {
    let applied = apply_layered(
        &profile(PlatformLayer::On),
        &[],
        &Bundle::default(),
        &ceilings(),
        "do it",
        &instructions(&both(BoxLayerMode::Append)?, RunnerKind::Claude)?,
    )?;
    assert_eq!(
        file(&applied.bundle, "CLAUDE.md"),
        Some(format!("{PLATFORM_TEXT}\n{PROFILE_TEXT}\n{BOX_TEXT}"))
    );
    assert_eq!(file(&applied.bundle, "AGENTS.md"), None);
    Ok(())
}

#[test]
fn platform_off_leaves_the_platform_text_out_of_every_instruction_file() -> TestResult {
    for runner in [RunnerKind::Claude, RunnerKind::Codex, RunnerKind::Kimi] {
        let applied = apply_layered(
            &profile(PlatformLayer::Off),
            &[],
            &Bundle::default(),
            &ceilings(),
            "do it",
            &instructions(&both(BoxLayerMode::Append)?, runner)?,
        )?;
        let claude = file(&applied.bundle, "CLAUDE.md");
        assert_eq!(claude, Some(format!("{PROFILE_TEXT}\n{BOX_TEXT}")));
        assert!(tree_text(&applied.bundle)?.contains(BOX_TEXT));
        assert!(!tree_text(&applied.bundle)?.contains(PLATFORM_TEXT));
    }
    Ok(())
}

#[test]
fn a_profile_job_under_codex_or_kimi_gets_agents_md() -> TestResult {
    for runner in [RunnerKind::Codex, RunnerKind::Kimi] {
        let applied = apply_layered(
            &profile(PlatformLayer::On),
            &[],
            &Bundle::default(),
            &ceilings(),
            "do it",
            &instructions(&both(BoxLayerMode::Append)?, runner)?,
        )?;
        let claude = file(&applied.bundle, "CLAUDE.md");
        assert_eq!(
            claude,
            Some(format!("{PLATFORM_TEXT}\n{PROFILE_TEXT}\n{BOX_TEXT}"))
        );
        assert_eq!(file(&applied.bundle, "AGENTS.md"), claude);
    }
    Ok(())
}

#[derive(Clone)]
struct Served {
    reply: Result<GetJobLayersReply, Code>,
    asked: Arc<Mutex<Vec<GetJobLayersRequest>>>,
    blobs: Arc<AtomicUsize>,
}

impl Served {
    fn new(reply: Result<GetJobLayersReply, Code>) -> Self {
        Self {
            reply,
            asked: Arc::new(Mutex::new(Vec::new())),
            blobs: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn asked(&self) -> usize {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl Reporter for Served {
    fn report(
        &self,
        _request: ReportJobRequest,
    ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
        ready(Ok(ReportJobReply::default()))
    }

    fn job_layers(
        &self,
        request: GetJobLayersRequest,
    ) -> impl Future<Output = Result<GetJobLayersReply, Status>> + Send {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        ready(
            self.reply
                .clone()
                .map_err(|code| Status::new(code, "server text")),
        )
    }

    fn profile_blob(
        &self,
        _request: GetProfileBlobRequest,
    ) -> impl Future<Output = Result<GetProfileBlobReply, Status>> + Send {
        self.blobs.fetch_add(1, Ordering::SeqCst);
        ready(Err(Status::unavailable("server text")))
    }
}

fn unpinned_job(agent: &str, kind: JobKind) -> Job {
    Job {
        job_id: "job1".into(),
        attempt: 2,
        r#box: "boxa".into(),
        prompt: "do it".into(),
        agent: agent.into(),
        kind: kind.into(),
        ..Job::default()
    }
}

fn job(agent: &str, kind: JobKind) -> Job {
    Job {
        layer_pins: both(BoxLayerMode::Append)
            .ok()
            .map(|reply| layer_pins_to_wire(&pins_of(&reply))),
        ..unpinned_job(agent, kind)
    }
}

fn profile_ref() -> ProfileRef {
    ProfileRef {
        name: "p".into(),
        version: 1,
        hash: Profile::default().hash().to_string(),
    }
}

fn runner(reporter: Served) -> AgentRunner<Served> {
    AgentRunner::new(
        RunConfig::new("claude", true),
        reporter,
        Redactor::default(),
    )
}

#[tokio::test]
async fn each_fetch_error_fails_the_job_and_keeps_no_bundle() -> TestResult {
    let dir = TempDir::new()?;
    let rows = [
        (Code::NotFound, LayerRefusal::NotFound),
        (Code::FailedPrecondition, LayerRefusal::PinMismatch),
        (Code::Unavailable, LayerRefusal::Fetch),
    ];
    for (code, want) in rows {
        let agent = runner(Served::new(Err(code)));
        let job = job("codex", JobKind::Agent);
        assert_eq!(
            agent.load_profile(&job, "boxa").await,
            Err(LoadError::Layers(want))
        );
        assert_eq!(LoadError::Layers(want).reason(), want.reason());
        let spec = agent.agent_spec(&job, dir.path(), dir.path());
        assert_eq!(spec.stamp.bundle_sha, Bundle::default().sha256());
    }
    Ok(())
}

#[tokio::test]
async fn a_pin_mismatch_fails_the_job_and_keeps_no_bundle() -> TestResult {
    let dir = TempDir::new()?;
    let mut reply = both(BoxLayerMode::Append)?;
    if let Some(layer) = reply.box_layer.as_mut() {
        layer.text.push('!');
    }
    let agent = runner(Served::new(Ok(reply)));
    let job = job("kimi", JobKind::Agent);
    assert_eq!(
        agent.load_profile(&job, "boxa").await,
        Err(LoadError::Layers(LayerRefusal::PinMismatch))
    );
    let spec = agent.agent_spec(&job, dir.path(), dir.path());
    assert_eq!(spec.stamp.bundle_sha, Bundle::default().sha256());
    Ok(())
}

struct Bare;

impl Reporter for Bare {
    fn report(
        &self,
        _request: ReportJobRequest,
    ) -> impl Future<Output = Result<ReportJobReply, Status>> + Send {
        ready(Ok(ReportJobReply::default()))
    }
}

#[tokio::test]
async fn the_default_reporter_fails_a_pinned_job_closed() -> TestResult {
    let dir = TempDir::new()?;
    let agent = AgentRunner::new(RunConfig::new("claude", true), Bare, Redactor::default());
    let job = job("codex", JobKind::Agent);
    let got = agent.load_profile(&job, "boxa").await;
    assert_eq!(got, Err(LoadError::Layers(LayerRefusal::Missing)));
    assert_eq!(
        got.as_ref().err().map(LoadError::reason),
        Some("pinned instruction layer is missing")
    );
    let spec = agent.agent_spec(&job, dir.path(), dir.path());
    assert_eq!(spec.stamp.bundle_sha, Bundle::default().sha256());
    Ok(())
}

#[tokio::test]
async fn the_default_reporter_loads_an_unpinned_job_with_no_layers() -> TestResult {
    let agent = AgentRunner::new(RunConfig::new("claude", true), Bare, Redactor::default());
    let job = unpinned_job("codex", JobKind::Agent);
    agent.load_profile(&job, "boxa").await?;
    let want = layered(&GetJobLayersReply::default(), RunnerKind::Codex)?;
    assert_eq!(file(&want, "CLAUDE.md"), Some(default_md()));
    let dir = TempDir::new()?;
    let spec = agent.agent_spec(&job, dir.path(), dir.path());
    assert_eq!(spec.stamp.bundle_sha, want.sha256());
    Ok(())
}

#[tokio::test]
async fn a_reply_that_differs_from_the_job_pins_fails_and_keeps_no_bundle() -> TestResult {
    let dir = TempDir::new()?;
    let mut reply = both(BoxLayerMode::Append)?;
    reply.box_layer = Some(box_layer(BoxLayerMode::Append, "other box rules")?);
    let served = Served::new(Ok(reply));
    let agent = runner(served.clone());
    let job = job("claude", JobKind::Agent);
    let got = agent.load_profile(&job, "boxa").await;
    assert_eq!(got, Err(LoadError::Layers(LayerRefusal::PinMismatch)));
    assert_eq!(
        got.as_ref().err().map(LoadError::reason),
        Some("instruction layer does not match its pin")
    );
    let spec = agent.agent_spec(&job, dir.path(), dir.path());
    assert_eq!(spec.stamp.bundle_sha, Bundle::default().sha256());
    assert_eq!(served.asked(), 1);
    Ok(())
}

#[tokio::test]
async fn a_reply_missing_a_pinned_layer_fails_and_keeps_no_bundle() -> TestResult {
    let dir = TempDir::new()?;
    let mut reply = both(BoxLayerMode::Append)?;
    reply.box_layer = None;
    let served = Served::new(Ok(reply));
    let agent = runner(served.clone());
    let mut job = job("claude", JobKind::Agent);
    job.profile = Some(profile_ref());
    assert_eq!(
        agent.load_profile(&job, "boxa").await,
        Err(LoadError::Layers(LayerRefusal::Missing))
    );
    let spec = agent.agent_spec(&job, dir.path(), dir.path());
    assert_eq!(spec.stamp.bundle_sha, Bundle::default().sha256());
    assert_eq!(served.blobs.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn a_judge_job_with_a_profile_is_refused_before_any_fetch() -> TestResult {
    let dir = TempDir::new()?;
    let served = Served::new(Ok(both(BoxLayerMode::Append)?));
    let agent = runner(served.clone());
    let mut job = job("claude", JobKind::Judge);
    job.profile = Some(profile_ref());
    let got = agent.load_profile(&job, "boxa").await;
    assert_eq!(got, Err(LoadError::Layers(LayerRefusal::JudgeProfile)));
    assert_eq!(
        got.as_ref().err().map(LoadError::reason),
        Some("judge job must not carry a profile")
    );
    assert_eq!(served.asked(), 0);
    assert_eq!(served.blobs.load(Ordering::SeqCst), 0);
    let spec = agent.agent_spec(&job, dir.path(), dir.path());
    assert_eq!(spec.stamp.bundle_sha, Bundle::default().sha256());
    Ok(())
}

#[tokio::test]
async fn codex_and_kimi_stamps_read_the_layered_bundle() -> TestResult {
    let dir = TempDir::new()?;
    for (agent_name, kind) in [("codex", RunnerKind::Codex), ("kimi", RunnerKind::Kimi)] {
        let served = Served::new(Ok(both(BoxLayerMode::Append)?));
        let agent = runner(served.clone());
        let job = job(agent_name, JobKind::Agent);
        agent.load_profile(&job, "boxa").await?;
        let want = layered(&both(BoxLayerMode::Append)?, kind)?;
        let spec = agent.agent_spec(&job, dir.path(), dir.path());
        assert_eq!(spec.stamp.bundle_sha, want.sha256());
        assert_ne!(spec.stamp.bundle_sha, Bundle::default().sha256());
        agent.clear_profile(&job);
        let spec = agent.agent_spec(&job, dir.path(), dir.path());
        assert_eq!(spec.stamp.bundle_sha, Bundle::default().sha256());
        let asked = served.asked.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(asked.len(), 1);
        assert_eq!(
            asked
                .first()
                .map(|r| (r.job_id.as_str(), r.attempt, r.r#box.as_str())),
            Some(("job1", 2, "boxa"))
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_judge_job_fetches_its_layers_and_runs_under_claude() -> TestResult {
    let dir = TempDir::new()?;
    let served = Served::new(Ok(both(BoxLayerMode::Append)?));
    let agent = runner(served.clone());
    let job = job("codex", JobKind::Judge);
    agent.load_profile(&job, "boxa").await?;
    let want = layered(&both(BoxLayerMode::Append)?, RunnerKind::Claude)?;
    let spec = agent.agent_spec(&job, dir.path(), dir.path());
    assert_eq!(spec.stamp.bundle_sha, want.sha256());
    assert_eq!(
        served
            .asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len(),
        1
    );
    Ok(())
}

fn env_dir(spec: &fleetd::runner::AgentSpec, name: &str) -> Result<std::path::PathBuf, String> {
    spec.env
        .get(std::ffi::OsStr::new(name))
        .map(std::path::PathBuf::from)
        .ok_or_else(|| format!("{name} is not set"))
}

fn composed_for(runner: RunnerKind) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let bundle = layered(&both(BoxLayerMode::Append)?, runner)?;
    Ok(bundle.agents_md().ok_or("no AGENTS.md")?.to_vec())
}

#[tokio::test]
async fn codex_reads_agents_md_from_the_codex_home_it_is_started_with() -> TestResult {
    let dir = TempDir::new()?;
    let cwd = dir.path().join("work");
    let home = dir.path().join("home");
    let agent = runner(Served::new(Ok(both(BoxLayerMode::Append)?)));
    let job = job("codex", JobKind::Agent);
    agent.load_profile(&job, "boxa").await?;
    let spec = agent.agent_spec(&job, &cwd, &home);
    let codex_home = env_dir(&spec, "CODEX_HOME")?;
    let text = std::fs::read(codex_home.join("AGENTS.md"))?;
    assert!(text.starts_with(PLATFORM_TEXT.as_bytes()));
    assert_eq!(text, composed_for(RunnerKind::Codex)?);
    Ok(())
}

#[tokio::test]
async fn a_codex_job_on_the_default_bundle_writes_no_agents_md_in_its_codex_home() -> TestResult {
    let dir = TempDir::new()?;
    let cwd = dir.path().join("work");
    let agent = runner(Served::new(Ok(GetJobLayersReply::default())));
    let job = job("codex", JobKind::Agent);
    let spec = agent.agent_spec(&job, &cwd, &dir.path().join("home"));
    let codex_home = env_dir(&spec, "CODEX_HOME")?;
    assert!(codex_home.join("config.toml").is_file());
    assert!(!codex_home.join("AGENTS.md").exists());
    Ok(())
}

#[tokio::test]
async fn claude_reads_claude_md_from_the_config_dir_it_is_started_with() -> TestResult {
    let dir = TempDir::new()?;
    let agent = runner(Served::new(Ok(both(BoxLayerMode::Append)?)));
    let job = job("claude", JobKind::Agent);
    agent.load_profile(&job, "boxa").await?;
    let bundle = layered(&both(BoxLayerMode::Append)?, RunnerKind::Claude)?;
    let job_dir = JobDir::create(dir.path(), "job1", &bundle)?;
    let spec = agent.agent_spec(&job, &dir.path().join("work"), &job_dir.home());
    assert_eq!(spec.stamp.bundle_sha, bundle.sha256());
    let config = env_dir(&spec, "CLAUDE_CONFIG_DIR")?;
    let text = std::fs::read_to_string(config.join("CLAUDE.md"))?;
    assert!(text.starts_with(PLATFORM_TEXT));
    assert!(text.ends_with(BOX_TEXT));
    assert_eq!(Some(text), file(&bundle, "CLAUDE.md"));
    Ok(())
}

#[tokio::test]
async fn kimi_reads_agents_md_from_the_kimi_code_home_it_is_started_with() -> TestResult {
    let dir = TempDir::new()?;
    let cwd = dir.path().join("work");
    let agent = runner(Served::new(Ok(both(BoxLayerMode::Append)?)));
    let job = job("kimi", JobKind::Agent);
    agent.load_profile(&job, "boxa").await?;
    let spec = agent.agent_spec(&job, &cwd, &dir.path().join("home"));
    let kimi_home = env_dir(&spec, "KIMI_CODE_HOME")?;
    let text = std::fs::read(kimi_home.join("AGENTS.md"))?;
    assert!(text.starts_with(PLATFORM_TEXT.as_bytes()));
    assert_eq!(text, composed_for(RunnerKind::Kimi)?);
    Ok(())
}

#[tokio::test]
async fn a_kimi_job_on_the_default_bundle_keeps_an_empty_kimi_code_home() -> TestResult {
    let dir = TempDir::new()?;
    let agent = runner(Served::new(Ok(GetJobLayersReply::default())));
    let job = job("kimi", JobKind::Agent);
    let spec = agent.agent_spec(&job, &dir.path().join("work"), &dir.path().join("home"));
    let kimi_home = env_dir(&spec, "KIMI_CODE_HOME")?;
    assert_eq!(std::fs::read_dir(&kimi_home)?.count(), 0);
    Ok(())
}

#[test]
fn a_kimi_home_that_fails_after_writing_agents_md_leaves_nothing() -> TestResult {
    let root = TempDir::new()?;
    let built = fleetd::agent::kimi::KimiHome::create(
        root.path(),
        "job1",
        1,
        Some(u32::MAX - 1),
        Some(b"rules"),
    );
    assert!(built.is_err());
    assert!(root.path().join(".kimi").is_dir());
    assert!(!root.path().join(".kimi").join("job1.1").exists());
    Ok(())
}

fn no_profile_permissions(
    bundle: &Bundle,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let applied = apply_layered(
        &Profile::default(),
        &[],
        bundle,
        &ceilings(),
        "do it",
        &Instructions::default(),
    )?;
    let raw = file(&applied.bundle, "settings.json").ok_or("no settings.json")?;
    let value: serde_json::Value = serde_json::from_str(&raw)?;
    Ok(value.get("permissions").cloned().ok_or("no permissions")?)
}

#[test]
fn a_no_profile_job_keeps_the_custom_bundle_permissions_with_the_floor() -> TestResult {
    let settings = serde_json::json!({
        "permissions": {
            "allow": ["Read", "Bash(git push origin)"],
            "deny": ["Bash(rm *)"],
            "defaultMode": "plan",
            "additionalDirectories": ["/srv/shared"],
        }
    });
    let bundle = Bundle::from_files([("settings.json", serde_json::to_vec(&settings)?)])?;
    let permissions = no_profile_permissions(&bundle)?;
    assert_eq!(
        permissions.get("defaultMode"),
        Some(&serde_json::json!("plan"))
    );
    assert_eq!(
        permissions.get("additionalDirectories"),
        Some(&serde_json::json!(["/srv/shared"]))
    );
    let deny = permissions
        .get("deny")
        .and_then(serde_json::Value::as_array)
        .ok_or("no deny")?;
    assert!(deny.contains(&serde_json::json!("Bash(rm *)")));
    for entry in fleetd::floor::FLOOR_DENY {
        assert!(deny.contains(&serde_json::json!(entry)), "missing {entry}");
    }
    let allow = permissions
        .get("allow")
        .and_then(serde_json::Value::as_array)
        .ok_or("no allow")?;
    assert!(allow.contains(&serde_json::json!("Read")));
    assert!(!allow.contains(&serde_json::json!("Bash(git push origin)")));
    Ok(())
}

#[test]
fn a_no_profile_job_on_the_stock_bundle_gets_the_floor() -> TestResult {
    let permissions = no_profile_permissions(&Bundle::default())?;
    let deny = permissions
        .get("deny")
        .and_then(serde_json::Value::as_array)
        .ok_or("no deny")?;
    for entry in fleetd::floor::FLOOR_DENY {
        assert!(deny.contains(&serde_json::json!(entry)), "missing {entry}");
    }
    let allow = permissions
        .get("allow")
        .and_then(serde_json::Value::as_array)
        .ok_or("no allow")?;
    for entry in fleetd::floor::FLOOR_ALLOW {
        assert!(allow.contains(&serde_json::json!(entry)), "missing {entry}");
    }
    Ok(())
}
