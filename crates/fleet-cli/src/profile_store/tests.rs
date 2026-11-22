//! [`Store::add_ref`] readback refusal through the private fault seam.

use std::path::Path;

use fleet_core::Profile;

use super::{RefEntry, RefName, Store, StoreError, resolve_store_root};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn profile(text: &str) -> Profile {
    Profile {
        claude_md: Some(text.to_owned()),
        ..Profile::default()
    }
}

fn entry(p: &Profile) -> RefEntry {
    RefEntry {
        hash: p.hash(),
        origin: "local".to_owned(),
        provenance: "capture".to_owned(),
    }
}

fn open(dir: &Path) -> Result<Store, StoreError> {
    let root = resolve_store_root(Some(dir), None, None, dir, dir)?;
    Store::open(&root)
}

#[test]
fn a_readback_mismatch_is_tampered_and_writes_no_ref() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let p = profile("one\n");
    let other = profile("other\n");
    let result = store.add_ref_with(&lock, RefName::new("a")?, &p, entry(&p), &|_| {
        Ok(other.clone())
    });
    assert_eq!(result, Err(StoreError::Tampered));
    assert!(store.read_refs()?.iter().next().is_none());
    Ok(())
}
