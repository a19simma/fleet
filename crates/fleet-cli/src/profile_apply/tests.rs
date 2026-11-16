//! Drift modes, drifted paths, dry runs and the Baseline secret scan of the switch engine.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleet_core::profile::projection::{self, TargetKind, Trust};
use fleet_core::{ContextFile, Profile, Skill};

use super::{
    BASELINE, DRIFT, DriftMode, Entry, Fs, PENDING, RealFs, drifted_paths, preview, read_target,
    switch, switch_with,
};
use crate::CliError;
use crate::profile::local::{NAME_TAKEN, SECRET, target_id};
use crate::profile_store::{AddRef, RefEntry, RefName, Store, StoreLock, resolve_store_root};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct World {
    _home: tempfile::TempDir,
    target: PathBuf,
    store: Store,
}

fn world() -> TestResult<World> {
    let home = tempfile::tempdir()?;
    let root = resolve_store_root(None, None, None, home.path(), home.path())?;
    let target = home.path().join("t");
    std::fs::create_dir_all(&target)?;
    let target = std::fs::canonicalize(&target)?;
    let store = Store::open(&root)?;
    Ok(World {
        _home: home,
        target,
        store,
    })
}

fn profile(text: &str) -> Profile {
    Profile {
        claude_md: Some(text.to_owned()),
        skills: vec![Skill {
            name: "alpha".to_owned(),
            files: vec![ContextFile {
                path: "SKILL.md".to_owned(),
                text: "alpha skill\n".to_owned(),
            }],
        }],
        ..Profile::default()
    }
}

fn add(w: &World, lock: &StoreLock, name: &str, p: &Profile) -> TestResult<RefName> {
    let name = RefName::new(name)?;
    let entry = RefEntry {
        hash: p.hash(),
        origin: "local".to_owned(),
        provenance: String::new(),
    };
    assert_eq!(w.store.add_ref(lock, name.clone(), p, entry)?, AddRef::New);
    Ok(name)
}

fn tree(root: &Path) -> TestResult<BTreeMap<PathBuf, Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                out.insert(path.clone(), Vec::new());
                stack.push(path);
            } else {
                out.insert(path.clone(), std::fs::read(&path)?);
            }
        }
    }
    Ok(out)
}

fn applied(w: &World) -> TestResult<(StoreLock, RefName)> {
    let lock = w.store.lock()?;
    let one = add(w, &lock, "one", &profile("one\n"))?;
    switch(&RealFs, &w.store, &lock, &w.target, &one, Trust::Untrusted)?;
    Ok((lock, one))
}

fn conflict<T>(result: &Result<T, CliError>) -> Option<&'static str> {
    match result {
        Err(CliError::Conflict(m)) => Some(*m),
        _ => None,
    }
}

#[test]
fn drifted_paths_are_empty_before_the_first_switch_and_after_a_clean_one() -> TestResult {
    let w = world()?;
    std::fs::write(w.target.join("CLAUDE.md"), "mine\n")?;
    assert_eq!(drifted_paths(&RealFs, &w.store, &w.target)?.len(), 0);
    std::fs::remove_file(w.target.join("CLAUDE.md"))?;
    let _applied = applied(&w)?;
    assert_eq!(drifted_paths(&RealFs, &w.store, &w.target)?.len(), 0);
    Ok(())
}

#[test]
fn drifted_paths_list_every_kind_sorted() -> TestResult {
    let w = world()?;
    let _applied = applied(&w)?;
    std::fs::write(w.target.join("CLAUDE.md"), "edited\n")?;
    std::fs::remove_file(w.target.join("skills/alpha/SKILL.md"))?;
    std::fs::write(w.target.join("skills/alpha/extra.md"), "x\n")?;
    assert_eq!(
        drifted_paths(&RealFs, &w.store, &w.target)?,
        vec![
            "CLAUDE.md".to_owned(),
            "skills/alpha/SKILL.md".to_owned(),
            "skills/alpha/extra.md".to_owned(),
        ]
    );
    Ok(())
}

