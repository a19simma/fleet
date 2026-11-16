//! Journaled apply engine behind `fleet profile use` and `fleet profile recover` (ADR-0075).
//!
//! A switch writes `journal.json` first, stages the new units in `<T>/.fleet-stage-<txn>/`,
//! copies the old manifest, pointer and `settings.json` to `aside/<txn>/`, then per unit
//! renames the old unit to `<T>/.fleet-aside-<txn>/` and the staged unit into place. It then
//! writes `settings.json`, the Applied manifest and the active pointer, marks the journal
//! committed and deletes the aside and stage directories. [`recover`] rolls a staged journal
//! back and a committed one forward. [`DriftMode`] says whether Drift refuses the switch, is
//! captured into a new Local ref, or is discarded. Every path the engine moves or deletes in
//! the Target comes from the plan or the journal through [`LocalPath`]. Drift and the Baseline
//! are captured before the journal, which lists their refs. The switch adds those refs at its
//! commit point and a rollback drops them, so a failed switch leaves no ref behind.

mod baseline;
mod drift;
mod fs;
mod record;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fleet_core::profile::local_path::LocalPath;
use fleet_core::profile::projection::{
    self, AGENTS_DIR, CLAUDE_MD, CTX_DIR, Owned, PlanError, PlanInput, Prior, SKILLS_DIR,
    TargetKind, TargetSnapshot, Trust,
};
use fleet_core::{
    BoxLayer, Composed, MAX_FILE_BYTES, MAX_TOTAL_BYTES, PlatformLayerText, Profile, ProfileHash,
    compose,
};
use fleet_proto::MAX_PROFILE_JSON_BYTES;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub use fs::{Entry, Fs, RealFs};
pub use record::Manifest;
use record::{Journal, JournalRef, Phase, Txn, Unit, active_json, parse_strict};

use crate::CliError;
use crate::profile::local::{
    CAP, HOSTILE_PATH, MANAGED_BLOCK, NAME_TAKEN, SETTINGS, SYMLINK, UNKNOWN_REF, capture_refusal,
    scan_secrets, target_id,
};
use crate::profile_store::{AddRef, RefEntry, RefName, Refs, Store, StoreLock};

/// Exit 4: the journal is malformed or names a path the guard refuses; it is kept.
pub const JOURNAL_INVALID: &str =
    "refused: the switch journal is not valid and is kept for inspection";
/// Exit 4: the Profile would replace an unowned file or skill directory with other content.
pub const UNOWNED: &str = "refused: the target holds an unowned file the profile would replace";
/// Exit 4: the Target differs from its Applied manifest.
pub const DRIFT: &str = "refused: the target differs from the applied profile";
/// Exit 4: the Baseline of the Target cannot be captured without loss.
pub const BASELINE: &str = "refused: the baseline of the target cannot be captured";
/// Exit 5: the Profile cannot be planned onto the Target.
pub const PLAN: &str = "refused: the profile cannot be applied to the target";
/// Exit 5: the Profile imports a file outside the Target without `--trust`.
pub const NEEDS_TRUST: &str =
    "refused: the profile imports a file outside the target: pass --trust";
/// Exit 5: the Applied manifest is malformed.
pub const STATE: &str = "refused: the applied manifest of the target is not valid";
/// Exit 4: a dry run found a switch journal that [`recover`] has to finish first.
pub const PENDING: &str = "refused: an interrupted switch is pending: run fleet profile recover";

const CAPTURE_ORIGIN: &str = "local";
const CAPTURE_PROVENANCE: &str = "capture-drift";

const TARGETS_DIR: &str = "targets";
const MANIFEST_FILE: &str = "manifest.json";
const ACTIVE_FILE: &str = "active";
const JOURNAL_FILE: &str = "journal.json";
const ASIDE_DIR: &str = "aside";
const SETTINGS_FILE: &str = "settings.json";
const STAGE_PREFIX: &str = ".fleet-stage-";
const ASIDE_PREFIX: &str = ".fleet-aside-";
const SETTINGS_TMP_PREFIX: &str = ".settings.json.fleet-";
const TMP_SUFFIX: &str = ".tmp";
const UNITS_DIR: &str = "units";
const DISCARD_DIR: &str = "discard";
const MAX_WALK_ENTRIES: usize = 1024;

/// What a finished switch applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The hash of the applied Profile.
    pub hash: ProfileHash,
    /// `allow` rules held back for lack of `--trust`.
    pub withheld_allow: Vec<String>,
    /// The hash stored under the [`DriftMode::Capture`] name, when there was Drift to capture.
    pub captured: Option<ProfileHash>,
}

