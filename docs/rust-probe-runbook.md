# Rust probe runbook

Commands to attach a Rust Profile to a job and measure a cold and a warm Rust build on a box. ADR-0124 (`docs/adr/0124-rust-toolchain-in-the-box.md`) holds the design. Nothing here has run on a live box. Every command below exists in the CLI, and each step cites the code that defines it.

Write `<box>` for the dev box name, `<owner>/<repo>` for a repository you added with `fleet repo add`, and `<user-id>` for your numeric user id. Commands are nushell.

## Known blockers

The defects below are still open.

| Id | Defect | Effect | Evidence |
| --- | --- | --- | --- |
| L4 | The pod has 4 cpu and 8Gi, and the agent unit has `MemoryMax=6G` and `RuntimeMaxSec=4h` (raised from 1 cpu, 2Gi, 2300M and 2h) | Fixed in the server and unit; the static box `deploy/sandbox/box.yaml` still has 1 cpu and 2Gi | `deploy/sandbox/box.yaml`, `deploy/fleet-agent@.service:19`, `deploy/fleet-agent@.service:22` |
| L5 | A job has no per-box flag. The server hands it to a box of the owning user | With several boxes the job may run on another one | `crates/fleet-cli/src/lib.rs:130` |

Fixed on 2026-11-28, not yet run on a live box: L1 (the image bakes mise and writes `tool_cache_uid`, and a box with no `[mise]` table installs on demand), L2 (`--locked` only with a `mise.lock`) and L3 (`docker-data.sh` binds jobs and tools onto the scratch claim). ADR-0124 amendment 2026-11-28. Check on the first live job: `tool preflight failed` is gone, `df -h /var/lib/fleet/tools` shows the claim, and `rust` and `cargo-nextest` install.

Fixed in this branch: `fleet submit --profile` and `fleet profile create --toml` did not exist, the box egress preset lacked two hosts that `check_tool_hosts` requires, and the agent `PATH` named a `bin` directory that the nextest install does not have. The box needs a fleetd and an image built from those commits.

## Prerequisites

1. Confirm the identity. `mise run fleet:whoami` prints user and token kind for both identities. Build `target/debug/fleet` first.
2. Grant `profile:tools` to the submitting user, an admin command (`crates/fleet-cli/src/catalog.rs:38`):

   ```nu
   mise run fleet user cap grant <user-id> profile:tools
   ```

   Saving the Profile, submitting the job and serving the blob to the box each need the grant (`crates/fleet-server/src/profiles.rs:71`, `crates/fleet-server/src/store.rs:599`). Without it the save fails with `profile tools need the profile:tools capability`.
3. Read the box facts for the installed image and tools (`crates/fleet-cli/src/box_cmd.rs:141`). It needs a per-user API token:

   ```nu
   mise run fleet box facts <box>
   ```

4. Check free space on the box root filesystem before a cold build, on the scratch claim. `fleet exec` opens an interactive shell in your box. Open it and run `df -h /var/lib/fleet/jobs` inside, or run it once with `fleet exec --box <box> -c 'df -h /var/lib/fleet/jobs'` (ADR-0096):

   ```nu
   mise run fleet exec --box <box>
   ```

## 1. Create and attach the Profile

Tools are accepted only from TOML input (`crates/fleet-cli/src/lib.rs:390`). Leave out `allow`: any `allow` rule replaces the default allow list and drops bare `Bash`, which the probe needs (ADR-0124, Permissions).

```nu
r#'
max_turns = 40

[[tools]]
name = "rust"
version = "1.99.0"

[[tools]]
name = "cargo-nextest"
version = "0.9.150"
'# | save --force rust-probe.toml
```

Create the Profile (`crates/fleet-cli/src/lib.rs:1731`, `crates/fleet-cli/src/profile.rs`):

```nu
mise run fleet profile create rust-probe --file rust-probe.toml --toml
mise run fleet profile show rust-probe
```

Attach it to one job with `--profile` on submit (`crates/fleet-cli/src/lib.rs:166`). The registry rule is in `crates/fleet-core/src/tools.rs`: exact versions only, and `rust` and `cargo-nextest` are both registry names.

Pass: `profile create` prints a name, version and hash, and `profile show` lists both tools. Fail: `profile tools need the profile:tools capability` means the grant is missing. A parse error means the file is not valid TOML or holds an unknown key.

