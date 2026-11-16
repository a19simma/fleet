//! Layer objects and `layer-refs.json`.
//!
//! A layer object is the UTF-8 text of one Platform or Box layer version at
//! `layers/<platform|box>/<LayerHash>.md`, read-only and re-hashed on every read. `layer-refs.json`
//! maps a local layer name to its kind, version, Box mode, hash and provenance. Layers stay out
//! of `objects/` and `refs.json`, so `gc`, `push --all`, `profile use` and `local` never see them.

use std::collections::BTreeMap;
use std::fmt;
use std::io::ErrorKind;
use std::path::PathBuf;

use fleet_core::{BoxLayer, BoxLayerMode, LayerHash, MAX_LAYER_TEXT_BYTES, PlatformLayerText};
use fleet_proto::MAX_PROFILE_JSON_BYTES;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use super::{
    RefName, Store, StoreError, StoreLock, io, open_no_follow, read_capped, write_replace,
};

const LAYERS_DIR: &str = "layers";
const LAYER_REFS: &str = "layer-refs.json";
const HASH_HEX_LEN: usize = 64;

/// Which layer an object or ref holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerKind {
    /// The global Platform layer.
    Platform,
    /// One Box layer of the caller.
    Box,
}

impl LayerKind {
    /// The lowercase name, also the directory under `layers/`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Platform => "platform",
            Self::Box => "box",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "platform" => Some(Self::Platform),
            "box" => Some(Self::Box),
            _ => None,
        }
    }

    fn hash(self, text: &str) -> Result<LayerHash, StoreError> {
        match self {
            Self::Platform => PlatformLayerText::new(text.to_owned()).map(|t| t.hash()),
            Self::Box => BoxLayer::new(BoxLayerMode::Append, text.to_owned()).map(|l| l.hash()),
        }
        .map_err(|_| StoreError::TooLarge)
    }
}

fn mode_name(mode: BoxLayerMode) -> &'static str {
    mode.as_str()
}

fn parse_mode(raw: &str) -> Option<BoxLayerMode> {
    match raw {
        "append" => Some(BoxLayerMode::Append),
        "replace" => Some(BoxLayerMode::Replace),
        _ => None,
    }
}

/// A layer hash as 64 lowercase hex characters, the name of its object file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LayerDigest(String);

impl LayerDigest {
    /// Validates 64 lowercase hex characters.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidRefs`] for any other input.
    pub fn new(raw: &str) -> Result<Self, StoreError> {
        let ok = raw.len() == HASH_HEX_LEN
            && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if ok {
            Ok(Self(raw.to_owned()))
        } else {
            Err(StoreError::InvalidRefs)
        }
    }

    /// The digest of `hash`.
    pub fn of(hash: &LayerHash) -> Self {
        Self(hash.to_string())
    }

    /// The hex text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LayerDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One layer ref: the object it names and the server version it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerRefEntry {
    /// Platform or Box.
    pub kind: LayerKind,
    /// The server version.
    pub version: u32,
    /// The Box layer mode; `None` for the Platform layer.
    pub mode: Option<BoxLayerMode>,
    /// The object hash.
    pub hash: LayerDigest,
    /// Where the layer came from, such as the server, the Box and the version.
    pub provenance: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireLayerEntry {
    kind: String,
    version: u32,
    mode: Option<String>,
    hash: String,
    provenance: String,
}

impl WireLayerEntry {
    fn checked(self) -> Option<LayerRefEntry> {
        let kind = LayerKind::parse(&self.kind)?;
        let mode = match (kind, self.mode.as_deref()) {
            (LayerKind::Platform, None) => None,
            (LayerKind::Box, Some(raw)) => Some(parse_mode(raw)?),
            _ => return None,
        };
        if self.version == 0 {
            return None;
        }
        Some(LayerRefEntry {
            kind,
            version: self.version,
            mode,
            hash: LayerDigest::new(&self.hash).ok()?,
            provenance: self.provenance,
        })
    }
}

/// The local name to layer map stored in `layer-refs.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayerRefs(BTreeMap<RefName, LayerRefEntry>);

impl LayerRefs {
    /// The entry for `name`.
    pub fn get(&self, name: &RefName) -> Option<&LayerRefEntry> {
        self.0.get(name)
    }

    /// Sets `name` to `entry`, returning the previous entry.
    pub fn insert(&mut self, name: RefName, entry: LayerRefEntry) -> Option<LayerRefEntry> {
        self.0.insert(name, entry)
    }

    /// Every layer ref in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&RefName, &LayerRefEntry)> {
        self.0.iter()
    }

