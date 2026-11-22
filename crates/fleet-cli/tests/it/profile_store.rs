//! Local Profile store: object keys, hash-verified reads, refs, lock and root resolution.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use fleet_cli::profile_store::{
    AddRef, RefEntry, RefName, Refs, Store, StoreError, StoreRoot, resolve_store_root,
};
use fleet_core::{Profile, ProfileHash};
use fleet_proto::MAX_PROFILE_JSON_BYTES;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const HOME: &str = "/home/u";
const CWD: &str = "/work";

fn profile(text: &str) -> Profile {
    Profile {
        claude_md: Some(text.to_owned()),
        ..Profile::default()
    }
}

fn root_at(dir: &Path) -> Result<StoreRoot, StoreError> {
    resolve_store_root(Some(dir), None, None, Path::new(HOME), Path::new(CWD))
}

fn open(dir: &Path) -> Result<Store, Box<dyn std::error::Error>> {
    Ok(Store::open(&root_at(dir)?)?)
}

fn object_path(store: &Store, hash: &ProfileHash) -> PathBuf {
    store.root().join("objects").join(format!("{hash}.json"))
}

fn overwrite(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut perms = std::fs::metadata(path)?.permissions();
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "the test tampers with a read-only store object"
    )]
    perms.set_readonly(false);
    std::fs::set_permissions(path, perms)?;
    std::fs::write(path, bytes)
}

fn resolved(
    flag: Option<&str>,
    env: Option<&str>,
    xdg: Option<&str>,
) -> Result<PathBuf, StoreError> {
    resolve_store_root(
        flag.map(Path::new),
        env.map(OsStr::new),
        xdg.map(OsStr::new),
        Path::new(HOME),
        Path::new(CWD),
    )
    .map(|r| r.path().to_path_buf())
}

#[test]
fn put_keys_object_by_profile_hash() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let p = profile("one");
    let hash = store.put(&lock, &p)?;
    assert_eq!(hash, p.hash());
    let path = object_path(&store, &hash);
    assert_eq!(std::fs::read(&path)?, p.canonical_json());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o444
        );
    }
    Ok(())
}

#[test]
fn get_returns_the_stored_profile() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let p = profile("two");
    let hash = store.put(&lock, &p)?;
    assert_eq!(store.get(&hash)?, p);
    Ok(())
}

#[test]
fn tampered_object_is_refused_on_read() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let hash = store.put(&lock, &profile("good"))?;
    overwrite(
        &object_path(&store, &hash),
        &profile("evil").canonical_json(),
    )?;
    assert_eq!(store.get(&hash), Err(StoreError::Tampered));
    Ok(())
}

#[test]
fn non_canonical_bytes_with_the_same_profile_are_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let hash = store.put(&lock, &profile("same"))?;
    overwrite(&object_path(&store, &hash), br#"{ "claude_md": "same" }"#)?;
    assert_eq!(store.get(&hash), Err(StoreError::Tampered));
    Ok(())
}

#[test]
fn object_that_is_not_a_profile_is_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let hash = store.put(&lock, &profile("p"))?;
    overwrite(&object_path(&store, &hash), b"not json")?;
    assert_eq!(store.get(&hash), Err(StoreError::Tampered));
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlinked_object_is_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let p = profile("linked");
    let hash = p.hash();
    let real = dir.path().join("elsewhere.json");
    std::fs::write(&real, p.canonical_json())?;
    std::os::unix::fs::symlink(&real, object_path(&store, &hash))?;
    assert_eq!(store.get(&hash), Err(StoreError::NotRegularFile));
    Ok(())
}

#[test]
fn directory_in_place_of_object_is_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let hash = profile("d").hash();
    std::fs::create_dir(object_path(&store, &hash))?;
    assert_eq!(store.get(&hash), Err(StoreError::NotRegularFile));
    Ok(())
}

#[test]
fn missing_object_is_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    assert_eq!(
        store.get(&profile("none").hash()),
        Err(StoreError::MissingObject)
    );
    Ok(())
}

