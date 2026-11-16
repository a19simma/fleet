//! Journaled apply engine: fault injection per step, recover, manifest and pointer, Drift
//! and Baseline.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use fleet_cli::CliError;
use fleet_cli::profile::local::target_id;
use fleet_cli::profile::local::{CAP, LOCK_HELD, TAMPERED};
use fleet_cli::profile_apply::{
    DRIFT, DriftMode, Entry, Fs, JOURNAL_INVALID, Layers, RealFs, Recovered, SwitchOptions,
    UNOWNED, manifest, recover, switch, switch_layered,
};
use fleet_cli::profile_store::{
    RefEntry, RefName, Refs, Store, StoreError, StoreLock, resolve_store_root,
};
use fleet_core::profile::projection::Trust;
use fleet_core::{ContextFile, Profile, ProfileHash, Skill};
use sha2::{Digest, Sha256};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Files = BTreeMap<String, Vec<u8>>;

const MAX_STEPS: usize = 200;

fn shown(e: &CliError) -> (u8, String) {
    (e.exit_code(), e.to_string())
}

#[test]
fn the_apply_path_maps_store_errors_through_the_one_conversion() {
    assert_eq!(
        shown(&CliError::from(StoreError::LockHeld)),
        (4, LOCK_HELD.to_owned())
    );
    assert_eq!(
        shown(&CliError::from(StoreError::MissingObject)),
        (5, TAMPERED.to_owned())
    );
    assert_eq!(
        shown(&CliError::from(StoreError::TooLarge)),
        (5, CAP.to_owned())
    );
    assert_eq!(CliError::from(StoreError::InvalidRefName).exit_code(), 2);
}
const USER_SETTINGS: &[u8] =
    b"{\n  \"theme\": \"dark\",\n  \"permissions\": {\"allow\": [\"Bash(ls)\"]}\n}\n";

struct FaultFs {
    real: RealFs,
    calls: Cell<usize>,
    crash_at: usize,
    once: bool,
    faulted: RefCell<Option<(PathBuf, PathBuf)>>,
    last: RefCell<PathBuf>,
}

impl FaultFs {
    fn new(crash_at: usize) -> Self {
        Self {
            real: RealFs,
            calls: Cell::new(0),
            crash_at,
            once: false,
            faulted: RefCell::new(None),
            last: RefCell::new(PathBuf::new()),
        }
    }

    fn once(crash_at: usize) -> Self {
        Self {
            real: RealFs,
            calls: Cell::new(0),
            crash_at,
            once: true,
            faulted: RefCell::new(None),
            last: RefCell::new(PathBuf::new()),
        }
    }

    fn step(&self, path: &Path) -> std::io::Result<()> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        if n != self.crash_at {
            self.last.replace(path.to_path_buf());
        }
        if n == self.crash_at || (!self.once && n > self.crash_at) {
            let last = self.last.replace(path.to_path_buf());
            self.faulted.replace(Some((last, path.to_path_buf())));
            return Err(std::io::Error::other("injected crash"));
        }
        Ok(())
    }
}

impl Fs for FaultFs {
    fn entry(&self, path: &Path) -> std::io::Result<Entry> {
        self.real.entry(path)
    }

    fn list(&self, path: &Path, cap: usize) -> std::io::Result<Vec<String>> {
        self.real.list(path, cap)
    }

    fn read(&self, path: &Path, cap: usize) -> std::io::Result<Vec<u8>> {
        self.real.read(path, cap)
    }

    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        self.real.canonicalize(path)
    }

    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.step(path)?;
        self.real.create_dir_all(path)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        self.step(path)?;
        self.real.write(path, bytes)
    }

    fn copy_mode(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.step(to)?;
        self.real.copy_mode(from, to)
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.step(from)?;
        self.real.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.step(path)?;
        self.real.remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.step(path)?;
        self.real.remove_dir_all(path)
    }

    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.step(path)?;
        self.real.sync_dir(path)
    }
}

fn skill(name: &str, text: &str) -> Skill {
    Skill {
        name: name.to_owned(),
        files: vec![ContextFile {
            path: "SKILL.md".to_owned(),
            text: text.to_owned(),
        }],
    }
}

fn old_profile() -> Profile {
    Profile {
        claude_md: Some("old instructions\n".to_owned()),
        skills: vec![skill("alpha", "alpha skill\n")],
        context_files: vec![ContextFile {
            path: "notes.md".to_owned(),
            text: "old notes\n".to_owned(),
        }],
        ..Profile::default()
    }
}