#[test]
fn an_owned_settings_key_that_drifted_is_reported_as_settings_json() -> TestResult {
    let w = world()?;
    let lock = w.store.lock()?;
    let mut p = profile("one\n");
    p.model = Some("m1".to_owned());
    let one = add(&w, &lock, "one", &p)?;
    switch(&RealFs, &w.store, &lock, &w.target, &one, Trust::Untrusted)?;
    std::fs::write(w.target.join("settings.json"), r#"{"model":"m2"}"#)?;
    assert_eq!(
        drifted_paths(&RealFs, &w.store, &w.target)?,
        vec!["settings.json".to_owned()]
    );
    Ok(())
}

#[test]
fn refuse_mode_refuses_drift_and_writes_nothing() -> TestResult {
    let w = world()?;
    let (lock, _) = applied(&w)?;
    let two = add(&w, &lock, "two", &profile("two\n"))?;
    std::fs::write(w.target.join("CLAUDE.md"), "edited\n")?;
    let before = (tree(&w.target)?, tree(w.store.root())?);
    let result = switch_with(
        &RealFs,
        &w.store,
        &lock,
        &w.target,
        &two,
        Trust::Untrusted,
        &DriftMode::Refuse,
    );
    assert_eq!(conflict(&result), Some(DRIFT));
    assert_eq!((tree(&w.target)?, tree(w.store.root())?), before);
    Ok(())
}

#[test]
fn capture_mode_stores_the_live_state_then_switches() -> TestResult {
    let w = world()?;
    let (lock, _) = applied(&w)?;
    let two = add(&w, &lock, "two", &profile("two\n"))?;
    std::fs::write(w.target.join("CLAUDE.md"), "edited\n")?;
    let live = projection::capture(TargetKind::User, &read_target(&RealFs, &w.target)?)
        .map_err(|e| format!("{e:?}"))?
        .profile;
    let kept = RefName::new("kept")?;
    switch_with(
        &RealFs,
        &w.store,
        &lock,
        &w.target,
        &two,
        Trust::Untrusted,
        &DriftMode::Capture(kept.clone()),
    )?;
    let refs = w.store.read_refs()?;
    let entry = refs.get(&kept).ok_or("no captured ref")?;
    assert_eq!(w.store.get(&entry.hash)?, live);
    assert_eq!(
        (entry.origin.as_str(), entry.provenance.as_str()),
        ("local", "capture-drift")
    );
    assert_eq!(
        std::fs::read_to_string(w.target.join("CLAUDE.md"))?,
        "two\n"
    );
    Ok(())
}

#[test]
fn capture_mode_with_a_taken_name_writes_nothing() -> TestResult {
    let w = world()?;
    let (lock, one) = applied(&w)?;
    let two = add(&w, &lock, "two", &profile("two\n"))?;
    std::fs::write(w.target.join("CLAUDE.md"), "edited\n")?;
    let before = (tree(&w.target)?, tree(w.store.root())?);
    let result = switch_with(
        &RealFs,
        &w.store,
        &lock,
        &w.target,
        &two,
        Trust::Untrusted,
        &DriftMode::Capture(one),
    );
    assert_eq!(conflict(&result), Some(NAME_TAKEN));
    assert_eq!((tree(&w.target)?, tree(w.store.root())?), before);
    Ok(())
}

#[test]
fn capture_mode_refuses_a_secret_in_the_live_state() -> TestResult {
    let w = world()?;
    let (lock, _) = applied(&w)?;
    let two = add(&w, &lock, "two", &profile("two\n"))?;
    std::fs::write(
        w.target.join("CLAUDE.md"),
        format!("token fbx_{}\n", "0".repeat(64)),
    )?;
    let before = (tree(&w.target)?, tree(w.store.root())?);
    let result = switch_with(
        &RealFs,
        &w.store,
        &lock,
        &w.target,
        &two,
        Trust::Untrusted,
        &DriftMode::Capture(RefName::new("kept")?),
    );
    assert!(matches!(result, Err(CliError::Content(m)) if m == SECRET));
    assert_eq!((tree(&w.target)?, tree(w.store.root())?), before);
    Ok(())
}

#[test]
fn discard_mode_restores_the_target_to_the_ref() -> TestResult {
    let w = world()?;
    let (lock, one) = applied(&w)?;
    let clean = tree(&w.target)?;
    std::fs::write(w.target.join("CLAUDE.md"), "edited\n")?;
    std::fs::write(w.target.join("skills/alpha/extra.md"), "x\n")?;
    switch_with(
        &RealFs,
        &w.store,
        &lock,
        &w.target,
        &one,
        Trust::Untrusted,
        &DriftMode::Discard,
    )?;
    assert_eq!(tree(&w.target)?, clean);
    assert_eq!(drifted_paths(&RealFs, &w.store, &w.target)?.len(), 0);
    Ok(())
}

#[test]
fn preview_reports_drift_and_writes_nothing() -> TestResult {
    let w = world()?;
    let (lock, _) = applied(&w)?;
    let two = add(&w, &lock, "two", &profile("two\n"))?;
    drop(lock);
    std::fs::write(w.target.join("CLAUDE.md"), "edited\n")?;
    let before = (tree(&w.target)?, tree(w.store.root())?);
    let shown = preview(
        &RealFs,
        &w.store,
        &w.target,
        &two,
        Trust::Untrusted,
        &DriftMode::Capture(RefName::new("kept")?),
    )?;
    assert_eq!(shown.drift, vec!["CLAUDE.md".to_owned()]);
    assert!(!shown.first);
    let refused = preview(
        &RealFs,
        &w.store,
        &w.target,
        &two,
        Trust::Untrusted,
        &DriftMode::Refuse,
    );
    assert_eq!(conflict(&refused), Some(DRIFT));
    assert_eq!((tree(&w.target)?, tree(w.store.root())?), before);
    Ok(())
}

#[test]
fn preview_refuses_a_pending_journal() -> TestResult {
    let w = world()?;
    let (lock, one) = applied(&w)?;
    drop(lock);
    let state = w.store.root().join("targets").join(target_id(&w.target));
    std::fs::write(state.join("journal.json"), "{}")?;
    let result = preview(
        &RealFs,
        &w.store,
        &w.target,
        &one,
        Trust::Untrusted,
        &DriftMode::Refuse,
    );
    assert_eq!(conflict(&result), Some(PENDING));
    Ok(())
}

#[test]
fn a_baseline_with_a_secret_is_refused_before_any_write() -> TestResult {
    let w = world()?;
    let lock = w.store.lock()?;
    let one = add(&w, &lock, "one", &profile("one\n"))?;
    std::fs::create_dir_all(w.target.join("skills/alpha"))?;
    std::fs::write(
        w.target.join("skills/alpha/SKILL.md"),
        format!("token fbx_{}\n", "0".repeat(64)),
    )?;
    let before = (tree(&w.target)?, tree(w.store.root())?);
    let result = switch(&RealFs, &w.store, &lock, &w.target, &one, Trust::Untrusted);
    assert!(matches!(result, Err(CliError::Content(m)) if m == SECRET));
    assert_eq!((tree(&w.target)?, tree(w.store.root())?), before);
    Ok(())
}

#[test]
fn an_earlier_baseline_of_other_content_is_kept_and_the_switch_refused() -> TestResult {
    let w = world()?;
    let lock = w.store.lock()?;
    let one = add(&w, &lock, "one", &profile("one\n"))?;
    let earlier = profile("earlier\n");
    w.store.add_ref(
        &lock,
        RefName::new("baseline")?,
        &earlier,
        RefEntry {
            hash: earlier.hash(),
            origin: "baseline".to_owned(),
            provenance: target_id(&w.target),
        },
    )?;
    std::fs::create_dir_all(w.target.join("skills/alpha"))?;
    std::fs::write(w.target.join("skills/alpha/SKILL.md"), "local alpha\n")?;
    let before = (tree(&w.target)?, w.store.read_refs()?);
    let result = switch(&RealFs, &w.store, &lock, &w.target, &one, Trust::Untrusted);
    assert_eq!(conflict(&result), Some(BASELINE));
    assert_eq!((tree(&w.target)?, w.store.read_refs()?), before);
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Write,
    Rename,
}

struct FailOnce {
    op: Op,
    needle: &'static str,
    skip: Cell<Option<usize>>,
}

impl FailOnce {
    const fn new(op: Op, needle: &'static str, skip: usize) -> Self {
        Self {
            op,
            needle,
            skip: Cell::new(Some(skip)),
        }
    }

    fn step(&self, op: Op, path: &Path) -> std::io::Result<()> {
        if op != self.op || !path.to_string_lossy().contains(self.needle) {
            return Ok(());
        }
        match self.skip.get() {
            Some(0) => {
                self.skip.set(None);
                Err(std::io::Error::other("injected failure"))
            }
            Some(n) => {
                self.skip.set(Some(n - 1));
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl Fs for FailOnce {
    fn entry(&self, path: &Path) -> std::io::Result<Entry> {
        RealFs.entry(path)
    }
    fn list(&self, path: &Path, cap: usize) -> std::io::Result<Vec<String>> {
        RealFs.list(path, cap)
    }
    fn read(&self, path: &Path, cap: usize) -> std::io::Result<Vec<u8>> {
        RealFs.read(path, cap)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        RealFs.canonicalize(path)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        self.step(Op::Write, path)?;
        RealFs.write(path, bytes)
    }
    fn copy_mode(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        RealFs.copy_mode(from, to)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.step(Op::Rename, from)?;
        RealFs.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFs.sync_dir(path)
    }
}

#[test]
fn a_failure_after_capture_rolls_the_ref_back_and_a_retry_captures_it() -> TestResult {
    let w = world()?;
    let (lock, _) = applied(&w)?;
    let two = add(&w, &lock, "two", &profile("two\n"))?;
    std::fs::write(w.target.join("CLAUDE.md"), "edited\n")?;
    let kept = RefName::new("kept")?;
    let mode = DriftMode::Capture(kept.clone());
    let failing = FailOnce::new(Op::Rename, ".fleet-stage-", 0);
    let failed = switch_with(
        &failing,
        &w.store,
        &lock,
        &w.target,
        &two,
        Trust::Untrusted,
        &mode,
    );
    assert!(failed.is_err());
    assert!(failing.skip.get().is_none());
    assert!(w.store.read_refs()?.get(&kept).is_none());
    assert_eq!(
        std::fs::read_to_string(w.target.join("CLAUDE.md"))?,
        "edited\n"
    );
    let retried = switch_with(
        &RealFs,
        &w.store,
        &lock,
        &w.target,
        &two,
        Trust::Untrusted,
        &mode,
    )?;
    let entry = w
        .store
        .read_refs()?
        .get(&kept)
        .cloned()
        .ok_or("no captured ref")?;
    assert_eq!(retried.captured, Some(entry.hash));
    assert_eq!(
        std::fs::read_to_string(w.target.join("CLAUDE.md"))?,
        "two\n"
    );
    Ok(())
}

#[test]
fn a_failure_after_the_refs_are_written_drops_them_on_rollback() -> TestResult {
    let w = world()?;
    let lock = w.store.lock()?;
    let one = add(&w, &lock, "one", &profile("one\n"))?;
    std::fs::create_dir_all(w.target.join("skills/alpha"))?;
    std::fs::write(w.target.join("skills/alpha/SKILL.md"), "local alpha\n")?;
    let before = w.store.read_refs()?;
    let failing = FailOnce::new(Op::Write, "journal.json.tmp", 1);
    let failed = switch(&failing, &w.store, &lock, &w.target, &one, Trust::Untrusted);
    assert!(failed.is_err());
    assert!(failing.skip.get().is_none());
    assert_eq!(w.store.read_refs()?, before);
    assert_eq!(
        std::fs::read_to_string(w.target.join("skills/alpha/SKILL.md"))?,
        "local alpha\n"
    );
    switch(&RealFs, &w.store, &lock, &w.target, &one, Trust::Untrusted)?;
    let refs = w.store.read_refs()?;
    let base = refs.get(&RefName::new("baseline")?).ok_or("no baseline")?;
    assert_eq!(base.provenance, target_id(&w.target));
    Ok(())
}

#[test]
fn capture_mode_on_a_clean_switch_captures_nothing() -> TestResult {
    let w = world()?;
    let (lock, _) = applied(&w)?;
    let two = add(&w, &lock, "two", &profile("two\n"))?;
    let kept = RefName::new("kept")?;
    let applied = switch_with(
        &RealFs,
        &w.store,
        &lock,
        &w.target,
        &two,
        Trust::Untrusted,
        &DriftMode::Capture(kept.clone()),
    )?;
    assert_eq!(applied.captured, None);
    assert!(w.store.read_refs()?.get(&kept).is_none());
    assert_eq!(
        std::fs::read_to_string(w.target.join("CLAUDE.md"))?,
        "two\n"
    );
    Ok(())
}

#[test]
fn an_identical_earlier_baseline_lets_the_switch_proceed() -> TestResult {
    let w = world()?;
    let lock = w.store.lock()?;
    let one = add(&w, &lock, "one", &profile("one\n"))?;
    std::fs::create_dir_all(w.target.join("skills/alpha"))?;
    std::fs::write(w.target.join("skills/alpha/SKILL.md"), "local alpha\n")?;
    let earlier = projection::capture(TargetKind::User, &read_target(&RealFs, &w.target)?)
        .map_err(|e| format!("{e:?}"))?
        .profile;
    w.store.add_ref(
        &lock,
        RefName::new("baseline")?,
        &earlier,
        RefEntry {
            hash: earlier.hash(),
            origin: "baseline".to_owned(),
            provenance: target_id(&w.target),
        },
    )?;
    let before = w.store.read_refs()?;
    switch(&RealFs, &w.store, &lock, &w.target, &one, Trust::Untrusted)?;
    assert_eq!(w.store.read_refs()?, before);
    assert_eq!(
        std::fs::read_to_string(w.target.join("skills/alpha/SKILL.md"))?,
        "alpha skill\n"
    );
    Ok(())
}
