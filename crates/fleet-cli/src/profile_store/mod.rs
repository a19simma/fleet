//! Local Profile store: content-addressed objects, named refs and a single-writer lock.
//!
//! Layout under the root: `lock`, `objects/<hash>.json` (canonical Profile bytes, read-only,
//! re-hashed on every read) and `refs.json` (name to hash, origin and provenance). Layer
//! objects and `layer-refs.json` live apart, in [`layer`].

mod layer;
mod lock;
mod root;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fleet_core::{Profile, ProfileHash};
use fleet_proto::MAX_PROFILE_JSON_BYTES;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

pub use layer::{LayerDigest, LayerKind, LayerRefEntry, LayerRefs};
pub use lock::StoreLock;
pub use root::{STORE_VAR, StoreRoot, resolve_store_root};

/// A store failure. Messages are fixed and never echo paths or stored content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreError {
    /// The home or working directory handed to the resolver is relative.
    NotAbsolute,
    /// The chosen root lies inside `~/.config/fleet`.
    ForbiddenRoot,
    /// Another open descriptor holds the store lock.
    LockHeld,
    /// A stored object's bytes do not match its hash.
    Tampered,
    /// A stored object is a symlink or not a regular file.
    NotRegularFile,
    /// No object exists for the hash.
    MissingObject,
    /// A stored file exceeds the size cap.
    TooLarge,
    /// `refs.json` is malformed, has a duplicate key or a bad name or hash.
    InvalidRefs,
    /// A ref name is outside the allowed alphabet or length.
    InvalidRefName,
    /// A filesystem operation failed.
    Io(ErrorKind),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAbsolute => write!(
                f,
                "profile store: home or working directory is not absolute"
            ),
            Self::ForbiddenRoot => write!(
                f,
                "profile store: root must not be inside the fleet config directory"
            ),
            Self::LockHeld => write!(f, "profile store: locked by another fleet process"),
            Self::Tampered => write!(f, "profile store: object does not match its hash"),
            Self::NotRegularFile => write!(f, "profile store: object is not a regular file"),
            Self::MissingObject => write!(f, "profile store: object not found"),
            Self::TooLarge => write!(f, "profile store: file exceeds the size limit"),
            Self::InvalidRefs => write!(f, "profile store: refs.json is invalid"),
            Self::InvalidRefName => write!(f, "profile store: invalid profile name"),
            Self::Io(kind) => write!(f, "profile store: filesystem error: {kind}"),
        }
    }
}

impl std::error::Error for StoreError {}

fn io(e: &std::io::Error) -> StoreError {
    StoreError::Io(e.kind())
}

const REF_NAME_MAX: usize = 64;

/// The most entries [`Store::objects`] reads from `objects/`.
pub const MAX_OBJECTS: usize = 65_536;

/// A local profile name: 1 to 64 of `A-Z a-z 0-9 . _ -`, not starting with `.` or `-`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RefName(String);

impl RefName {
    /// Validates a name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidRefName`] for any other input.
    pub fn new(raw: &str) -> Result<Self, StoreError> {
        let ok = (1..=REF_NAME_MAX).contains(&raw.len())
            && !raw.starts_with(['.', '-'])
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if ok {
            Ok(Self(raw.to_owned()))
        } else {
            Err(StoreError::InvalidRefName)
        }
    }

    /// The name text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The default local name of the Platform layer.
    #[must_use]
    pub fn platform() -> Self {
        Self(LayerKind::Platform.as_str().to_owned())
    }
}

impl From<&fleet_core::BoxName> for RefName {
    /// A Box name is `box-` and digits, always a valid local name.
    fn from(name: &fleet_core::BoxName) -> Self {
        Self(name.as_str().to_owned())
    }
}

/// The outcome of [`Store::add_ref`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddRef {
    /// The object was written, read back and the ref recorded.
    New,
    /// The name already holds an identical entry; nothing was written.
    Same,
    /// The name holds a different entry; nothing was written.
    NameTaken,
}

/// The outcome of [`Store::refresh_pulled_ref`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshRef {
    /// The object was written, read back and the ref recorded or moved.
    Refreshed,
    /// The name already holds an identical entry; nothing was written.
    Same,
    /// The name holds a ref with other provenance or another server, owner or name; nothing was
    /// written.
    NameTaken,
    /// The name holds a ref of the same identity at this version or a newer one; nothing was
    /// written.
    Stale,
}

/// The server, owner, name and version a pulled ref records as its `origin`.
///
/// Renders as `server=<url> owner=<owner> name=<name> version=<n>`. [`PulledOrigin::parse`]
/// accepts only text that renders back to itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledOrigin {
    server: String,
    owner: String,
    name: String,
    version: u32,
}