fn new_profile() -> Profile {
    Profile {
        claude_md: Some("new instructions\n".to_owned()),
        skills: vec![skill("beta", "beta skill\n")],
        context_files: vec![ContextFile {
            path: "notes.md".to_owned(),
            text: "new notes\n".to_owned(),
        }],
        model: Some("sonnet".to_owned()),
        ..Profile::default()
    }
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn tree(root: &Path) -> TestResult<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let rel = path.strip_prefix(root)?.to_string_lossy().into_owned();
            if std::fs::symlink_metadata(&path)?.is_dir() {
                out.insert(format!("{rel}/"), Vec::new());
                todo.push(path);
            } else {
                out.insert(rel, std::fs::read(&path)?);
            }
        }
    }
    Ok(out)
}

struct World {
    _dir: tempfile::TempDir,
    outside: PathBuf,
    store: Store,
    lock: StoreLock,
    target: PathBuf,
    new_hash: ProfileHash,
}

impl World {
    fn new() -> TestResult<Self> {
        Self::build(false)
    }

    fn build(linked: bool) -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let base = std::fs::canonicalize(dir.path())?;
        let target = base.join("target");
        let outside = base.join("outside");
        std::fs::create_dir(&target)?;
        std::fs::create_dir(&outside)?;
        if linked {
            std::fs::write(outside.join("settings.json"), USER_SETTINGS)?;
            std::os::unix::fs::symlink(
                outside.join("settings.json"),
                target.join("settings.json"),
            )?;
        } else {
            std::fs::write(target.join("settings.json"), USER_SETTINGS)?;
        }
        let root = resolve_store_root(
            Some(&base.join("store")),
            None,
            None,
            Path::new("/home/u"),
            Path::new("/work"),
        )?;
        let store = Store::open(&root)?;
        let lock = store.lock()?;
        let old_hash = store.put(&lock, &old_profile())?;
        let new_hash = store.put(&lock, &new_profile())?;
        let mut refs = Refs::default();
        for (name, hash) in [("old", old_hash), ("new", new_hash)] {
            refs.insert(
                RefName::new(name)?,
                RefEntry {
                    hash,
                    origin: "local".to_owned(),
                    provenance: "capture".to_owned(),
                },
            );
        }
        store.write_refs(&lock, &refs)?;
        let world = Self {
            _dir: dir,
            outside,
            store,
            lock,
            target,
            new_hash,
        };
        world.switch(&RealFs, "old")?;
        Ok(world)
    }

    fn switch(&self, fs: &impl Fs, name: &str) -> Result<(), CliError> {
        let name = RefName::new(name).map_err(|_| CliError::Refused("bad name"))?;
        switch(
            fs,
            &self.store,
            &self.lock,
            &self.target,
            &name,
            Trust::Untrusted,
        )
        .map(|_| ())
    }

    fn state_dir(&self) -> PathBuf {
        self.store
            .root()
            .join("targets")
            .join(target_id(&self.target))
    }

    fn store_files(&self) -> TestResult<BTreeMap<String, Vec<u8>>> {
        let mut files = tree(&self.store.root().join("objects"))?;
        files.insert(
            "refs.json".to_owned(),
            std::fs::read(self.store.root().join("refs.json"))?,
        );
        Ok(files)
    }

    fn state(&self) -> TestResult<(Files, Files, Files)> {
        Ok((
            tree(&self.target)?,
            tree(&self.state_dir())?,
            tree(&self.outside)?,
        ))
    }
}

#[test]
fn every_crash_step_of_a_three_file_switch_recovers_to_old_or_new() -> TestResult {
    crash_every_step(false)
}

#[test]
fn every_crash_step_with_a_symlinked_settings_file_recovers_outside_too() -> TestResult {
    crash_every_step(true)
}

fn crash_every_step(linked: bool) -> TestResult {
    let reference = World::build(linked)?;
    let old = reference.state()?;
    reference.switch(&RealFs, "new")?;
    let new = reference.state()?;
    assert_ne!(old.0, new.0);
    let (mut saw_old, mut saw_new) = (false, false);
    let mut steps = None;
    for crash_at in 0..MAX_STEPS {
        let world = World::build(linked)?;
        let store_before = world.store_files()?;
        let result = world.switch(&FaultFs::new(crash_at), "new");
        let done = recover(&RealFs, &world.store, &world.lock, &world.target)?;
        let after = world.state()?;
        if result.is_ok() {
            assert_eq!(after, new, "step {crash_at}");
            if done == Recovered::Nothing {
                steps = Some(crash_at);
                break;
            }
        }
        if after == old {
            saw_old = true;
        } else if after == new {
            saw_new = true;
        } else {
            return Err(format!("crash at step {crash_at} left a mixed state").into());
        }
        assert_eq!(world.store_files()?, store_before, "step {crash_at}");
    }
    assert!(steps.is_some_and(|n| n > 10), "{steps:?}");
    assert!(saw_old && saw_new);
    Ok(())
}

