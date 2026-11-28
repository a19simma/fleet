# Report: box tool preflight, install on demand

Status: code, tests and docs done. Nothing run on a live box.

## L1 / L2 / L3 on main 3ff2edd8

| Id | Holds on main? | Evidence | Fix |
| --- | --- | --- | --- |
| L1 | Yes. No `[mise]` table, no `tool_cache_uid`, no mise binary in the image. `tool_cache_owner` returned `None` without `[mise]`, so no preflight object existed: `NotConfigured`, the live error | `crates/fleetd/src/config.rs:343`, `crates/fleetd/src/runner/preflight.rs:32`, `deploy/sandbox/image/Dockerfile` | Image bakes mise 2026.11.14 (sha256 checked at build) at `/usr/local/libexec/fleet/mise` and writes `tool_cache_uid = $(id -u fleet-job)`. `tool_cache_uid` alone enables the preflight and installer. No `[mise]` table: binary checked by owner, mode, directory and size (`verify_mise_unpinned`). A present table keeps the full sha256 and minisign check |
| L2 | Yes. `TOOL_INSTALL_ARGS = ["install", "--locked"]` always, fleetd writes no lockfile | `crates/fleetd/src/agent_exec.rs` | `--locked` only when `run/<id>/mise.lock` exists, else `mise install` |
| L3 | No, already fixed on main. `docker-data.sh` bind-mounts `jobs` and `tools` from the scratch claim. ADR-0124 and the runbook were stale | `deploy/sandbox/image/docker-data.sh` | Docs corrected. Unverified: the claim holds a cold rust install plus a cold fleet build |

Proven by reading code and by tests, not live. The live box is verified by the coordinator after release.

## Design (user steer 2026-11-28)
Drop the box-side pin requirement; install what the Profile names. Kept: registry names with exact versions, egress ceiling check (`tools.rs` `check_tool_hosts`), server stamp, `profile:tools`. Entry in `docs/decisions.md` (By: user steer, applied by agent); ADR-0124 amendment 2026-11-28; ADR README row; `deploy/README.md` section; runbook blockers L1-L3 removed, L4/L5 kept.

## Tests
- `tests/it/tools.rs`: `verify_mise_unpinned` accepts, wrong owner, writable mode.
- `tests/spawn/tool_install_exec.rs`: unlocked install args with no lockfile, `--locked` with one, no-pins path refuses wrong owner and runs nothing, subcommand message with no binary.
- `config.rs`, `jobs.rs`: `tool_cache_uid` alone enables the preflight with an installer under systemd.
- `deploy/tests/test_sandbox_image.py`: mise baked with sha256 pins, `tool_cache_uid` written, no `[mise]` in the image, path matches `MISE_BINARY`; sha256sum count 5. Passes.
- `cargo fmt` and `cargo clippy -p fleetd --all-targets -- -D warnings` clean.

## Decided
- Removed `ToolInstallError::MissingPins` (no pins is now valid).
- mise 2026.11.14, the version the ADR researched; sha256 taken from the release `SHASUMS256.txt`.
- Rust and nextest versions in a Profile are installed as asked; the baked toolchain stays the default for no-tool jobs.

## Unverified
- A live `mise install` of `rust` and `cargo-nextest` in the install unit, hosts beyond the egress set, mise asset layout.
- Disk fit of a cold install plus build on the 15 GiB claim.
- The private-pattern scan prints one pre-existing hit (`box-7` in `crates/fleet-proto/tests/it/envelope_convert.rs:9`), not from this change.
- Full verify (Postgres tests, `mise run css:check`, doc tests) not run in the box.

## Test run
`cargo nextest run -p fleetd`: 2549 passed, 9 failed. Four failures were in `tool_installer` and came from this change (the installer gate needed `tool_cache_uid` or `[mise]`); fixed and rerun green (82/82 in the `tools` and `tool_installer` filter). The five left are environmental on this agent host, not from this change: two need `DATABASE_URL`, three spawn `kill`/`setsid` and fail with `NotFound` (`bg_command` x2, `a_setsid_descendant...`). Not rerun on main to confirm they fail there too.

## Review fixes (second commit)
1. `deploy/tests/__pycache__/*.pyc` removed from git, `__pycache__/` ignored.
2. `mise.lock` check uses `symlink_metadata` and a regular file (test: a symlinked lockfile stays unlocked).
3. Install child runs after `env_clear()` with `install_env`: keeps `HOME`, `MISE_SAFE`, `MISE_DATA_DIR`, `MISE_CACHE_DIR`, `MISE_STATE_DIR`, `MISE_RUSTUP_HOME`, `MISE_CARGO_HOME`, `MISE_CONFIG_FILE` from the unit env (the set the install unit defines); sets `PATH` to the system tail, `MISE_GLOBAL_CONFIG_FILE` and `MISE_SYSTEM_CONFIG_FILE` to `/dev/null`, `MISE_CEILING_PATHS` to the job dir, `MISE_TRUSTED_CONFIG_PATHS` to the job `mise.toml`; proxy vars as before. Tests: pure env test and a spawned child that sees no inherited `CARGO_HOME`. Unverified: mise on a live box with this reduced env.
4. The absent-binary test now calls `exec_tool_install` with a missing path argument; the subcommand test that read the host path is gone.
5. `verify_mise_unpinned` requires the owner exec bit (`ToolsError::NotExecutable`, tested).
6. Stale docs fixed: `jobs.rs`, `systemd.rs`, `runner/preflight.rs`, `tools.rs`, `config.rs`, `deploy/README.md` (tool_cache_uid alone enables the preflight; dropped the stale `--locked` unverified claim).
Deferred, logged in `docs/decisions.md` (By: agent): SEC-001 no run-time hash of mise, SEC-002 unlocked installs with no checksums; both close before beta or real user data.
Tests: 227 fleetd tests in the tool, config and preflight filters pass; clippy clean; sandbox image Python tests pass. Full fleetd suite not rerun.