impl PulledOrigin {
    /// The origin of version `version` of `name`, owned by `owner` on `server`.
    #[must_use]
    pub const fn new(server: String, owner: String, name: String, version: u32) -> Self {
        Self {
            server,
            owner,
            name,
            version,
        }
    }

    /// Parses a rendered origin; `None` for any text that does not render back to itself.
    #[must_use]
    pub fn parse(origin: &str) -> Option<Self> {
        let rest = origin.strip_prefix("server=")?;
        let (rest, version) = rest.rsplit_once(" version=")?;
        let (rest, name) = rest.rsplit_once(" name=")?;
        let (server, owner) = rest.split_once(" owner=")?;
        let parsed = Self::new(
            server.to_owned(),
            owner.to_owned(),
            name.to_owned(),
            version.parse().ok()?,
        );
        (parsed.to_string() == origin).then_some(parsed)
    }

    fn same_identity(&self, other: &Self) -> bool {
        self.server == other.server && self.owner == other.owner && self.name == other.name
    }
}

impl fmt::Display for PulledOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "server={} owner={} name={} version={}",
            self.server, self.owner, self.name, self.version
        )
    }
}

/// One ref: the object it names and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEntry {
    /// The object hash.
    pub hash: ProfileHash,
    /// Where the Profile came from, such as `local` or `server`.
    pub origin: String,
    /// Free-form provenance, such as the server Profile id and version.
    pub provenance: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEntry {
    hash: String,
    origin: String,
    provenance: String,
}

/// The name to object map stored in `refs.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refs(BTreeMap<RefName, RefEntry>);

impl Refs {
    /// The entry for `name`.
    pub fn get(&self, name: &RefName) -> Option<&RefEntry> {
        self.0.get(name)
    }

    /// Sets `name` to `entry`, returning the previous entry.
    pub fn insert(&mut self, name: RefName, entry: RefEntry) -> Option<RefEntry> {
        self.0.insert(name, entry)
    }

    /// Every ref in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&RefName, &RefEntry)> {
        self.0.iter()
    }

    fn to_json(&self) -> Vec<u8> {
        let wire: BTreeMap<&str, WireEntry> = self
            .0
            .iter()
            .map(|(name, entry)| {
                (
                    name.as_str(),
                    WireEntry {
                        hash: entry.hash.to_string(),
                        origin: entry.origin.clone(),
                        provenance: entry.provenance.clone(),
                    },
                )
            })
            .collect();
        #[expect(
            clippy::expect_used,
            reason = "a map of strings always serialises to JSON"
        )]
        let mut out = serde_json::to_vec_pretty(&wire).expect("refs serialise");
        out.push(b'\n');
        out
    }
}

impl<'de> Deserialize<'de> for Refs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RefsVisitor;
        impl<'de> Visitor<'de> for RefsVisitor {
            type Value = Refs;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "a map of profile names")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Refs, A::Error> {
                let mut out = BTreeMap::new();
                while let Some((name, wire)) = map.next_entry::<String, WireEntry>()? {
                    let name = RefName::new(&name).map_err(|_| de::Error::custom("bad name"))?;
                    let hash = ProfileHash::from_hex(&wire.hash)
                        .map_err(|_| de::Error::custom("bad hash"))?;
                    let entry = RefEntry {
                        hash,
                        origin: wire.origin,
                        provenance: wire.provenance,
                    };
                    if out.insert(name, entry).is_some() {
                        return Err(de::Error::custom("duplicate name"));
                    }
                }
                Ok(Refs(out))
            }
        }
        deserializer.deserialize_map(RefsVisitor)
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// An opened store rooted at a resolved [`StoreRoot`].
#[derive(Debug)]
pub struct Store {
    root: PathBuf,
}

fn read_capped(file: std::fs::File, max: usize) -> Result<Vec<u8>, StoreError> {
    let cap = u64::try_from(max).map_err(|_| StoreError::TooLarge)?;
    let mut bytes = Vec::new();
    file.take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io(&e))?;
    if bytes.len() > max {
        return Err(StoreError::TooLarge);
    }
    Ok(bytes)
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(path)
}

#[cfg(not(unix))]
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

fn write_replace(target: &Path, bytes: &[u8], read_only: bool) -> Result<(), StoreError> {
    let dir = target
        .parent()
        .ok_or(StoreError::Io(ErrorKind::InvalidInput))?;
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{}-{n}", std::process::id()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| io(&e))?;
        file.write_all(bytes).map_err(|e| io(&e))?;
        file.sync_all().map_err(|e| io(&e))?;
        if read_only {
            let mut perms = file.metadata().map_err(|e| io(&e))?.permissions();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                perms.set_mode(0o444);
            }
            #[cfg(not(unix))]
            perms.set_readonly(true);
            file.set_permissions(perms).map_err(|e| io(&e))?;
        }
        std::fs::rename(&tmp, target).map_err(|e| io(&e))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