#[test]
fn applied_manifest_and_pointer_are_written() -> TestResult {
    let world = World::new()?;
    world.switch(&RealFs, "new")?;
    let pointer: serde_json::Value =
        serde_json::from_slice(&std::fs::read(world.state_dir().join("active"))?)?;
    assert_eq!(
        pointer,
        serde_json::json!({"name": "new", "hash": world.new_hash.to_string()})
    );
    let Some(applied) = manifest(&RealFs, &world.store, &world.target)? else {
        return Err("no manifest".into());
    };
    assert_eq!(applied.name.as_str(), "new");
    assert_eq!(applied.hash, world.new_hash);
    let paths: Vec<&str> = applied.files.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        ["CLAUDE.md", "fleet-ctx/notes.md", "skills/beta/SKILL.md"]
    );
    for (path, sha) in &applied.files {
        assert_eq!(
            *sha,
            hex(&std::fs::read(world.target.join(path))?),
            "{path}"
        );
    }
    assert_eq!(
        std::fs::read(world.target.join("skills/beta/SKILL.md"))?,
        b"beta skill\n"
    );
    assert!(!world.target.join("skills/alpha").exists());
    let settings = std::fs::read(world.target.join("settings.json"))?;
    assert_eq!(applied.settings, Some(hex(&settings)));
    let settings: serde_json::Value = serde_json::from_slice(&settings)?;
    assert_eq!(settings["model"], "sonnet");
    assert_eq!(settings["theme"], "dark");
    assert!(applied.owned.skill_dirs.contains("skills/beta"));
    Ok(())
}

#[test]
fn a_cleanup_fault_after_commit_reports_success_and_recover_cleans_up() -> TestResult {
    let reference = World::new()?;
    let old = reference.state()?;
    reference.switch(&RealFs, "new")?;
    let new = reference.state()?;
    let mut left = 0;
    for crash_at in 0..MAX_STEPS {
        let world = World::new()?;
        let fs = FaultFs::once(crash_at);
        let result = world.switch(&fs, "new");
        let pending = world.state_dir().join("journal.json").exists();
        let journal_tmp = world.state_dir().join("journal.json.tmp");
        let commit_sync = fs.faulted.borrow().clone() == Some((journal_tmp, world.state_dir()));
        let done = recover(&RealFs, &world.store, &world.lock, &world.target)?;
        let after = world.state()?;
        if after == old {
            assert!(result.is_err(), "step {crash_at}");
            continue;
        }
        assert_eq!(after, new, "step {crash_at}");
        if commit_sync {
            continue;
        }
        assert!(result.is_ok(), "step {crash_at}: {result:?}");
        if pending {
            left += 1;
            assert_eq!(done, Recovered::RolledForward, "step {crash_at}");
        }
        if crash_at > 0 && done == Recovered::Nothing && !pending {
            break;
        }
    }
    assert!(left > 0);
    Ok(())
}

#[test]
fn recover_removes_a_settings_tmp_beside_a_symlinked_settings_target() -> TestResult {
    let world = World::build(true)?;
    world.switch(&RealFs, "new")?;
    let before = world.state()?;
    let leaked = world.outside.join(".settings.json.fleet-abc123");
    std::fs::write(&leaked, b"{}")?;
    let journal = serde_json::json!({
        "txn": "abc123",
        "name": "new",
        "from": null,
        "to": world.new_hash.to_string(),
        "phase": "committed",
        "units": [],
        "settings_old": true,
        "manifest_old": true,
        "active_old": true,
    });
    std::fs::write(world.state_dir().join("journal.json"), journal.to_string())?;
    let done = recover(&RealFs, &world.store, &world.lock, &world.target)?;
    assert_eq!(done, Recovered::RolledForward);
    assert!(!leaked.exists());
    assert_eq!(world.state()?, before);
    Ok(())
}

fn journal(path: &str) -> String {
    serde_json::json!({
        "txn": "abc123",
        "name": "new",
        "from": null,
        "to": "0".repeat(64),
        "phase": "staged",
        "units": [{"path": path, "old": false, "new": true}],
        "settings_old": null,
        "manifest_old": false,
        "active_old": false,
    })
    .to_string()
}

