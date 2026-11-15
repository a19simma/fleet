# fleet-core

- **One hostile-text set.** `text::HOSTILE_RANGES` and `is_hostile` are the only list of characters to strip or refuse. Do not add a hand-cut table in another crate. A caller that needs blank or confusable characters (variation selectors, fillers) keeps a documented extra list on top, as `fleetd` `fetch.rs` does. Reject paths use `is_hostile_allowing_joiners`. See ADR-0063.
- **Local-write paths.** `profile::local_path` is the one guard for paths and skill names written to disk. It calls `Profile::validate` for the base and credential rules, because `check_path` and `CREDENTIAL_MARKERS` are private to `validate.rs`. Case folding is lowercase, uppercase, lowercase: one round misses U+1E9E (capital sharp S).
- **Unicode version.** The set is Unicode 16.0.0, tied to the `unicode-general-category` crate. The comparison test in `text.rs` fails when the crate moves. ADR-0063 lists the bump steps.
- **A new `CredentialKind` variant needs a `put` row.** Add it to `crates/fleet-cli/tests/parity_credentials.rs`, grep the workspace for `CredentialKind::ALL`, and run every test binary that hits. FGJ-8 went red because only `fleet-core` and `fleet-server` tests ran.
