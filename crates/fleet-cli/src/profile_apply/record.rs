//! The journal, the Applied manifest and the active pointer, and their strict JSON form.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use fleet_core::ProfileHash;
use fleet_core::profile::local_path::LocalPath;
use fleet_core::profile::projection::Owned;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::profile_store::{RefEntry, RefName};

const TXN_MAX: usize = 32;
const SHA256_HEX: usize = 64;

/// Parses JSON and refuses an object that repeats a key at any depth.
pub(super) fn parse_strict(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Strict>(bytes).ok().map(|s| s.0)
}

struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON without repeated keys")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(Strict(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some((key, Strict(v))) = map.next_entry::<String, Strict>()? {
            if out.insert(key, v).is_some() {
                return Err(de::Error::custom("repeated key"));
            }
        }
        Ok(Value::Object(out))
    }
}

fn from_strict<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Option<T> {
    serde_json::from_value(parse_strict(bytes)?).ok()
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == SHA256_HEX && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A transaction id: 1 to 32 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Txn(String);

impl Txn {
    pub(super) fn new(raw: String) -> Option<Self> {
        let ok = !raw.is_empty()
            && raw.len() <= TXN_MAX
            && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        ok.then_some(Self(raw))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

/// How far a switch got: before or after the commit point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Phase {
    Staged,
    Committed,
}

/// One owned unit a switch moves: a file or a skill directory.
#[derive(Debug, Clone)]
pub(super) struct Unit {
    pub(super) path: LocalPath,
    pub(super) old: bool,
    pub(super) new: bool,
}

/// A ref the switch adds at its commit point and drops when it rolls back.
#[derive(Debug, Clone)]
pub(super) struct JournalRef {
    pub(super) name: RefName,
    pub(super) entry: RefEntry,
}

/// The write-ahead record of one switch.
#[derive(Debug, Clone)]
pub(super) struct Journal {
    pub(super) txn: Txn,
    pub(super) target: Option<PathBuf>,
    pub(super) refs: Vec<JournalRef>,
    pub(super) name: RefName,
    pub(super) from: Option<ProfileHash>,
    pub(super) to: ProfileHash,
    pub(super) phase: Phase,
    pub(super) units: Vec<Unit>,
    pub(super) settings_old: Option<bool>,
    pub(super) manifest_old: bool,
    pub(super) active_old: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireUnit {
    path: String,
    old: bool,
    new: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRef {
    name: String,
    hash: String,
    origin: String,
    provenance: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireJournal {
    txn: String,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    refs: Vec<WireRef>,
    name: String,
    from: Option<String>,
    to: String,
    phase: Phase,
    units: Vec<WireUnit>,
    settings_old: Option<bool>,
    manifest_old: bool,
    active_old: bool,
}

impl Journal {
    pub(super) fn to_json(&self) -> Vec<u8> {
        let wire = WireJournal {
            txn: self.txn.0.clone(),
            target: self
                .target
                .as_ref()
                .and_then(|t| t.to_str())
                .map(ToOwned::to_owned),
            refs: self
                .refs
                .iter()
                .map(|r| WireRef {
                    name: r.name.as_str().to_owned(),
                    hash: r.entry.hash.to_string(),
                    origin: r.entry.origin.clone(),
                    provenance: r.entry.provenance.clone(),
                })
                .collect(),
            name: self.name.as_str().to_owned(),
            from: self.from.as_ref().map(ToString::to_string),
            to: self.to.to_string(),
            phase: self.phase,
            units: self
                .units
                .iter()
                .map(|u| WireUnit {
                    path: u.path.as_str().to_owned(),
                    old: u.old,
                    new: u.new,
                })
                .collect(),
            settings_old: self.settings_old,
            manifest_old: self.manifest_old,
            active_old: self.active_old,
        };
        serde_json::to_vec_pretty(&wire).unwrap_or_default()
    }

    /// Parses and checks a journal; every unit path passes the path guard.
    pub(super) fn parse(bytes: &[u8]) -> Option<Self> {
        let wire: WireJournal = from_strict(bytes)?;
        let units = wire
            .units
            .into_iter()
            .map(|u| {
                Some(Unit {
                    path: LocalPath::new(&u.path).ok()?,
                    old: u.old,
                    new: u.new,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let refs = wire
            .refs
            .into_iter()
            .map(|r| {
                Some(JournalRef {
                    name: RefName::new(&r.name).ok()?,
                    entry: RefEntry {
                        hash: ProfileHash::from_hex(&r.hash).ok()?,
                        origin: r.origin,
                        provenance: r.provenance,
                    },
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            txn: Txn::new(wire.txn)?,
            target: wire.target.map(PathBuf::from),
            refs,
            name: RefName::new(&wire.name).ok()?,
            from: match wire.from {
                Some(h) => Some(ProfileHash::from_hex(&h).ok()?),
                None => None,
            },
            to: ProfileHash::from_hex(&wire.to).ok()?,
            phase: wire.phase,
            units,
            settings_old: wire.settings_old,
            manifest_old: wire.manifest_old,
            active_old: wire.active_old,
        })
    }
}

/// The Applied manifest of a Target: what the active Profile wrote, with hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The ref name that was applied.
    pub name: RefName,
    /// The hash of the applied Profile.
    pub hash: ProfileHash,
    /// The units the applied Profile owns; passed back as `PlanInput::owned`.
    pub owned: Owned,
    /// Every written file, Target-relative, to the lowercase hex sha256 of its bytes.
    pub files: BTreeMap<String, String>,
    /// The lowercase hex sha256 of the `settings.json` bytes written, when the switch wrote it.
    pub settings: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireManifest {
    name: String,
    hash: String,
    owned: Owned,
    files: BTreeMap<String, String>,
    settings: Option<String>,
}

impl Manifest {
    pub(super) fn to_json(&self) -> Vec<u8> {
        let wire = WireManifest {
            name: self.name.as_str().to_owned(),
            hash: self.hash.to_string(),
            owned: self.owned.clone(),
            files: self.files.clone(),
            settings: self.settings.clone(),
        };
        serde_json::to_vec_pretty(&wire).unwrap_or_default()
    }

    pub(super) fn parse(bytes: &[u8]) -> Option<Self> {
        let wire: WireManifest = from_strict(bytes)?;
        let paths_ok = wire
            .files
            .iter()
            .all(|(path, hash)| LocalPath::new(path).is_ok() && is_sha256_hex(hash));
        let settings_ok = wire.settings.as_deref().is_none_or(is_sha256_hex);
        (paths_ok && settings_ok).then_some(())?;
        Some(Self {
            name: RefName::new(&wire.name).ok()?,
            hash: ProfileHash::from_hex(&wire.hash).ok()?,
            owned: wire.owned,
            files: wire.files,
            settings: wire.settings,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireActive {
    name: String,
    hash: String,
}

/// The bytes of the active pointer file: `{"name": .., "hash": ..}`.
pub(super) fn active_json(name: &RefName, hash: &ProfileHash) -> Vec<u8> {
    serde_json::to_vec(&WireActive {
        name: name.as_str().to_owned(),
        hash: hash.to_string(),
    })
    .unwrap_or_default()
}