/// A ref the switch journals and adds at its commit point.
struct Pending {
    name: RefName,
    entry: RefEntry,
    profile: Profile,
    taken: &'static str,
}

/// What a switch does when the Target has Drift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftMode {
    /// Refuse the switch with [`DRIFT`]; the default.
    Refuse,
    /// Capture the live Target as a new Local ref of this name, then switch.
    Capture(RefName),
    /// Switch anyway: the Profile overwrites the drifted owned files and keys.
    Discard,
}

/// The instruction layers `fleet profile use --with-layer` composes, read and re-hashed from
/// the local store (ADR-0080).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layers {
    /// The Platform layer; skipped when the Profile turns it off.
    pub platform: Option<PlatformLayerText>,
    /// The Box layer, in its mode.
    pub box_layer: Option<BoxLayer>,
}

/// How [`switch_layered`] and [`preview_layered`] treat Drift and layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchOptions {
    /// What to do on Drift.
    pub mode: DriftMode,
    /// The layers to compose into `CLAUDE.md`; `None` applies the Profile text only.
    pub layers: Option<Layers>,
}

/// What a dry run of a switch found. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// The hash of the Profile the switch would apply.
    pub hash: ProfileHash,
    /// The drifted paths, sorted, as [`drifted_paths`] reports them.
    pub drift: Vec<String>,
    /// Whether the switch would capture a Baseline first.
    pub first: bool,
    /// `allow` rules the switch would hold back for lack of `--trust`.
    pub withheld_allow: Vec<String>,
}

/// What [`recover`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovered {
    /// No journal: no switch was interrupted.
    Nothing,
    /// A journal before the commit point: the Target holds the old Profile again.
    RolledBack,
    /// A committed journal: the cleanup finished.
    RolledForward,
}

struct Paths {
    target: PathBuf,
    state: PathBuf,
}

impl Paths {
    fn new(store: &Store, target: &Path) -> Self {
        Self {
            target: target.to_path_buf(),
            state: store.root().join(TARGETS_DIR).join(target_id(target)),
        }
    }

    fn journal(&self) -> PathBuf {
        self.state.join(JOURNAL_FILE)
    }

    fn manifest(&self) -> PathBuf {
        self.state.join(MANIFEST_FILE)
    }

    fn active(&self) -> PathBuf {
        self.state.join(ACTIVE_FILE)
    }

    fn store_aside(&self, txn: &Txn) -> PathBuf {
        self.state.join(ASIDE_DIR).join(txn.as_str())
    }

    fn stage(&self, txn: &Txn) -> PathBuf {
        self.target.join(format!("{STAGE_PREFIX}{}", txn.as_str()))
    }

    fn target_aside(&self, txn: &Txn) -> PathBuf {
        self.target.join(format!("{ASIDE_PREFIX}{}", txn.as_str()))
    }

    fn settings_tmp(&self, txn: &Txn) -> PathBuf {
        settings_tmp_in(&self.target, txn)
    }
}

fn settings_tmp_in(dir: &Path, txn: &Txn) -> PathBuf {
    dir.join(format!("{SETTINGS_TMP_PREFIX}{}", txn.as_str()))
}

fn under(root: &Path, path: &LocalPath) -> PathBuf {
    path.as_str()
        .split('/')
        .fold(root.to_path_buf(), |acc, part| acc.join(part))
}

fn tmp_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(TMP_SUFFIX);
    PathBuf::from(name)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn plan_error(e: PlanError) -> CliError {
    CliError::Content(match e {
        PlanError::ImportNeedsTrust => NEEDS_TRUST,
        PlanError::ManagedBlock => MANAGED_BLOCK,
        PlanError::SettingsShape => SETTINGS,
        PlanError::Path(_) => HOSTILE_PATH,
        PlanError::ComposedTooLarge => CAP,
        _ => PLAN,
    })
}

fn new_txn() -> Result<Txn, CliError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let low = u64::try_from(nanos & u128::from(u64::MAX)).unwrap_or(0);
    Txn::new(format!("{:x}{low:x}", std::process::id()))
        .ok_or_else(|| CliError::Io(std::io::ErrorKind::InvalidData.into()))
}

fn write_atomic(fs: &impl Fs, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = tmp_of(path);
    fs.write(&tmp, bytes)?;
    fs.rename(&tmp, path)?;
    path.parent().map_or(Ok(()), |dir| fs.sync_dir(dir))
}

fn read_file(fs: &impl Fs, path: &Path, cap: usize) -> Result<Vec<u8>, CliError> {
    let bytes = fs.read(path, cap)?;
    if bytes.len() > cap {
        return Err(CliError::Content(CAP));
    }
    Ok(bytes)
}