## 2. Rust probe job

The job runs Bash only. The prompt carries the whole probe. The `time` keyword is a bash builtin and prints wall time.

```nu
let prompt = r#'Run these commands in order with Bash and print each output. Do not edit files with any other tool.
rustc --version
cargo --version
cargo nextest --version
cd "$(mktemp -d)" && cargo new --vcs none probe && cd probe && time cargo build
Print the line "PROBE DONE" last.'#
mise run fleet submit --repo <owner>/<repo> --base main --no-pr --profile rust-probe $prompt
```

`submit` prints the job id (`crates/fleet-cli/src/lib.rs:2108`). Follow it and read the result:

```nu
mise run fleet watch <job-id>
mise run fleet logs <job-id>
mise run fleet status <job-id> --tools
mise run fleet timing <job-id> --commands
```

`watch` exits 0 only on success (`crates/fleet-cli/src/lib.rs:189`). `status` names the claiming box, which is how to confirm L5 (`crates/fleet-cli/src/lib.rs:180`). `timing --commands` lists each shell command with its duration (`crates/fleet-cli/src/lib.rs:236`).

fleetd sets `CARGO_HOME` and `CARGO_TARGET_DIR` under the job home and raises the Bash timeouts to 30 and 60 minutes for a Rust job (`crates/fleetd/src/tools.rs:983`, `crates/fleetd/src/tools.rs:994`).

## 3. test-speed job

Pick a small Rust repository with a passing nextest suite. The job runs the suite cold, then again warm in the same job, and prints both times. A warm run reuses `CARGO_TARGET_DIR` inside the job. Nothing persists between jobs in slice 1, so the warm number measures only an incremental rerun.

```nu
let prompt = r#'In the repository root run these with Bash, one after the other, and print the output of each.
time cargo nextest run
time cargo nextest run
Print the line "SPEED DONE" last.'#
mise run fleet submit --repo <owner>/<small-rust-repo> --base main --no-pr --profile rust-probe $prompt
mise run fleet watch <job-id>
mise run fleet timing <job-id> --commands
```

## 4. What a pass looks like and how each step fails

| Step | Pass | Failure and meaning |
| --- | --- | --- |
| Grant | `fleet user cap list <user-id>` shows `profile:tools` | `profile tools need the profile:tools capability` on save or submit |
| Profile | `profile show rust-probe` lists `rust` and `cargo-nextest` | A malformed TOML error, or an unknown tool name |
| Submit | A job id prints | A refusal naming the profile means it does not exist or is not visible to you |
| Tool preflight | The job reaches `running` with no `tool preflight failed` | `tool preflight failed` (`crates/fleetd/src/runner/preflight.rs:32`): a failed install (read the unit log) or an egress host missing from the box ceiling (`crates/fleetd/src/tools.rs:407`) |
| Stamp | The agent starts | The box refuses tools with no server stamp (`crates/fleetd/src/floor.rs:81`): the job owner lacks `profile:tools` |
| Versions | The transcript prints `rustc 1.99.0`, `cargo 1.99.0` and `cargo-nextest 0.9.150` | `command not found` for `cargo nextest` means the `PATH` lacks the nextest entry directory (the fixed defect) |
| Cold build | `Finished` and a `real` time | A killed command with exit 137 means the memory cap (L4). A timeout after 30 minutes means the Bash default. A `No space left on device` means the scratch claim is full |
| test-speed | Two `Finished` summaries and two `real` times, the second lower | `CONNECT tunnel failed, response 403` on a crates host means the box runs a fleetd without ADR-0124's agent egress amendment (2026-11-29), or its `egress_allow` lacks `crates.io`, `index.crates.io` or `static.crates.io`. No `fleet env` command fixes it: an Environment's egress hosts reach only the Setup unit. Equal times mean the warm run rebuilt, so check that `CARGO_TARGET_DIR` is unchanged between the commands |
| Job end | `fleet status` shows `done` | `fleet timing` exits 3 when the job has no timing report |

## Unverified

- The pins `rust 1.99.0` and `cargo-nextest 0.9.150` resolve in mise. They are the pins in the repo `mise.toml`.
- The real toolchain directory name under `rustup/toolchains`.
- The nextest archive layout, read from mise source only.
- That the agent finds `cargo` on `PATH` after the install, which needs a live run.
- Which box a job lands on when the user owns several (L5).