#[test]
fn a_journal_naming_a_path_outside_the_target_is_refused_and_kept() -> TestResult {
    let world = World::new()?;
    let outside = world.target.parent().ok_or("no parent")?.join("escape");
    std::fs::write(&outside, b"keep")?;
    let path = world.state_dir().join("journal.json");
    std::fs::write(&path, journal("../escape"))?;
    let refused = recover(&RealFs, &world.store, &world.lock, &world.target);
    assert!(matches!(refused, Err(CliError::Conflict(m)) if m == JOURNAL_INVALID));
    assert!(path.exists());
    assert_eq!(std::fs::read(&outside)?, b"keep");

    std::fs::write(world.target.join("stray.md"), b"x")?;
    std::fs::write(&path, journal("stray.md"))?;
    let done = recover(&RealFs, &world.store, &world.lock, &world.target)?;
    assert_eq!(done, Recovered::RolledBack);
    assert!(!path.exists());
    assert!(!world.target.join("stray.md").exists());
    Ok(())
}

struct Fresh {
    _dir: tempfile::TempDir,
    store: Store,
    lock: StoreLock,
    target: PathBuf,
}

impl Fresh {
    fn new(profiles: &[(&str, Profile)]) -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let base = std::fs::canonicalize(dir.path())?;
        let target = base.join("target");
        std::fs::create_dir(&target)?;
        let root = resolve_store_root(
            Some(&base.join("store")),
            None,
            None,
            Path::new("/home/u"),
            Path::new("/work"),
        )?;
        let store = Store::open(&root)?;
        let lock = store.lock()?;
        let fresh = Self {
            _dir: dir,
            store,
            lock,
            target,
        };
        for (name, profile) in profiles {
            fresh.add(name, profile)?;
        }
        Ok(fresh)
    }

    fn add(&self, name: &str, profile: &Profile) -> TestResult {
        let hash = self.store.put(&self.lock, profile)?;
        let mut refs = self.store.read_refs()?;
        refs.insert(
            RefName::new(name)?,
            RefEntry {
                hash,
                origin: "local".to_owned(),
                provenance: "capture".to_owned(),
            },
        );
        self.store.write_refs(&self.lock, &refs)?;
        Ok(())
    }

    fn put(&self, path: &str, bytes: &[u8]) -> TestResult {
        let path = self.target.join(path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, bytes)?;
        Ok(())
    }

    fn switch(&self, name: &str, trust: Trust) -> Result<(), CliError> {
        let name = RefName::new(name).map_err(|_| CliError::Refused("bad name"))?;
        switch(&RealFs, &self.store, &self.lock, &self.target, &name, trust).map(|_| ())
    }

    fn refs_bytes(&self) -> TestResult<Vec<u8>> {
        Ok(std::fs::read(self.store.root().join("refs.json"))?)
    }

    fn baseline(&self) -> TestResult<(RefEntry, Profile)> {
        let refs = self.store.read_refs()?;
        let entry = refs
            .get(&RefName::new("baseline")?)
            .ok_or("no baseline ref")?
            .clone();
        let profile = self.store.get(&entry.hash)?;
        Ok((entry, profile))
    }
}

fn refused_with(result: Result<(), CliError>, want: &str) -> TestResult {
    match result {
        Err(CliError::Conflict(reason)) if reason == want => Ok(()),
        other => Err(format!("want Conflict({want}), got {other:?}").into()),
    }
}

#[test]
fn an_edited_owned_file_is_drift_and_the_switch_writes_nothing() -> TestResult {
    let world = World::new()?;
    std::fs::write(world.target.join("fleet-ctx/notes.md"), b"edited by hand\n")?;
    let before = world.state()?;
    let store_before = world.store_files()?;
    refused_with(world.switch(&RealFs, "new"), DRIFT)?;
    assert_eq!(world.state()?, before);
    assert_eq!(world.store_files()?, store_before);
    Ok(())
}

#[test]
fn a_claude_code_rewrite_of_settings_adding_an_allow_entry_is_not_drift() -> TestResult {
    let owner = Profile {
        model: Some("opus".to_owned()),
        allow: vec!["Bash(cargo test)".to_owned()],
        ..Profile::default()
    };
    let fresh = Fresh::new(&[("owner", owner), ("other", old_profile())])?;
    fresh.put("settings.json", USER_SETTINGS)?;
    fresh.switch("owner", Trust::Trusted)?;
    let path = fresh.target.join("settings.json");
    let mut live: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let allow = live["permissions"]["allow"]
        .as_array_mut()
        .ok_or("no allow list")?;
    allow.push(serde_json::json!("WebFetch(domain:docs.rs)"));
    let tmp = fresh.target.join("settings.json.tmp.12345.67890");
    std::fs::write(&tmp, serde_json::to_vec(&live)?)?;
    std::fs::rename(&tmp, &path)?;
    fresh.switch("other", Trust::Untrusted)?;
    let after: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(
        after["permissions"]["allow"],
        serde_json::json!(["Bash(ls)", "WebFetch(domain:docs.rs)"])
    );
    assert!(after.get("model").is_none());
    Ok(())
}