fn ensure_parent(fs: &impl Fs, path: &Path) -> std::io::Result<()> {
    path.parent().map_or(Ok(()), |dir| fs.create_dir_all(dir))
}

fn remove_dir_if_present(fs: &impl Fs, path: &Path) -> std::io::Result<()> {
    if fs.entry(path)? == Entry::Dir {
        fs.remove_dir_all(path)?;
    }
    Ok(())
}

fn remove_file_if_present(fs: &impl Fs, path: &Path) -> std::io::Result<()> {
    if fs.entry(path)? == Entry::File {
        fs.remove_file(path)?;
    }
    Ok(())
}

#[derive(Default)]
struct Walk {
    files: BTreeMap<String, Vec<u8>>,
    entries: usize,
    total: usize,
}

impl Walk {
    fn visit(&mut self, fs: &impl Fs, root: &Path, rel: &str) -> Result<(), CliError> {
        let path = rel
            .split('/')
            .fold(root.to_path_buf(), |acc, p| acc.join(p));
        match fs.entry(&path)? {
            Entry::Absent => Ok(()),
            Entry::Symlink | Entry::Other => Err(CliError::Content(SYMLINK)),
            Entry::Dir => {
                let mut names = fs.list(&path, MAX_WALK_ENTRIES)?;
                self.entries += names.len();
                if self.entries > MAX_WALK_ENTRIES {
                    return Err(CliError::Content(CAP));
                }
                names.sort();
                for name in names {
                    self.visit(fs, root, &format!("{rel}/{name}"))?;
                }
                Ok(())
            }
            Entry::File => {
                let bytes = read_file(fs, &path, MAX_FILE_BYTES)?;
                self.total += bytes.len();
                if self.total > MAX_TOTAL_BYTES {
                    return Err(CliError::Content(CAP));
                }
                self.files.insert(rel.to_owned(), bytes);
                Ok(())
            }
        }
    }
}

fn settings_bytes(fs: &impl Fs, target: &Path) -> Result<Option<Vec<u8>>, CliError> {
    let link = target.join(SETTINGS_FILE);
    match fs.entry(&link)? {
        Entry::Absent => Ok(None),
        Entry::File | Entry::Symlink => {
            let resolved = fs.canonicalize(&link)?;
            if fs.entry(&resolved)? != Entry::File {
                return Err(CliError::Content(SETTINGS));
            }
            read_file(fs, &resolved, MAX_PROFILE_JSON_BYTES).map(Some)
        }
        Entry::Dir | Entry::Other => Err(CliError::Content(SETTINGS)),
    }
}

fn read_target(fs: &impl Fs, target: &Path) -> Result<TargetSnapshot, CliError> {
    let mut walk = Walk::default();
    for area in [CLAUDE_MD, SKILLS_DIR, AGENTS_DIR, CTX_DIR] {
        walk.visit(fs, target, area)?;
    }
    let settings = match settings_bytes(fs, target)? {
        Some(bytes) => Some(parse_strict(&bytes).ok_or(CliError::Content(SETTINGS))?),
        None => None,
    };
    Ok(TargetSnapshot {
        files: walk.files,
        settings,
    })
}

fn read_manifest(fs: &impl Fs, paths: &Paths) -> Result<Option<Manifest>, CliError> {
    let path = paths.manifest();
    match fs.entry(&path)? {
        Entry::Absent => Ok(None),
        Entry::File => {
            let bytes = read_file(fs, &path, MAX_PROFILE_JSON_BYTES)?;
            Manifest::parse(&bytes)
                .map(Some)
                .ok_or(CliError::Content(STATE))
        }
        _ => Err(CliError::Content(STATE)),
    }
}

/// Reads the Applied manifest of `target`, `None` before the first switch.
///
/// # Errors
///
/// Returns [`CliError::Content`] with [`STATE`] for a malformed manifest, or an I/O error.
pub fn manifest(fs: &impl Fs, store: &Store, target: &Path) -> Result<Option<Manifest>, CliError> {
    read_manifest(fs, &Paths::new(store, target))
}

fn render_settings(value: &Value) -> Result<Vec<u8>, CliError> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|_| CliError::Content(SETTINGS))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_settings(fs: &impl Fs, paths: &Paths, txn: &Txn, bytes: &[u8]) -> Result<(), CliError> {
    let link = paths.target.join(SETTINGS_FILE);
    let existing = fs.entry(&link)? != Entry::Absent;
    let resolved = if existing {
        fs.canonicalize(&link)?
    } else {
        link
    };
    let dir = resolved
        .parent()
        .ok_or(CliError::Content(SETTINGS))?
        .to_path_buf();
    let tmp = settings_tmp_in(&dir, txn);
    let result = (|| {
        fs.write(&tmp, bytes)?;
        if existing {
            fs.copy_mode(&resolved, &tmp)?;
        }
        fs.rename(&tmp, &resolved)?;
        fs.sync_dir(&dir)
    })();
    if result.is_err() {
        let _ = remove_file_if_present(fs, &tmp);
    }
    Ok(result?)
}