impl Store {
    /// Opens the store, creating the root and `objects/` when absent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when a directory cannot be created.
    pub fn open(root: &StoreRoot) -> Result<Self, StoreError> {
        let root = root.path().to_path_buf();
        std::fs::create_dir_all(root.join("objects")).map_err(|e| io(&e))?;
        Ok(Self { root })
    }

    /// The store root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Takes the single-writer lock: an exclusive `flock` on `<root>/lock`, held until the
    /// returned [`StoreLock`] drops or the process exits.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::LockHeld`] when another open descriptor holds the lock, else
    /// [`StoreError::Io`].
    pub fn lock(&self) -> Result<StoreLock, StoreError> {
        lock::acquire(&self.root.join("lock"))
    }

    fn object_path(&self, hash: &ProfileHash) -> PathBuf {
        self.root.join("objects").join(format!("{hash}.json"))
    }

    /// Writes `profile` as `objects/<hash>.json` (read-only) and returns its hash.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::TooLarge`] past the Profile size cap, else [`StoreError::Io`].
    pub fn put(&self, _lock: &StoreLock, profile: &Profile) -> Result<ProfileHash, StoreError> {
        let bytes = profile.canonical_json();
        if bytes.len() > MAX_PROFILE_JSON_BYTES {
            return Err(StoreError::TooLarge);
        }
        let hash = profile.hash();
        write_replace(&self.object_path(&hash), &bytes, true)?;
        Ok(hash)
    }