    fn to_json(&self) -> Vec<u8> {
        let wire: BTreeMap<&str, WireLayerEntry> = self
            .0
            .iter()
            .map(|(name, entry)| {
                (
                    name.as_str(),
                    WireLayerEntry {
                        kind: entry.kind.as_str().to_owned(),
                        version: entry.version,
                        mode: entry.mode.map(|m| mode_name(m).to_owned()),
                        hash: entry.hash.0.clone(),
                        provenance: entry.provenance.clone(),
                    },
                )
            })
            .collect();
        #[expect(
            clippy::expect_used,
            reason = "a map of strings and numbers always serialises to JSON"
        )]
        let mut out = serde_json::to_vec_pretty(&wire).expect("layer refs serialise");
        out.push(b'\n');
        out
    }
}

impl<'de> Deserialize<'de> for LayerRefs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LayerRefsVisitor;
        impl<'de> Visitor<'de> for LayerRefsVisitor {
            type Value = LayerRefs;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "a map of layer names")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<LayerRefs, A::Error> {
                let mut out = BTreeMap::new();
                while let Some((name, wire)) = map.next_entry::<String, WireLayerEntry>()? {
                    let name = RefName::new(&name).map_err(|_| de::Error::custom("bad name"))?;
                    let entry = wire
                        .checked()
                        .ok_or_else(|| de::Error::custom("bad entry"))?;
                    if out.insert(name, entry).is_some() {
                        return Err(de::Error::custom("duplicate name"));
                    }
                }
                Ok(LayerRefs(out))
            }
        }
        deserializer.deserialize_map(LayerRefsVisitor)
    }
}

impl Store {
    fn layer_path(&self, kind: LayerKind, hash: &LayerDigest) -> PathBuf {
        self.root
            .join(LAYERS_DIR)
            .join(kind.as_str())
            .join(format!("{hash}.md"))
    }

    /// Writes `text` as `layers/<kind>/<hash>.md` (read-only) and returns its hash.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::TooLarge`] past `MAX_LAYER_TEXT_BYTES`, else [`StoreError::Io`].
    pub fn put_layer(
        &self,
        _lock: &StoreLock,
        kind: LayerKind,
        text: &str,
    ) -> Result<LayerDigest, StoreError> {
        let digest = LayerDigest::of(&kind.hash(text)?);
        let path = self.layer_path(kind, &digest);
        let dir = path
            .parent()
            .ok_or(StoreError::Io(ErrorKind::InvalidInput))?;
        std::fs::create_dir_all(dir).map_err(|e| io(&e))?;
        write_replace(&path, text.as_bytes(), true)?;
        Ok(digest)
    }

    /// Reads the layer object for `hash`, refusing a symlink, a non-file, text past the cap, or
    /// bytes whose hash differs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::MissingObject`], [`StoreError::NotRegularFile`],
    /// [`StoreError::TooLarge`] or [`StoreError::Tampered`].
    pub fn get_layer(&self, kind: LayerKind, hash: &LayerDigest) -> Result<String, StoreError> {
        let path = self.layer_path(kind, hash);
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
        let bytes = read_capped(file, MAX_LAYER_TEXT_BYTES)?;
        let text = String::from_utf8(bytes).map_err(|_| StoreError::Tampered)?;
        if LayerDigest::of(&kind.hash(&text)?) != *hash {
            return Err(StoreError::Tampered);
        }
        Ok(text)
    }

    /// Reads `layer-refs.json`; an absent file is an empty map. Every named object must exist as
    /// a regular file.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidRefs`] for bad JSON, a duplicate key, an unknown field, a bad
    /// name, kind, mode, version or hash, [`StoreError::MissingObject`] for a hash with no object,
    /// [`StoreError::NotRegularFile`] for an object that is a symlink or not a regular file and
    /// [`StoreError::TooLarge`] past the cap.
    pub fn read_layer_refs(&self) -> Result<LayerRefs, StoreError> {
        let file = match open_no_follow(&self.root.join(LAYER_REFS)) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(LayerRefs::default()),
            Err(_) => return Err(StoreError::InvalidRefs),
        };
        let bytes = read_capped(file, MAX_PROFILE_JSON_BYTES)?;
        let refs: LayerRefs =
            serde_json::from_slice(&bytes).map_err(|_| StoreError::InvalidRefs)?;
        for (_, entry) in refs.iter() {
            match std::fs::symlink_metadata(self.layer_path(entry.kind, &entry.hash)) {
                Ok(meta) if meta.file_type().is_file() => {}
                Ok(_) => return Err(StoreError::NotRegularFile),
                Err(_) => return Err(StoreError::MissingObject),
            }
        }
        Ok(refs)
    }

    /// Replaces `layer-refs.json` via a temporary file and rename.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::TooLarge`] past the cap, else [`StoreError::Io`].
    pub fn write_layer_refs(&self, _lock: &StoreLock, refs: &LayerRefs) -> Result<(), StoreError> {
        let bytes = refs.to_json();
        if bytes.len() > MAX_PROFILE_JSON_BYTES {
            return Err(StoreError::TooLarge);
        }
        write_replace(&self.root.join(LAYER_REFS), &bytes, false)
    }
}