/// The paths of `target` that drifted from its Applied manifest, sorted; empty before the
/// first switch. Settings Drift is reported as `settings.json`.
///
/// # Errors
///
/// Returns [`CliError::Content`] for a malformed manifest, a store failure, a symlink or a cap
/// in the Target, or an I/O error.
pub fn drifted_paths(fs: &impl Fs, store: &Store, target: &Path) -> Result<Vec<String>, CliError> {
    let Some(applied) = read_manifest(fs, &Paths::new(store, target))? else {
        return Ok(Vec::new());
    };
    let active = store.get(&applied.hash).map_err(CliError::from)?;
    let snapshot = read_target(fs, target)?;
    Ok(drift::drifted_paths(&applied, &active, &snapshot))
}

struct Prepared {
    hash: ProfileHash,
    previous: Option<Manifest>,
    snapshot: TargetSnapshot,
    plan: projection::Plan,
    drift: Vec<String>,
    captured: Option<Profile>,
}

fn capture_drift(snapshot: &TargetSnapshot) -> Result<Profile, CliError> {
    let captured = projection::capture(TargetKind::User, snapshot).map_err(capture_refusal)?;
    scan_secrets(&captured.profile)?;
    Ok(captured.profile)
}

fn compose_user(profile: &Profile, layers: &Layers) -> Result<Composed, CliError> {
    let context: Vec<(&str, &str)> = profile
        .context_files
        .iter()
        .map(|c| (c.path.as_str(), c.text.as_str()))
        .collect();
    compose(
        layers.platform.as_ref(),
        profile.platform_layer,
        profile.claude_md.as_deref().unwrap_or_default(),
        layers.box_layer.as_ref(),
        CTX_DIR,
        &context,
    )
    .map_err(|_| CliError::Content(CAP))
}

fn prepare(
    fs: &impl Fs,
    store: &Store,
    paths: &Paths,
    name: &RefName,
    trust: Trust,
    options: &SwitchOptions,
) -> Result<Prepared, CliError> {
    let mode = &options.mode;
    let refs = store.read_refs().map_err(CliError::from)?;
    let hash = refs.get(name).ok_or(CliError::Refused(UNKNOWN_REF))?.hash;
    let profile = store.get(&hash).map_err(CliError::from)?;
    let previous = read_manifest(fs, paths)?;
    let owned = previous
        .as_ref()
        .map_or_else(Owned::default, |m| m.owned.clone());
    let snapshot = read_target(fs, &paths.target)?;
    let drift = match &previous {
        Some(applied) => {
            let active = store.get(&applied.hash).map_err(CliError::from)?;
            drift::drifted_paths(applied, &active, &snapshot)
        }
        None => Vec::new(),
    };
    if !drift.is_empty() && *mode == DriftMode::Refuse {
        return Err(CliError::Conflict(DRIFT));
    }
    let captured = match mode {
        DriftMode::Capture(new) if !drift.is_empty() => {
            if refs.get(new).is_some() {
                return Err(CliError::Conflict(NAME_TAKEN));
            }
            Some(capture_drift(&snapshot)?)
        }
        DriftMode::Capture(_) | DriftMode::Refuse | DriftMode::Discard => None,
    };
    let composed = options
        .layers
        .as_ref()
        .map(|layers| compose_user(&profile, layers))
        .transpose()?;
    let plan = projection::apply_plan(&PlanInput {
        kind: TargetKind::User,
        profile: &profile,
        target: &snapshot,
        owned: &owned,
        trust,
        composed: composed.as_ref(),
        legacy: &[],
    })
    .map_err(plan_error)?;
    if plan.writes.iter().any(|w| w.prior == Prior::Conflict) {
        return Err(CliError::Conflict(UNOWNED));
    }
    Ok(Prepared {
        hash,
        previous,
        snapshot,
        plan,
        drift,
        captured,
    })
}

fn drift_ref(name: &RefName, profile: Profile) -> Pending {
    Pending {
        name: name.clone(),
        entry: RefEntry {
            hash: profile.hash(),
            origin: CAPTURE_ORIGIN.to_owned(),
            provenance: CAPTURE_PROVENANCE.to_owned(),
        },
        profile,
        taken: NAME_TAKEN,
    }
}