#[test]
fn an_unowned_file_with_other_bytes_refuses_and_writes_nothing() -> TestResult {
    let fresh = Fresh::new(&[("new", new_profile())])?;
    fresh.put("fleet-ctx/notes.md", b"my own notes\n")?;
    let before = tree(&fresh.target)?;
    let refs_before = fresh.refs_bytes()?;
    refused_with(fresh.switch("new", Trust::Untrusted), UNOWNED)?;
    assert_eq!(tree(&fresh.target)?, before);
    assert_eq!(fresh.refs_bytes()?, refs_before);
    assert!(manifest(&RealFs, &fresh.store, &fresh.target)?.is_none());
    Ok(())
}

#[test]
fn an_unowned_file_with_identical_bytes_is_adopted() -> TestResult {
    let fresh = Fresh::new(&[("new", new_profile())])?;
    fresh.put("fleet-ctx/notes.md", b"new notes\n")?;
    fresh.switch("new", Trust::Untrusted)?;
    let applied = manifest(&RealFs, &fresh.store, &fresh.target)?.ok_or("no manifest")?;
    assert!(applied.owned.files.contains("fleet-ctx/notes.md"));
    assert_eq!(
        applied.files.get("fleet-ctx/notes.md"),
        Some(&hex(b"new notes\n"))
    );
    Ok(())
}

#[test]
fn the_baseline_captures_exactly_the_colliding_paths() -> TestResult {
    let fresh = Fresh::new(&[("new", new_profile())])?;
    fresh.put("fleet-ctx/notes.md", b"new notes\n")?;
    fresh.put("fleet-ctx/other.md", b"unrelated\n")?;
    fresh.put("skills/beta/SKILL.md", b"my beta\n")?;
    fresh.put("skills/mine/SKILL.md", b"mine\n")?;
    fresh.put(
        "settings.json",
        b"{\"model\": \"haiku\", \"theme\": \"dark\"}\n",
    )?;
    fresh.switch("new", Trust::Untrusted)?;
    let (entry, profile) = fresh.baseline()?;
    assert_eq!(entry.origin, "baseline");
    assert_eq!(entry.provenance, target_id(&fresh.target));
    let want = Profile {
        skills: vec![skill("beta", "my beta\n")],
        context_files: vec![ContextFile {
            path: "notes.md".to_owned(),
            text: "new notes\n".to_owned(),
        }],
        model: Some("haiku".to_owned()),
        ..Profile::default()
    };
    assert_eq!(profile, want);
    Ok(())
}

#[test]
fn an_unowned_skill_dir_is_overwritten_and_the_baseline_restores_it_byte_equal() -> TestResult {
    let fresh = Fresh::new(&[("new", new_profile())])?;
    fresh.put("skills/beta/SKILL.md", b"my beta\n")?;
    fresh.put("skills/beta/ref/deep.md", b"deep notes\n")?;
    let mine = tree(&fresh.target.join("skills/beta"))?;
    fresh.switch("new", Trust::Untrusted)?;
    assert_eq!(
        tree(&fresh.target.join("skills/beta"))?,
        BTreeMap::from([("SKILL.md".to_owned(), b"beta skill\n".to_vec())])
    );
    fresh.switch("baseline", Trust::Untrusted)?;
    assert_eq!(tree(&fresh.target.join("skills/beta"))?, mine);
    Ok(())
}

#[test]
fn a_user_apply_with_context_over_the_instruction_cap_succeeds() -> TestResult {
    let text = "c".repeat(200 * 1024);
    let big = Profile {
        context_files: vec![
            ContextFile {
                path: "a.md".to_owned(),
                text: text.clone(),
            },
            ContextFile {
                path: "b.md".to_owned(),
                text,
            },
        ],
        ..Profile::default()
    };
    let fresh = Fresh::new(&[("big", big)])?;
    let options = SwitchOptions {
        mode: DriftMode::Refuse,
        layers: Some(Layers {
            platform: None,
            box_layer: None,
        }),
    };
    switch_layered(
        &RealFs,
        &fresh.store,
        &fresh.lock,
        &fresh.target,
        &RefName::new("big")?,
        Trust::Trusted,
        &options,
    )?;
    assert!(fresh.target.join("fleet-ctx/a.md").exists());
    assert!(!fresh.target.join("AGENTS.md").exists());
    Ok(())
}
