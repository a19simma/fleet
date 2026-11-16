//! [`Store::add_ref`] outcomes and the readback refusal.

use std::path::Path;

use fleet_core::Profile;

use super::{AddRef, RefEntry, RefName, Store, StoreError, resolve_store_root};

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
fn a_free_name_is_new_and_the_ref_names_the_object() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let p = profile("one\n");
    let name = RefName::new("a")?;
    let added = store.add_ref(&lock, name.clone(), &p, entry(&p))?;
    assert_eq!(added, AddRef::New);
    assert_eq!(store.read_refs()?.get(&name), Some(&entry(&p)));
    assert_eq!(store.get(&p.hash())?, p);
    Ok(())
}

#[test]
fn the_same_entry_again_is_same() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let p = profile("one\n");
    let name = RefName::new("a")?;
    store.add_ref(&lock, name.clone(), &p, entry(&p))?;
    let before = store.read_refs()?;
    assert_eq!(store.add_ref(&lock, name, &p, entry(&p))?, AddRef::Same);
    assert_eq!(store.read_refs()?, before);
    Ok(())
}

#[test]
fn another_entry_under_the_name_is_name_taken_and_writes_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let one = profile("one\n");
    let two = profile("two\n");
    let name = RefName::new("a")?;
    store.add_ref(&lock, name.clone(), &one, entry(&one))?;
    let before = store.read_refs()?;
    let added = store.add_ref(&lock, name, &two, entry(&two))?;
    assert_eq!(added, AddRef::NameTaken);
    assert_eq!(store.read_refs()?, before);
    assert_eq!(store.objects()?, vec![one.hash()]);
    Ok(())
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

#[test]
fn an_entry_hash_not_of_the_profile_is_tampered_and_writes_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let p = profile("one\n");
    let other = profile("other\n");
    let result = store.add_ref(&lock, RefName::new("a")?, &p, entry(&other));
    assert_eq!(result, Err(StoreError::Tampered));
    assert!(store.read_refs()?.iter().next().is_none());
    assert_eq!(store.objects()?, Vec::new());
    Ok(())
}