fn commit_ref(store: &Store, lock: &StoreLock, pending: &Pending) -> Result<(), CliError> {
    match store
        .add_ref(
            lock,
            pending.name.clone(),
            &pending.profile,
            pending.entry.clone(),
        )
        .map_err(CliError::from)?
    {
        AddRef::New | AddRef::Same => Ok(()),
        AddRef::NameTaken => Err(CliError::Conflict(pending.taken)),
    }
}

fn drop_refs(store: &Store, lock: &StoreLock, written: &[JournalRef]) -> Result<(), CliError> {
    if written.is_empty() {
        return Ok(());
    }
    let refs = store.read_refs().map_err(CliError::from)?;
    let mut kept = Refs::default();
    let mut dropped = false;
    for (name, entry) in refs.iter() {
        if written.iter().any(|w| w.name == *name && w.entry == *entry) {
            dropped = true;
        } else {
            kept.insert(name.clone(), entry.clone());
        }
    }
    if dropped {
        store.write_refs(lock, &kept).map_err(CliError::from)?;
    }
    Ok(())
}

/// Plans the switch of `target` to `name` with the checks of [`switch_with`] and writes
/// nothing: no lock, no recovery, no capture, no Baseline.
///
/// # Errors
///
/// Returns [`CliError::Conflict`] with [`PENDING`] when a switch journal exists, and the
/// refusals of [`switch_with`] otherwise.
pub fn preview(
    fs: &impl Fs,
    store: &Store,
    target: &Path,
    name: &RefName,
    trust: Trust,
    mode: &DriftMode,
) -> Result<Preview, CliError> {
    let options = SwitchOptions {
        mode: mode.clone(),
        layers: None,
    };
    preview_layered(fs, store, target, name, trust, &options)
}

/// [`preview`] with layers: plans the switch of `target` to `name` composing
/// `options.layers` into `CLAUDE.md`, and writes nothing.
///
/// # Errors
///
/// Returns the errors of [`preview`], and [`CliError::Content`] with `CAP` when the
/// composed text is over [`fleet_core::MAX_INSTRUCTION_BYTES`].
pub fn preview_layered(
    fs: &impl Fs,
    store: &Store,
    target: &Path,
    name: &RefName,
    trust: Trust,
    options: &SwitchOptions,
) -> Result<Preview, CliError> {
    let paths = Paths::new(store, target);
    if fs.entry(&paths.journal())? != Entry::Absent {
        return Err(CliError::Conflict(PENDING));
    }
    let prepared = prepare(fs, store, &paths, name, trust, options)?;
    Ok(Preview {
        hash: prepared.hash,
        drift: prepared.drift,
        first: prepared.previous.is_none(),
        withheld_allow: prepared.plan.withheld_allow,
    })
}

/// Applies the Local ref `name` to `target` and refuses Drift: [`switch_with`] under
/// [`DriftMode::Refuse`].
///
/// # Errors
///
/// Returns the errors of [`switch_with`].
pub fn switch(
    fs: &impl Fs,
    store: &Store,
    lock: &StoreLock,
    target: &Path,
    name: &RefName,
    trust: Trust,
) -> Result<Applied, CliError> {
    switch_with(fs, store, lock, target, name, trust, &DriftMode::Refuse)
}

/// Applies the Local ref `name` to `target`, finishing an interrupted switch first.
///
/// `target` is the canonical Target path. Drift against the Applied manifest is handled as
/// `mode` says: refused, captured under a new Local ref, or overwritten. [`DriftMode::Capture`]
/// captures only when there is Drift, and runs the secret scan. The switch refuses an unowned
/// file with other bytes. Before the first switch on a Target it captures the Baseline, which
/// holds every unowned unit the switch adopts or overwrites; an unowned skill directory with
/// other content is then overwritten. The journal lists the capture and Baseline refs, the
/// switch adds them just before its commit point, and a rollback drops them. On a failure the
/// engine rolls the switch back before it returns; when that fails too, the journal stays and
/// [`recover`] finishes the job. Once the switch commits it reports success, and a cleanup
/// that fails after that point is left to [`recover`].
///
/// # Errors
///
/// Returns [`CliError::Conflict`] for refused Drift, an unowned collision, a Baseline that
/// cannot be captured, a capture name that exists or an invalid journal,
/// [`CliError::Content`] for a refused plan, a secret in a capture, a store failure or a cap,
/// and [`CliError::Refused`] for an unknown ref.
pub fn switch_with(
    fs: &impl Fs,
    store: &Store,
    lock: &StoreLock,
    target: &Path,
    name: &RefName,
    trust: Trust,
    mode: &DriftMode,
) -> Result<Applied, CliError> {
    let options = SwitchOptions {
        mode: mode.clone(),
        layers: None,
    };
    switch_layered(fs, store, lock, target, name, trust, &options)
}