    /// Reads the object for `hash`, refusing a symlink, a non-file, or bytes that are not the
    /// canonical form of a Profile with that hash.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::MissingObject`], [`StoreError::NotRegularFile`],
    /// [`StoreError::TooLarge`] or [`StoreError::Tampered`].
    pub fn get(&self, hash: &ProfileHash) -> Result<Profile, StoreError> {
        let path = self.object_path(hash);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => return Err(StoreError::NotRegularFile),
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(StoreError::MissingObject),
            Err(e) => return Err(io(&e)),
        }
        let file = open_no_follow(&path).map_err(|_| StoreError::NotRegularFile)?;
        if !file.metadata().map_err(|e| io(&e))?.is_file() {
            return Err(StoreError::NotRegularFile);
        }
        let bytes = read_capped(file, MAX_PROFILE_JSON_BYTES)?;
        let profile = Profile::from_stored_json(&bytes).map_err(|_| StoreError::Tampered)?;
        if profile.canonical_json() != bytes || profile.hash() != *hash {
            return Err(StoreError::Tampered);
        }
        Ok(profile)
    }

    /// Reads `refs.json`; an absent file is an empty map. Every named object must exist as a
    /// regular file.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidRefs`] for bad JSON, duplicate keys, a bad name or a
    /// non-hex hash, [`StoreError::MissingObject`] for a hash with no object,
    /// [`StoreError::TooLarge`] past the cap.
    pub fn read_refs(&self) -> Result<Refs, StoreError> {
        let refs = self.read_refs_for_repair()?;
        for (_, entry) in refs.iter() {
            match std::fs::symlink_metadata(self.object_path(&entry.hash)) {
                Ok(meta) if meta.file_type().is_file() => {}
                Ok(_) => return Err(StoreError::NotRegularFile),
                Err(_) => return Err(StoreError::MissingObject),
            }
        }
        Ok(refs)
    }

    /// Reads `refs.json` without checking that the named objects exist, so `rm` can drop a
    /// ref whose object is gone.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidRefs`] for bad JSON, duplicate keys, a bad name or a
    /// non-hex hash, and [`StoreError::TooLarge`] past the cap.
    pub fn read_refs_for_repair(&self) -> Result<Refs, StoreError> {
        let file = match open_no_follow(&self.root.join("refs.json")) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Refs::default()),
            Err(_) => return Err(StoreError::InvalidRefs),
        };
        let bytes = read_capped(file, MAX_PROFILE_JSON_BYTES)?;
        serde_json::from_slice(&bytes).map_err(|_| StoreError::InvalidRefs)
    }

    /// Every hash with a regular file at `objects/<hash>.json`, in hash order. Other entries
    /// are skipped.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::TooLarge`] past [`MAX_OBJECTS`] entries, else [`StoreError::Io`].
    pub fn objects(&self) -> Result<Vec<ProfileHash>, StoreError> {
        let entries = std::fs::read_dir(self.root.join("objects")).map_err(|e| io(&e))?;
        let mut out = Vec::new();
        for (seen, entry) in entries.enumerate() {
            if seen >= MAX_OBJECTS {
                return Err(StoreError::TooLarge);
            }
            let entry = entry.map_err(|e| io(&e))?;
            let name = entry.file_name();
            let Some(hash) = name
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|h| ProfileHash::from_hex(h).ok())
            else {
                continue;
            };
            if entry.file_type().map_err(|e| io(&e))?.is_file() {
                out.push(hash);
            }
        }
        out.sort_by_key(ToString::to_string);
        Ok(out)
    }

    /// Deletes `objects/<hash>.json`; an absent object is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotRegularFile`] when the entry is not a regular file, else
    /// [`StoreError::Io`].
    pub fn remove_object(&self, _lock: &StoreLock, hash: &ProfileHash) -> Result<(), StoreError> {
        let path = self.object_path(hash);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => return Err(StoreError::NotRegularFile),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io(&e)),
        }
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io(&e)),
        }
    }

    /// Records `entry` under `name` for `profile`, under the held store lock.
    ///
    /// An absent name gets the object written, read back re-hashed, then the ref. A name that
    /// already holds `entry` is [`AddRef::Same`]; any other entry is [`AddRef::NameTaken`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Tampered`] when `entry.hash` is not the hash of `profile` or the
    /// readback does not match it, with no ref written, and any read or write error.
    pub fn add_ref(
        &self,
        lock: &StoreLock,
        name: RefName,
        profile: &Profile,
        entry: RefEntry,
    ) -> Result<AddRef, StoreError> {
        self.add_ref_with(lock, name, profile, entry, &|hash| self.get(hash))
    }

    fn add_ref_with(
        &self,
        lock: &StoreLock,
        name: RefName,
        profile: &Profile,
        entry: RefEntry,
        read_back: &dyn Fn(&ProfileHash) -> Result<Profile, StoreError>,
    ) -> Result<AddRef, StoreError> {
        let refs = self.read_refs()?;
        if let Some(existing) = refs.get(&name) {
            return Ok(if *existing == entry {
                AddRef::Same
            } else {
                AddRef::NameTaken
            });
        }
        self.write_ref(lock, refs, name, profile, entry, read_back)?;
        Ok(AddRef::New)
    }

    /// Records or moves the pulled ref `name` to version `origin` of `profile`, under the held
    /// store lock.
    ///
    /// An absent name, or a name whose ref has the same `provenance`, server, owner and name at
    /// a lower version, gets the object written, read back re-hashed, then the ref. A name that
    /// already holds this exact entry is [`RefreshRef::Same`]. Any other provenance or identity
    /// is [`RefreshRef::NameTaken`], and the same identity at this version or a newer one is
    /// [`RefreshRef::Stale`]: server versions only go up, so that reply is a rollback or a
    /// replay.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Tampered`] when `hash` is not the hash of `profile` or the readback
    /// does not match it, with no ref written, and any read or write error.
    pub fn refresh_pulled_ref(
        &self,
        lock: &StoreLock,
        name: RefName,
        profile: &Profile,
        hash: ProfileHash,
        origin: &PulledOrigin,
        provenance: &str,
    ) -> Result<RefreshRef, StoreError> {
        let entry = RefEntry {
            hash,
            origin: origin.to_string(),
            provenance: provenance.to_owned(),
        };
        let refs = self.read_refs()?;
        if let Some(existing) = refs.get(&name) {
            if *existing == entry {
                return Ok(RefreshRef::Same);
            }
            let stored = PulledOrigin::parse(&existing.origin)
                .filter(|stored| existing.provenance == provenance && stored.same_identity(origin));
            let Some(stored) = stored else {
                return Ok(RefreshRef::NameTaken);
            };
            if origin.version <= stored.version {
                return Ok(RefreshRef::Stale);
            }
        }
        self.write_ref(lock, refs, name, profile, entry, &|hash| self.get(hash))?;
        Ok(RefreshRef::Refreshed)
    }

    fn write_ref(
        &self,
        lock: &StoreLock,
        mut refs: Refs,
        name: RefName,
        profile: &Profile,
        entry: RefEntry,
        read_back: &dyn Fn(&ProfileHash) -> Result<Profile, StoreError>,
    ) -> Result<(), StoreError> {
        if profile.hash() != entry.hash {
            return Err(StoreError::Tampered);
        }
        let written = self.put(lock, profile)?;
        if written != entry.hash || read_back(&written)?.hash() != entry.hash {
            return Err(StoreError::Tampered);
        }
        refs.insert(name, entry);
        self.write_refs(lock, &refs)
    }

    /// Replaces `refs.json` via a temporary file and rename.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::TooLarge`] past the cap, else [`StoreError::Io`].
    pub fn write_refs(&self, _lock: &StoreLock, refs: &Refs) -> Result<(), StoreError> {
        let bytes = refs.to_json();
        if bytes.len() > MAX_PROFILE_JSON_BYTES {
            return Err(StoreError::TooLarge);
        }
        write_replace(&self.root.join("refs.json"), &bytes, false)
    }
}
