# Report: tool-rust-layout

## Root cause (inferred, not confirmed live)
mise 2026.11.14 `core/rust.rs` runs `rustup toolchain install <version>` with `RUSTUP_HOME`/`CARGO_HOME` from `MISE_RUSTUP_HOME`/`MISE_CARGO_HOME` (the unit sets both under `/var/lib/fleet/tools`, and `install_env` keeps them, plus `HOME`, `MISE_DATA_DIR`). The toolchain dir is `rustup/toolchains/1.99.0-<host triple>`, a real directory (rustup behaviour, unverified: rustup docs fetch failed). `installs/rust/<v>` is a symlink to `$CARGO_HOME/bin` (rustup proxies). So the path the resolver reads is right.

The mismatch is the mode. `fleet-tool-install@.service` has `UMask=0007`, so rustup and mise create `rustup`, `toolchains` and the toolchain dir as 0770. `ToolCache::usable_dir` refuses any dir with group or other write (`mode & 0o022`). Every existing test chmods 0755 by hand, so this was never exercised. Rust is first in the Profile, so it is the one named; cargo-nextest (also created under umask 0007) very likely fails the same check, so the fix covers both.

## Commit
`git rev-parse HEAD` in the worktree: see final message (one commit: `fix(fleetd): seal the tool cache after install and log its layout on refusal`).

## Changes
- `deploy/fleet-tool-install@.service`: `UMask=0027` (dirs 0750, group still reads).
- `tools.rs`: `seal_cache(root)` clears g/o write bits under the cache root, skipping symlinks and top-level `cache`/`state`; `tool-install-exec` (`run_tool_install`) calls it after a zero exit, which also repairs dirs an earlier run left 0770.
- `tools.rs`: `ToolCache::layout_listing()`; `runner/preflight.rs` logs it as warn `tool cache layout` on `NotCached`/`BinDir` refusals. Format: `<relpath> <kind><octal mode> u<uid>`, breadth first sorted, depth 3, 64 entries, names sanitised to `[A-Za-z0-9._+-]` and 48 chars, `cache`/`state` listed not entered, no symlink target, no contents.
- ADR-0124 amendment, decisions.md entry.
- Resolver and `install_env` unchanged: they already match the mise layout; confinement checks unchanged.

## On-box layout assumptions (confirm on the next probe)
- `/var/lib/fleet/tools/rustup/toolchains/1.99.0-x86_64-unknown-linux-gnu/bin/{cargo,rustc}`, real dirs, owner fleet-job uid, mode 0750 after seal.
- `/var/lib/fleet/tools/installs/rust/1.99.0` symlink to `/var/lib/fleet/tools/cargo/bin` (unused).
- `/var/lib/fleet/tools/installs/aqua-nextest-rs-nextest-cargo-nextest/0.9.150/cargo-nextest`.
- The probe shows `tool preflight resolved`, or on refusal the `tool cache layout` line with real names, modes and uids. If rust still misses with 0750 dirs, read that line: owner uid vs `tool_cache_uid` is the next suspect.

## Tests
New in `crates/fleetd/tests/it/tools.rs`: bounded/sanitised/no-symlink-follow listing, entry cap, toolchain symlink outside the cache is a miss (refusal), a 0770 mise-style rust layout misses then resolves after `seal_cache` (idempotent). Spawn test updated for `UMask=0027`.

## Verify
- fmt clean; `cargo clippy --workspace --all-targets -D warnings` clean.
- `cargo nextest run -p fleetd`: 2576 passed, 5 failed, all pre-existing and unrelated: bg_command kill NotFound x2, spawn setsid NotFound, two tests needing DATABASE_URL.
- Doc tests, css:check, server tests not run (no Postgres here). No ENOSPC.
- Private scan: only hit is the pre-existing fixture in fleet-proto tests.
- Review agents not run; the security-relevant change is the chmod-only seal (never widens modes, skips symlinks).

## Decided
- UMask=0027 plus seal, not relaxing the cache check (decisions.md, By: agent).
- Listing includes mode and uid beyond "names only", since mode is the suspected cause.
- Seal skips symlinks via `symlink_metadata`; `set_permissions` still follows, accepted because only the install unit writes the cache.