/// [`switch_with`] with layers composed into `CLAUDE.md`.
///
/// When `options.layers` is set, `CLAUDE.md` holds the text composed by
/// [`fleet_core::compose`] in the order Platform, Profile, Box, then one
/// `@fleet-ctx/<path>` line per context file, all inside the managed block. The Platform layer
/// is skipped when the Profile turns it off, and a Box layer in replace mode takes the place of
/// the Profile text. Ownership matches [`switch_with`]: with Profile `CLAUDE.md` text the file
/// is owned whole and holds only the block; without it the file stays Block-owned and user
/// text above and below the block is kept byte for byte. The manifest records the composed
/// bytes, so Drift, the journal and [`recover`] cover them.
///
/// # Errors
///
/// Returns the errors of [`switch_with`], and [`CliError::Content`] with `CAP` when the
/// composed text is over [`fleet_core::MAX_INSTRUCTION_BYTES`].
pub fn switch_layered(
    fs: &impl Fs,
    store: &Store,
    lock: &StoreLock,
    target: &Path,
    name: &RefName,
    trust: Trust,
    options: &SwitchOptions,
) -> Result<Applied, CliError> {
    let mode = &options.mode;
    recover(fs, store, lock, target)?;
    let paths = Paths::new(store, target);
    let Prepared {
        hash,
        previous,
        snapshot,
        plan,
        captured,
        ..
    } = prepare(fs, store, &paths, name, trust, options)?;
    let mut pending = Vec::new();
    if let (DriftMode::Capture(new), Some(profile)) = (mode, captured) {
        pending.push(drift_ref(new, profile));
    }
    let captured = pending.first().map(|p| p.entry.hash);
    if previous.is_none()
        && let Some(base) = baseline::capture(store, target, &plan, &snapshot)?
    {
        pending.push(base);
    }
    let journal = Journal {
        txn: new_txn()?,
        target: Some(target.to_path_buf()),
        refs: pending
            .iter()
            .map(|p| JournalRef {
                name: p.name.clone(),
                entry: p.entry.clone(),
            })
            .collect(),
        name: name.clone(),
        from: previous.map(|m| m.hash),
        to: hash,
        phase: Phase::Staged,
        units: units(fs, &paths, &plan)?,
        settings_old: match plan.settings {
            Some(_) => Some(fs.entry(&target.join(SETTINGS_FILE))? != Entry::Absent),
            None => None,
        },
        manifest_old: fs.entry(&paths.manifest())? != Entry::Absent,
        active_old: fs.entry(&paths.active())? != Entry::Absent,
    };
    let result = run(fs, store, lock, &paths, &plan, journal, &pending);
    if result.is_err() {
        let _ = finish(fs, store, lock, &paths);
    }
    result.map(|()| Applied {
        hash,
        withheld_allow: plan.withheld_allow,
        captured,
    })
}

fn units(fs: &impl Fs, paths: &Paths, plan: &projection::Plan) -> Result<Vec<Unit>, CliError> {
    let removes = plan.removes.iter().map(|u| (u, false));
    let writes = plan.writes.iter().map(|w| (&w.unit, true));
    let mut out = Vec::new();
    for (unit, new) in removes.chain(writes) {
        let path = LocalPath::new(unit).map_err(|_| CliError::Content(HOSTILE_PATH))?;
        let old = fs.entry(&under(&paths.target, &path))? != Entry::Absent;
        if old || new {
            out.push(Unit { path, old, new });
        }
    }
    Ok(out)
}

fn copy_aside(fs: &impl Fs, from: &Path, to: &Path) -> Result<(), CliError> {
    let bytes = read_file(fs, from, MAX_PROFILE_JSON_BYTES)?;
    Ok(write_atomic(fs, to, &bytes)?)
}