#[test]
fn object_over_the_size_cap_is_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let hash = profile("big").hash();
    std::fs::write(
        object_path(&store, &hash),
        vec![b' '; MAX_PROFILE_JSON_BYTES + 1],
    )?;
    assert_eq!(store.get(&hash), Err(StoreError::TooLarge));
    Ok(())
}

#[test]
fn refs_round_trip() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let hash = store.put(&lock, &profile("r"))?;
    let mut refs = Refs::default();
    refs.insert(
        RefName::new("work")?,
        RefEntry {
            hash,
            origin: "local".to_owned(),
            provenance: "captured".to_owned(),
        },
    );
    store.write_refs(&lock, &refs)?;
    assert_eq!(store.read_refs()?, refs);
    Ok(())
}

#[test]
fn absent_refs_file_is_empty() -> TestResult {
    let dir = tempfile::tempdir()?;
    assert_eq!(open(dir.path())?.read_refs()?, Refs::default());
    Ok(())
}

fn refs_with(store: &Store, text: &str) -> Result<Refs, StoreError> {
    std::fs::write(store.root().join("refs.json"), text).map_err(|e| StoreError::Io(e.kind()))?;
    store.read_refs()
}

fn entry(hash: &str) -> String {
    format!(r#"{{"hash":"{hash}","origin":"local","provenance":"p"}}"#)
}

#[test]
fn refs_naming_a_missing_object_are_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let hash = profile("gone").hash().to_string();
    let text = format!(r#"{{"a":{}}}"#, entry(&hash));
    assert_eq!(refs_with(&store, &text), Err(StoreError::MissingObject));
    Ok(())
}

#[test]
fn refs_with_a_non_hex_hash_are_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let text = format!(r#"{{"a":{}}}"#, entry(&"g".repeat(64)));
    assert_eq!(refs_with(&store, &text), Err(StoreError::InvalidRefs));
    Ok(())
}

#[test]
fn refs_with_a_duplicate_name_are_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let hash = store.put(&lock, &profile("dup"))?.to_string();
    let one = format!(r#"{{"a":{}}}"#, entry(&hash));
    assert!(refs_with(&store, &one).is_ok());
    let two = format!(r#"{{"a":{},"a":{}}}"#, entry(&hash), entry(&hash));
    assert_eq!(refs_with(&store, &two), Err(StoreError::InvalidRefs));
    Ok(())
}

#[test]
fn refs_with_a_duplicate_entry_field_are_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let hash = store.put(&lock, &profile("dupf"))?.to_string();
    let text = format!(r#"{{"a":{{"hash":"{hash}","origin":"x","origin":"y","provenance":"p"}}}}"#);
    assert_eq!(refs_with(&store, &text), Err(StoreError::InvalidRefs));
    Ok(())
}

#[test]
fn refs_with_an_unknown_field_or_bad_name_are_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let hash = store.put(&lock, &profile("u"))?.to_string();
    let unknown = format!(r#"{{"a":{{"hash":"{hash}","origin":"x","provenance":"p","extra":1}}}}"#);
    assert_eq!(refs_with(&store, &unknown), Err(StoreError::InvalidRefs));
    let bad_name = format!(r#"{{"../a":{}}}"#, entry(&hash));
    assert_eq!(refs_with(&store, &bad_name), Err(StoreError::InvalidRefs));
    Ok(())
}

#[test]
fn ref_names_outside_the_alphabet_are_refused() {
    for bad in ["", ".a", "-a", "a/b", "a b", "\u{e9}", &"a".repeat(65)] {
        assert_eq!(RefName::new(bad), Err(StoreError::InvalidRefName));
    }
    for good in ["a", "A.b_c-1", &"a".repeat(64)] {
        assert!(RefName::new(good).is_ok());
    }
}

#[test]
fn second_writer_sees_lock_held() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let held = store.lock()?;
    assert_eq!(open(dir.path())?.lock().err(), Some(StoreError::LockHeld));
    drop(held);
    assert!(store.lock().is_ok());
    Ok(())
}

#[test]
fn lock_file_content_is_ignored() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock_path = store.root().join("lock");
    std::fs::write(&lock_path, "1\n")?;
    let lock = store.lock()?;
    drop(lock);
    assert_eq!(std::fs::read_to_string(&lock_path)?, "1\n");
    assert!(store.lock().is_ok());
    Ok(())
}

#[test]
fn flag_beats_env() {
    assert_eq!(
        resolved(Some("/f"), Some("/e"), Some("/x")),
        Ok(PathBuf::from("/f"))
    );
}

#[test]
fn env_is_used_without_a_flag() {
    assert_eq!(
        resolved(None, Some("/e"), Some("/x")),
        Ok(PathBuf::from("/e"))
    );
}

#[test]
fn xdg_data_home_is_used_without_overrides() {
    assert_eq!(
        resolved(None, None, Some("/x")),
        Ok(PathBuf::from("/x/fleet/profiles"))
    );
}

#[test]
fn home_fallback_without_xdg() {
    assert_eq!(
        resolved(None, None, None),
        Ok(PathBuf::from("/home/u/.local/share/fleet/profiles"))
    );
}

#[test]
fn empty_values_and_relative_xdg_are_ignored() {
    assert_eq!(
        resolved(Some(""), Some(""), Some("rel")),
        Ok(PathBuf::from("/home/u/.local/share/fleet/profiles"))
    );
}

#[test]
fn relative_flag_and_env_resolve_against_cwd() {
    assert_eq!(
        resolved(Some("a/./b"), None, None),
        Ok(PathBuf::from("/work/a/b"))
    );
    assert_eq!(
        resolved(None, Some("e"), None),
        Ok(PathBuf::from("/work/e"))
    );
}

#[test]
fn root_inside_the_config_dir_is_refused() {
    assert_eq!(
        resolved(Some("/home/u/.config/fleet/p"), None, None),
        Err(StoreError::ForbiddenRoot)
    );
    assert_eq!(
        resolved(Some("/home/u/x/../.config/fleet"), None, None),
        Err(StoreError::ForbiddenRoot)
    );
    assert!(resolved(Some("/home/u/.config/fleetx"), None, None).is_ok());
}

fn real_root(home: &Path, flag: &Path) -> Result<StoreRoot, StoreError> {
    resolve_store_root(Some(flag), None, None, home, home)
}

#[cfg(unix)]
#[test]
fn a_symlink_to_the_store_root_is_the_same_root() -> TestResult {
    let home = tempfile::tempdir()?;
    let real = home.path().join("store");
    std::fs::create_dir(&real)?;
    let link = home.path().join("alias");
    std::os::unix::fs::symlink(&real, &link)?;
    let direct = real_root(home.path(), &real)?;
    let via_link = real_root(home.path(), &link)?;
    assert_eq!(direct, via_link);
    assert_eq!(
        real_root(home.path(), &link.join("sub"))?,
        real_root(home.path(), &real.join("sub"))?
    );
    assert_ne!(direct, real_root(home.path(), &home.path().join("other"))?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_symlink_into_the_config_dir_is_refused() -> TestResult {
    let home = tempfile::tempdir()?;
    let config = home.path().join(".config/fleet");
    std::fs::create_dir_all(&config)?;
    let link = home.path().join("innocent");
    std::os::unix::fs::symlink(&config, &link)?;
    assert_eq!(
        real_root(home.path(), &link.join("profiles")),
        Err(StoreError::ForbiddenRoot)
    );
    assert_eq!(
        real_root(home.path(), &link),
        Err(StoreError::ForbiddenRoot)
    );
    Ok(())
}

fn fs_ignores_case(dir: &Path) -> std::io::Result<bool> {
    let lower = dir.join("case-probe");
    std::fs::create_dir(&lower)?;
    let upper = dir.join("CASE-PROBE");
    Ok(upper.exists())
}

#[test]
fn a_case_variant_of_the_config_dir_is_refused_where_case_is_ignored() -> TestResult {
    let home = tempfile::tempdir()?;
    std::fs::create_dir_all(home.path().join(".config/fleet"))?;
    let variant = home.path().join(".CONFIG/Fleet/profiles");
    let result = real_root(home.path(), &variant);
    if fs_ignores_case(home.path())? {
        assert_eq!(result, Err(StoreError::ForbiddenRoot));
        assert_eq!(
            real_root(home.path(), &home.path().join("Store"))?,
            real_root(home.path(), &home.path().join("STORE"))?
        );
    } else {
        assert!(result.is_ok());
        assert_ne!(
            real_root(home.path(), &home.path().join("Store"))?,
            real_root(home.path(), &home.path().join("STORE"))?
        );
    }
    Ok(())
}

#[test]
fn relative_home_or_cwd_is_refused() {
    let rel = resolve_store_root(None, None, None, Path::new("home"), Path::new(CWD));
    assert_eq!(rel, Err(StoreError::NotAbsolute));
    let rel = resolve_store_root(None, None, None, Path::new(HOME), Path::new("work"));
    assert_eq!(rel, Err(StoreError::NotAbsolute));
}

#[test]
fn store_under_a_relative_root_works_at_the_absolute_path() -> TestResult {
    let cwd = tempfile::tempdir()?;
    let root = resolve_store_root(
        Some(Path::new("rel/store")),
        None,
        None,
        Path::new(HOME),
        cwd.path(),
    )?;
    assert_eq!(root.path(), cwd.path().join("rel/store"));
    let store = Store::open(&root)?;
    let lock = store.lock()?;
    let hash = store.put(&lock, &profile("rel"))?;
    assert!(
        cwd.path()
            .join("rel/store/objects")
            .join(format!("{hash}.json"))
            .is_file()
    );
    assert_eq!(store.get(&hash)?, profile("rel"));
    Ok(())
}

#[test]
fn error_messages_never_carry_paths() {
    let all = [
        StoreError::NotAbsolute,
        StoreError::ForbiddenRoot,
        StoreError::LockHeld,
        StoreError::Tampered,
        StoreError::NotRegularFile,
        StoreError::MissingObject,
        StoreError::TooLarge,
        StoreError::InvalidRefs,
        StoreError::InvalidRefName,
        StoreError::Io(std::io::ErrorKind::NotFound),
    ];
    for e in all {
        assert!(!e.to_string().contains('/'));
    }
}

fn local_entry(p: &Profile) -> RefEntry {
    RefEntry {
        hash: p.hash(),
        origin: "local".to_owned(),
        provenance: "capture".to_owned(),
    }
}

#[test]
fn add_ref_reports_new_same_and_name_taken_and_writes_only_for_new() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let one = profile("one\n");
    let two = profile("two\n");
    let name = RefName::new("a")?;
    assert_eq!(
        store.add_ref(&lock, name.clone(), &one, local_entry(&one))?,
        AddRef::New
    );
    assert_eq!(store.read_refs()?.get(&name), Some(&local_entry(&one)));
    assert_eq!(store.get(&one.hash())?, one);
    let before = store.read_refs()?;
    assert_eq!(
        store.add_ref(&lock, name.clone(), &one, local_entry(&one))?,
        AddRef::Same
    );
    assert_eq!(store.read_refs()?, before);
    assert_eq!(
        store.add_ref(&lock, name, &two, local_entry(&two))?,
        AddRef::NameTaken
    );
    assert_eq!(store.read_refs()?, before);
    assert_eq!(store.objects()?, vec![one.hash()]);
    Ok(())
}

#[test]
fn add_ref_refuses_an_entry_hash_that_is_not_the_profiles_and_writes_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path())?;
    let lock = store.lock()?;
    let p = profile("one\n");
    let other = profile("other\n");
    let result = store.add_ref(&lock, RefName::new("a")?, &p, local_entry(&other));
    assert_eq!(result, Err(StoreError::Tampered));
    assert!(store.read_refs()?.iter().next().is_none());
    assert_eq!(store.objects()?, Vec::new());
    Ok(())
}
