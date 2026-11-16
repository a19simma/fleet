//! Baseline: the Local ref captured before the first switch on a Target (ADR-0075, ADR-0076).
//!
//! The Baseline holds exactly the unowned units the first switch adopts or overwrites, and the
//! live `model` and `attribution` settings the switch takes over, so switching to it returns
//! them byte-equal. It is stored under origin `baseline` with the Target id as provenance.

use std::path::Path;

use fleet_core::profile::projection::{self, Plan, Prior, TargetKind, TargetSnapshot};
use serde_json::{Map, Value};

use super::{BASELINE, Pending};
use crate::CliError;
use crate::profile::local::{scan_secrets, target_id};
use crate::profile_store::{AddRef, RefEntry, RefName, Refs, Store};

const ORIGIN: &str = "baseline";
const NAME: &str = "baseline";
const ID_CHARS: usize = 16;

fn colliding(plan: &Plan, snapshot: &TargetSnapshot) -> TargetSnapshot {
    let units: Vec<&str> = plan
        .writes
        .iter()
        .filter(|w| matches!(w.prior, Prior::Identical | Prior::BaselineFirst))
        .map(|w| w.unit.as_str())
        .collect();
    let files = snapshot
        .files
        .iter()
        .filter(|(path, _)| {
            units.iter().any(|unit| {
                path.as_str() == *unit
                    || path
                        .strip_prefix(unit)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        })
        .map(|(path, bytes)| (path.clone(), bytes.clone()))
        .collect();
    let mut kept = Map::new();
    if let Some(Value::Object(live)) = &snapshot.settings {
        let taken = [
            ("model", plan.owned.model),
            ("attribution", plan.owned.attribution),
        ];
        for (key, owned) in taken {
            if let (true, Some(value)) = (owned, live.get(key)) {
                kept.insert(key.to_owned(), value.clone());
            }
        }
    }
    TargetSnapshot {
        files,
        settings: (!kept.is_empty()).then_some(Value::Object(kept)),
    }
}

fn name_for(refs: &Refs, id: &str) -> Result<RefName, CliError> {
    let short = id.get(..ID_CHARS).ok_or(CliError::Conflict(BASELINE))?;
    for raw in [NAME.to_owned(), format!("{NAME}-{short}")] {
        let name = RefName::new(&raw).map_err(|_| CliError::Conflict(BASELINE))?;
        let free = refs
            .get(&name)
            .is_none_or(|e| e.origin == ORIGIN && e.provenance == id);
        if free {
            return Ok(name);
        }
    }
    Err(CliError::Conflict(BASELINE))
}

/// Whether a Baseline the store already answers with `outcome` is journaled as a new ref.
///
/// An identical earlier Baseline is kept and the switch proceeds without a new ref.
fn admit(outcome: AddRef) -> Result<bool, CliError> {
    match outcome {
        AddRef::New => Ok(true),
        AddRef::Same => Ok(false),
        AddRef::NameTaken => Err(CliError::Conflict(BASELINE)),
    }
}

/// Captures the Baseline of `target` before its first switch, as a ref for the journal.
///
/// Returns `None` when the store already holds an identical Baseline for the Target. The
/// switch writes the returned ref at its commit point.
///
/// # Errors
///
/// Returns [`CliError::Conflict`] with [`BASELINE`] when a colliding unit cannot be held
/// without loss, no Baseline name is free or the free name holds an earlier Baseline of other
/// content, [`CliError::Content`] when a captured text looks like a secret, and a store error
/// otherwise.
pub(super) fn capture(
    store: &Store,
    target: &Path,
    plan: &Plan,
    snapshot: &TargetSnapshot,
) -> Result<Option<Pending>, CliError> {
    let captured = projection::capture(TargetKind::User, &colliding(plan, snapshot))
        .map_err(|_| CliError::Conflict(BASELINE))?;
    if !captured.dropped.is_empty() {
        return Err(CliError::Conflict(BASELINE));
    }
    scan_secrets(&captured.profile)?;
    let id = target_id(target);
    let refs = store.read_refs().map_err(CliError::from)?;
    let name = name_for(&refs, &id)?;
    let entry = RefEntry {
        hash: captured.profile.hash(),
        origin: ORIGIN.to_owned(),
        provenance: id,
    };
    let outcome = match refs.get(&name) {
        None => AddRef::New,
        Some(existing) if *existing == entry => AddRef::Same,
        Some(_) => AddRef::NameTaken,
    };
    Ok(admit(outcome)?.then_some(Pending {
        name,
        entry,
        profile: captured.profile,
        taken: BASELINE,
    }))
}