fn run(
    fs: &impl Fs,
    store: &Store,
    lock: &StoreLock,
    paths: &Paths,
    plan: &projection::Plan,
    mut journal: Journal,
    pending: &[Pending],
) -> Result<(), CliError> {
    let txn = journal.txn.clone();
    fs.create_dir_all(&paths.state)?;
    write_atomic(fs, &paths.journal(), &journal.to_json())?;

    let stage = paths.stage(&txn);
    for file in plan.writes.iter().flat_map(|w| &w.files) {
        let path = LocalPath::new(&file.path).map_err(|_| CliError::Content(HOSTILE_PATH))?;
        let staged = under(&stage, &path);
        ensure_parent(fs, &staged)?;
        fs.write(&staged, &file.bytes)?;
    }

    let aside = paths.store_aside(&txn);
    fs.create_dir_all(&aside)?;
    if journal.manifest_old {
        copy_aside(fs, &paths.manifest(), &aside.join(MANIFEST_FILE))?;
    }
    if journal.active_old {
        copy_aside(fs, &paths.active(), &aside.join(ACTIVE_FILE))?;
    }
    if journal.settings_old == Some(true) {
        let bytes = settings_bytes(fs, &paths.target)?.unwrap_or_default();
        write_atomic(fs, &aside.join(SETTINGS_FILE), &bytes)?;
    }

    let kept = paths.target_aside(&txn).join(UNITS_DIR);
    for unit in &journal.units {
        let live = under(&paths.target, &unit.path);
        if unit.old {
            let away = under(&kept, &unit.path);
            ensure_parent(fs, &away)?;
            fs.rename(&live, &away)?;
        }
        if unit.new {
            ensure_parent(fs, &live)?;
            fs.rename(&under(&stage, &unit.path), &live)?;
        }
    }
    fs.sync_dir(&paths.target)?;

    let settings = match &plan.settings {
        Some(value) => {
            let bytes = render_settings(value)?;
            write_settings(fs, paths, &txn, &bytes)?;
            Some(sha256_hex(&bytes))
        }
        None => None,
    };

    let manifest = Manifest {
        name: journal.name.clone(),
        hash: journal.to,
        owned: plan.owned.clone(),
        files: read_back(fs, paths, plan)?,
        settings,
    };
    write_atomic(fs, &paths.manifest(), &manifest.to_json())?;
    write_atomic(
        fs,
        &paths.active(),
        &active_json(&journal.name, &journal.to),
    )?;
    for each in pending {
        commit_ref(store, lock, each)?;
    }

    journal.phase = Phase::Committed;
    write_atomic(fs, &paths.journal(), &journal.to_json())?;
    let _ = cleanup(fs, paths, &txn);
    Ok(())
}

fn read_back(
    fs: &impl Fs,
    paths: &Paths,
    plan: &projection::Plan,
) -> Result<BTreeMap<String, String>, CliError> {
    let mut files = BTreeMap::new();
    for file in plan.writes.iter().flat_map(|w| &w.files) {
        let path = LocalPath::new(&file.path).map_err(|_| CliError::Content(HOSTILE_PATH))?;
        let bytes = read_file(fs, &under(&paths.target, &path), MAX_FILE_BYTES)?;
        files.insert(file.path.clone(), sha256_hex(&bytes));
    }
    Ok(files)
}

fn cleanup(fs: &impl Fs, paths: &Paths, txn: &Txn) -> Result<(), CliError> {
    remove_dir_if_present(fs, &paths.stage(txn))?;
    remove_dir_if_present(fs, &paths.target_aside(txn))?;
    remove_file_if_present(fs, &paths.settings_tmp(txn))?;
    let link = paths.target.join(SETTINGS_FILE);
    if fs.entry(&link)? != Entry::Absent
        && let Some(dir) = fs
            .canonicalize(&link)
            .ok()
            .as_deref()
            .and_then(Path::parent)
    {
        remove_file_if_present(fs, &settings_tmp_in(dir, txn))?;
    }
    remove_dir_if_present(fs, &paths.store_aside(txn))?;
    fs.remove_file(&paths.journal())?;
    fs.sync_dir(&paths.state)?;
    Ok(())
}

fn restore_record(fs: &impl Fs, live: &Path, copy: &Path, old: bool) -> Result<(), CliError> {
    if old {
        if fs.entry(copy)? == Entry::File {
            copy_aside(fs, copy, live)?;
        }
    } else {
        remove_file_if_present(fs, live)?;
    }
    Ok(())
}

fn roll_back(
    fs: &impl Fs,
    store: &Store,
    lock: &StoreLock,
    paths: &Paths,
    journal: &Journal,
) -> Result<(), CliError> {
    let txn = &journal.txn;
    let kept = paths.target_aside(txn).join(UNITS_DIR);
    let discard = paths.target_aside(txn).join(DISCARD_DIR);
    for unit in journal.units.iter().rev() {
        let live = under(&paths.target, &unit.path);
        let away = under(&kept, &unit.path);
        let live_there = fs.entry(&live)? != Entry::Absent;
        let away_there = fs.entry(&away)? != Entry::Absent;
        if live_there && (away_there || !unit.old) {
            let trash = under(&discard, &unit.path);
            ensure_parent(fs, &trash)?;
            fs.rename(&live, &trash)?;
        }
        if away_there {
            fs.rename(&away, &live)?;
        }
    }
    fs.sync_dir(&paths.target)?;

    let aside = paths.store_aside(txn);
    if let Some(old) = journal.settings_old {
        let copy = aside.join(SETTINGS_FILE);
        if old {
            if fs.entry(&copy)? == Entry::File {
                let bytes = read_file(fs, &copy, MAX_PROFILE_JSON_BYTES)?;
                write_settings(fs, paths, txn, &bytes)?;
            }
        } else {
            remove_file_if_present(fs, &paths.target.join(SETTINGS_FILE))?;
        }
    }
    restore_record(
        fs,
        &paths.manifest(),
        &aside.join(MANIFEST_FILE),
        journal.manifest_old,
    )?;
    restore_record(
        fs,
        &paths.active(),
        &aside.join(ACTIVE_FILE),
        journal.active_old,
    )?;
    drop_refs(store, lock, &journal.refs)
}

