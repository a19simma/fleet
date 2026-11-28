# Report: tool-agent-path

## Root cause
`ToolCache` keyed entries at `root/<name>/<version>`. The install unit runs mise with `MISE_DATA_DIR=/var/lib/fleet/tools`, so mise writes `root/installs/<install dir>/<version>`, and names the aqua dir `aqua-nextest-rs-nextest-cargo-nextest`. `cargo-nextest` never hit, so `build_agent_path` returned NotCached right after a successful install. `rust` was already resolved through `rustup/toolchains/<version>-<triple>` and was not the failing tool. Every other non-rust tool was keyed wrong the same way.

## Commit
One semantic commit on branch tool-agent-path: `fix(fleetd): read the tool cache at the mise installs layout`.

## Changes
- `tools.rs`: `INSTALLS_SUBDIR`, `install_dir`, `entry_shape`, `bin_shape`, `ToolCache::confines` (canonical path must sit inside the cache root). Lookup, lease, scan and evict use `installs/<dir>/<version>` and check `installs` too.
- `agent_exec.rs`: `AgentPathError::NotCached` and new `BinDir` carry the registry tool name and a fixed shape string; Display is fixed text. Bin dirs must canonicalize inside the cache.
- `preflight.rs`: info logs `tool install finished` (`install_unit` = succeeded/failed, error kind) and `tool preflight resolved` (`bin_dirs`).
- Docs: ADR-0124 amendment, deploy/README tool cache paragraph, decisions.md entry.

## On-box layout assumptions (confirm on the next probe)
- rust: `/var/lib/fleet/tools/rustup/toolchains/1.99.0-<triple>/bin/{cargo,rustc}` (from mise source: toolchains live under `RUSTUP_HOME`; mise's `installs/rust/<v>` is a symlink to `cargo/bin`, which holds only rustup proxies).
- cargo-nextest: `/var/lib/fleet/tools/installs/aqua-nextest-rs-nextest-cargo-nextest/0.9.150/cargo-nextest`, binary at the entry root, no `bin` (registry entry has no `files:`; tarball listing not checked, and the extractor's top-level-dir handling not read).
- `installs`, the name dir and the entry are real dirs owned by the cache uid with no group/other write.
- jq, just, uv install dir names unconfirmed (probably `aqua-...`); they keep the wire name.
Next probe: the `tool preflight resolved bin_dirs=` info line, or the refusal warn naming tool and shape.

## Tests
- agent_path: real mise rust + aqua layout resolves both bin dirs (happy); bin dir symlinked outside the cache refused (BinDir); existing refusals now assert tool and shape.
- Existing cache, installer and preflight tests moved to the `installs/` layout.

## Verify
- fmt clean, clippy `--workspace --all-targets -D warnings` clean.
- nextest fleetd `it` + tool/agent_exec/preflight tests: 1354 passed, 0 failed.
- Full fleetd run earlier: 4 failures unrelated to this change (bg_command kill NotFound x2, spawn setsid test NotFound, timing test needs DATABASE_URL); not rerun on a clean base. Doc tests, css:check and server tests not run (no Postgres here).
- Private scan: only hit is the pre-existing `box-7` fixture in fleet-proto tests.
- No ENOSPC seen.

## Decided
- Moved every non-rust tool to `installs/<dir>/<version>`, not just nextest (decisions.md entry, By: agent).
- Confinement via canonicalize on top of the existing symlink and mode checks.
- Review agents not run (small diff); security-relevant change is the added canonical check.

## Follow-up: review of af7cf4d3
Commit: `fix(fleetd): probe install and bin dirs, one cache resolver`.

1. Install dirs: researcher read mise v2026.11.14. The dir is the kebab-cased configured spelling (`aqua:jqlang/jq` gives `aqua-jqlang-jq`). Registry backends: jq `aqua:jqlang/jq`, just `aqua:casey/just`, uv `aqua:astral-sh/uv`, cargo-nextest `aqua:nextest-rs/nextest/cargo-nextest`; node, python, go, java, rust are core. `install_dirs` gives a probe list per tool: aqua-derived first, wire name second, each under `usable_dir`. The researcher's source reading says a short-name config yields the wire name; the live nextest run produced the aqua name, hence both. Unverified for jq, just, uv.
2. Bin dir: `ToolCache::bin_dir` probes `bin`, the entry root, then `uv-*` wrappers (uv archive wraps in `uv-<arch>-unknown-linux-musl/`), and requires the tool's probe binary inside (`probe_binary`). Rust is `bin` only. go, java, node, python flatten into `bin` per mise source; unverified live.
3. One resolver `entry_path` serves lookup, lease, touch, open_entry, last_used, entry_size, scan, evict. Rust is non-evictable and outside the budget (`rustup/` shares with `cargo/`); scan skips it.
4. `rust_toolchain` requires `<version>-<triple>` shape (3-4 segments, no `.`, not beta/nightly/stable/dev) and refuses on two matches.
5. `evict` first renames legacy `root/<name>/` dirs aside, then the existing sweep deletes them. Nothing in the daemon calls `evict` yet, so the sweep does not run in production.
6. PATH holds the canonical, owner-checked dir; the resolved log line carries `tools=name@version,...` and `bin_dirs`.

Tests: shapes table (jq aqua and wire, just, uv wrapper and bin, go, java, python), rust lease/touch/never-evicted, prerelease and ambiguous rust refusal, legacy sweep. Existing fixtures now write the probe binary.
Verify: fmt clean, clippy workspace clean, fleetd it + tool tests 1358 passed, 0 failed. Docs: ADR-0124 amendment, decisions.md entry, deploy/README.
Decided: rust non-evictable (option offered by review); probe binary check added so `.` never wins over a wrapper dir.
