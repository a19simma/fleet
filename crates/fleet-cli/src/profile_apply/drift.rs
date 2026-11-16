//! Drift: a Target that differs from its Applied manifest (ADR-0075).
//!
//! An owned file whose bytes hash differently, a missing owned file, an extra file inside an
//! owned skill directory, or an owned settings key whose live value differs is Drift. Keys and
//! `permissions` entries the manifest does not own never count, so Claude Code adding an
//! `allow` entry on approval is not Drift.

use std::collections::BTreeSet;

use fleet_core::Profile;
use fleet_core::profile::projection::TargetSnapshot;
use serde_json::Value;

use super::record::Manifest;
use super::{SETTINGS_FILE, sha256_hex};

/// The Target-relative paths at which `snapshot` differs from what `manifest` recorded for the
/// applied `profile`, sorted. Settings Drift is reported as `settings.json`.
pub(super) fn drifted_paths(
    manifest: &Manifest,
    profile: &Profile,
    snapshot: &TargetSnapshot,
) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for (path, sha) in &manifest.files {
        let changed = snapshot
            .files
            .get(path)
            .is_none_or(|bytes| sha256_hex(bytes) != *sha);
        if changed {
            paths.insert(path.clone());
        }
    }
    for path in snapshot.files.keys() {
        let added = !manifest.files.contains_key(path)
            && manifest.owned.skill_dirs.iter().any(|dir| {
                path.strip_prefix(dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            });
        if added {
            paths.insert(path.clone());
        }
    }
    if settings_drifted(manifest, profile, snapshot) {
        paths.insert(SETTINGS_FILE.to_owned());
    }
    paths.into_iter().collect()
}

fn settings_drifted(manifest: &Manifest, profile: &Profile, snapshot: &TargetSnapshot) -> bool {
    let owned = &manifest.owned;
    let live = snapshot.settings.as_ref();
    let key = |name: &str| live.and_then(|v| v.get(name));
    if owned.model {
        let want = profile
            .model
            .clone()
            .or_else(|| profile.settings.as_ref().and_then(|s| s.model.clone()))
            .map(Value::String);
        if key("model") != want.as_ref() {
            return true;
        }
    }
    if owned.attribution {
        let want = profile
            .settings
            .as_ref()
            .and_then(|s| s.attribution.as_ref())
            .and_then(|a| serde_json::to_value(a).ok());
        if key("attribution") != want.as_ref() {
            return true;
        }
    }
    let missing = |list: &str, rules: &[String]| {
        let present = key("permissions")
            .and_then(|p| p.get(list))
            .and_then(Value::as_array);
        rules.iter().any(|rule| {
            !present.is_some_and(|values| values.iter().any(|v| v.as_str() == Some(rule)))
        })
    };
    missing("allow", &owned.allow) || missing("deny", &owned.deny)
}