fn read_journal(fs: &impl Fs, path: &Path) -> Result<Option<Journal>, CliError> {
    let bytes = match fs.entry(path)? {
        Entry::Absent => return Ok(None),
        Entry::File => read_file(fs, path, MAX_PROFILE_JSON_BYTES)
            .map_err(|_| CliError::Conflict(JOURNAL_INVALID))?,
        _ => return Err(CliError::Conflict(JOURNAL_INVALID)),
    };
    Journal::parse(&bytes)
        .map(Some)
        .ok_or(CliError::Conflict(JOURNAL_INVALID))
}

const fn outcome(journal: Option<&Journal>) -> Recovered {
    match journal {
        None => Recovered::Nothing,
        Some(Journal {
            phase: Phase::Committed,
            ..
        }) => Recovered::RolledForward,
        Some(_) => Recovered::RolledBack,
    }
}

fn finish(
    fs: &impl Fs,
    store: &Store,
    lock: &StoreLock,
    paths: &Paths,
) -> Result<Recovered, CliError> {
    for record in [paths.journal(), paths.manifest(), paths.active()] {
        remove_file_if_present(fs, &tmp_of(&record))?;
    }
    let Some(journal) = read_journal(fs, &paths.journal())? else {
        return Ok(Recovered::Nothing);
    };
    let done = outcome(Some(&journal));
    if journal.phase == Phase::Staged {
        roll_back(fs, store, lock, paths, &journal)?;
    }
    cleanup(fs, paths, &journal.txn)?;
    Ok(done)
}

/// Finishes or rolls back an interrupted switch on `target` from its journal. A rollback
/// drops the capture and Baseline refs the journal lists when they still hold its entries.
///
/// # Errors
///
/// Returns [`CliError::Conflict`] with [`JOURNAL_INVALID`] and keeps the journal when it is
/// malformed or names a path the guard refuses; an I/O error leaves the journal for a retry.
pub fn recover(
    fs: &impl Fs,
    store: &Store,
    lock: &StoreLock,
    target: &Path,
) -> Result<Recovered, CliError> {
    finish(fs, store, lock, &Paths::new(store, target))
}

/// What [`recover`] would do on `target`, writing nothing.
///
/// # Errors
///
/// Returns [`CliError::Conflict`] with [`JOURNAL_INVALID`] for a malformed journal.
pub fn pending(fs: &impl Fs, store: &Store, target: &Path) -> Result<Recovered, CliError> {
    let journal = read_journal(fs, &Paths::new(store, target).journal())?;
    Ok(outcome(journal.as_ref()))
}

/// Runs [`recover`] on every Target under the store whose journal names its Target path.
///
/// A journal without a Target path, written before the path was recorded, is left to
/// `fleet profile recover --target`. Returns how many journals were finished.
///
/// # Errors
///
/// Returns [`CliError::Conflict`] with [`JOURNAL_INVALID`] for a malformed journal or one whose
/// Target path does not match its state directory, [`CliError::Content`] with `CAP` past the
/// walk cap of Targets, and the errors of [`recover`].
pub fn recover_all(fs: &impl Fs, store: &Store, lock: &StoreLock) -> Result<usize, CliError> {
    let dir = store.root().join(TARGETS_DIR);
    if fs.entry(&dir)? != Entry::Dir {
        return Ok(0);
    }
    let ids = fs.list(&dir, MAX_WALK_ENTRIES)?;
    if ids.len() > MAX_WALK_ENTRIES {
        return Err(CliError::Content(CAP));
    }
    let mut done = 0;
    for id in ids {
        let Some(journal) = read_journal(fs, &dir.join(&id).join(JOURNAL_FILE))? else {
            continue;
        };
        let Some(target) = journal.target else {
            continue;
        };
        if !target.is_absolute() || target_id(&target) != id {
            return Err(CliError::Conflict(JOURNAL_INVALID));
        }
        if recover(fs, store, lock, &target)? != Recovered::Nothing {
            done += 1;
        }
    }
    Ok(done)
}
