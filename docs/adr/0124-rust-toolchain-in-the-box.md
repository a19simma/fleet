# Rust toolchain in the box

Status: Proposed 2026-11-24. Agent egress for cargo added 2026-11-29 (amendment below), not run on a live box. Install on demand without a pin table built 2026-11-28, not run on a live box (amendment below). Install egress caps raised and refusal logging added 2026-11-28 (amendment below), not run on a live box. Install unit umask and cache seal added 2026-11-28, not run on a live box. Slice 1 built and wired, not run on a live box. Baked toolchain route (amendment 2026-11-26) written, image not built. Slices 2 and 3 designed, not built. Amends 0048 (registry gains `rust` and `cargo-nextest`), 0113 (base image gains build packages) and 0049 (egress hosts for the Rust toolchain). Builds on 0091, 0111 and 0119.

Fleet cannot develop fleet from a box. A hosted box has no cargo, no nextest, no linker and 2 cores. The maintainer chose to add the toolchain first and to cache it per user, with `target/` cached per user and per repo.

## Decision

### Slice 1 (built)

- **Base image.** `deploy/sandbox/image/base.Dockerfile` adds `gcc`, `libc6-dev`, `pkg-config` and `mold`. Only operating system pieces go in the image. Inferred, not part of the design: the Ubuntu 24.04 `universe` component carries `mold`. A new base digest needs the `image-base.yml` build and `pin-base-image.sh` before the box image carries the packages.
- **Registry.** `fleet-core` `ToolName` gains `rust` and `cargo-nextest`. Both take exact pins only, through the existing `Version` rule. Profile input, hashing and the server stamp (`profile:tools`) are unchanged, so no new capability gate exists.
- **Install.** fleetd writes `rust = { version = "<pin>", profile = "minimal" }` and `cargo-nextest = "<pin>"` into the per-job `mise.toml`. A repo `mise.toml` stays unread. The install unit sets `MISE_RUSTUP_HOME=/var/lib/fleet/tools/rustup` and `MISE_CARGO_HOME=/var/lib/fleet/tools/cargo`. The agent unit already mounts `/var/lib/fleet/tools` read-only.
- **Toolchain lookup.** mise makes `installs/rust/<version>` a symlink to the rustup proxy directory and keeps the toolchain under `RUSTUP_HOME`. The cache refuses symlinked entries. `ToolCache::lookup` therefore resolves `rust` to the real directory `rustup/toolchains/<version>-<triple>` and applies the same owner, real-directory and no-group-or-other-write checks. The agent `PATH` then names that directory's `bin`, which holds `cargo` and `rustc` directly. No rustup proxy and no `RUSTUP_HOME` reach the agent.
- **Agent environment.** For a job whose Profile carries `rust`, fleetd sets `CARGO_HOME` and `CARGO_TARGET_DIR` under the job home (`cargo-home`, `cargo-target`), plus `BASH_DEFAULT_TIMEOUT_MS` (30 min) and `BASH_MAX_TIMEOUT_MS` (60 min). A cold build exceeds the Claude Code defaults of 2 and 10 minutes. The names and units are from the Claude Code environment variable reference. `PATH` is built by fleetd as before; the Profile and the repo set none of these.
- **Egress.** `tool_hosts` adds `static.rust-lang.org`, `sh.rustup.rs`, `crates.io`, `index.crates.io` and `static.crates.io` for `rust`. `cargo-nextest` needs the GitHub hosts already in the set. The Box allowlist must list them exactly; `deploy/box/config.toml` gains the two Rust hosts and already listed the crates hosts. The same hosts serve the install; the agent's own cargo builds reach only the three crates hosts, by the amendment 2026-11-29. The preset also gains `release-assets.githubusercontent.com` and `mise-versions.jdx.dev`, which `check_tool_hosts` requires for `cargo-nextest`; a test pins the preset against both tools.
- **Permissions.** The default allow list already holds bare `Bash`, which covers `cargo`, `cargo nextest` and `mold`, so a Profile that carries the tools needs no `allow` entry. Any Profile `allow` rule replaces that default and drops bare `Bash`, so a Profile that sets `allow` must list `Bash(cargo *)`, `Bash(cargo nextest *)` and `Bash(mold *)` itself. No Floor deny entry covers them, so `floor::apply` keeps them, and `git push`, `gh` and `curl` stay denied.
- **Scratch.** The scratch claim cap and default move from 8 GiB to 15 GiB: `MAX_SCRATCH_MIB`, the `scratch_size` default, the claim admission policy and the ResourceQuota (11 claims, 165 GiB). The Proxmox disk is already grown. `deploy/sandbox/image/docker-data.sh` mounts the scratch claim at `/var/lib/docker` and bind-mounts `jobs` and `tools` from it at `/var/lib/fleet/jobs` and `/var/lib/fleet/tools`, so the job home and `cargo-target` use the 15 GiB claim.

### Slice 2 (designed, not built)

- Split the tool cache from per-job state: a persistent per-user cache mount holds `CARGO_HOME` registry and git data, so a second job does not download crates again.
- A layered registry seed: an operator seed under the read-only cache, copied by `warm_job_caches` (BOX-7, built and not wired) into the writable per-user copy.
- Select the toolchain from `rust-toolchain.toml`. Inferred, not part of the design: the file names a channel, and the registry accepts only exact pins, so the file picks among installed pins and never installs one.

### Slice 3 (designed, not built)

- `CARGO_TARGET_DIR` keyed per user and per repo on persistent scratch, so an incremental build survives between jobs. A key never crosses users.
- A warm-up job that builds a repo's dependencies once.

### Deferred

- Mirror the registry's downloads on the self-hosted Forgejo. The user deferred it. Facts from research: mise has no custom registry URL, because the registry is baked into the binary. Overrides that work: the `forgejo:` backend with `api_url`, the `http:` backend with a checksum, `url_replacements` (rewrites URLs and creates no mirror), `node.mirror_url`, `go.download_mirror` and `RUSTUP_DIST_SERVER`. Attestations are skipped on a custom `api_url`, so integrity then rests on `mise.lock` and checksum pins. Unverified: Forgejo as an `aqua.registries` source, and whether fleetd's installer runs mise at all.
- Slice 1 keeps exact pins. fleetd writes no `mise.lock` and no checksum, and the registry type has no checksum field, so slice 1 records none. Inferred, not part of the design: the mirror work adds a checksum field to the pin and has fleetd write a lockfile.

## Amendment 2026-11-26: bake route

The maintainer's coordinator chose to bake the toolchain into the box image and to defer the mise route (the `[mise]` table, `tool_cache_uid`, the minisign key and the lockfile fix in the install unit). Baking needs one Dockerfile block and one fleetd change. The mise route needs two medium items before any job runs. Cost: a toolchain bump needs an image rebuild and a box recreate.

- **Image.** `deploy/sandbox/image/Dockerfile` installs Rust 1.99.0 (the workspace `rust-version`, a test pins the two together) with `rustup-init` 1.29.3, minimal profile plus `clippy` and `rustfmt`, into `/opt/rust`. `rustup-init` and the `cargo-nextest` 0.9.152 tarball are checked against sha256 pins for amd64 and arm64. The pins were taken from the vendor downloads: the rustup values match the published `.sha256` files, the nextest arm64 value matches the GitHub release digest, and the nextest amd64 value was computed from the downloaded asset. `/opt/rust` is root-owned and world-readable, so `fleet-job` reads it through the read-only root filesystem. `/opt/rust/toolchain` links to the toolchain directory, and `cargo`, `rustc`, `rustdoc`, `rustfmt`, `cargo-fmt`, `cargo-clippy` and `clippy-driver` link into `/usr/local/bin`, so no rustup proxy and no `RUSTUP_HOME` reach the agent. `cargo-nextest` sits in `/usr/local/bin`.
- **Writable state.** The agent's `CARGO_HOME` (registry cache) and `CARGO_TARGET_DIR` stay under the per-job home in `/var/lib/fleet/jobs`, from `rust_env`. They use the scratch claim once the slice 2 lane 1 bind mount lands.
- **Trigger.** fleetd sets `RunConfig::baked_rust` at startup when `/opt/rust/toolchain` is a directory. A job with no tools then gets `rust_env` (`CARGO_HOME`, `CARGO_TARGET_DIR`, the 30 and 60 minute Bash timeouts). The tool preflight stays skipped for a job with no tools. A job whose Profile carries `rust` follows the old path. Chosen over a config key because the image is the only thing that bakes the toolchain.
- **Egress.** `deploy/box/config.toml` is appended to the managed config at build time and lists `index.crates.io`, `static.crates.io` and `crates.io`. An empty `egress_allow` is deny-all except the model API host (`connect_proxy.rs`, `Config::egress_allow` default `Vec::new()`), so the list is required and already present. The repo clone and the branch push run in fleetd, not through the agent proxy, so the git host needs no entry. Unverified: that fleetd's clone path does not use the agent proxy on a live box.
- **Status.** Built, not built on a live image: the sandbox host has no private registry access.

## Amendment 2026-11-28: install on demand, no pin table

The maintainer steered the box to install the tools a Profile names instead of requiring pre-configured pins. This weakens the pre-approved pins of ADR-0048 and is allowed by the closed pre-alpha stage. Entry: `docs/decisions.md`, 2026-11-28.

- **Preflight.** `tool_cache_uid` alone turns the tool preflight on. A `[mise]` table is optional. A box with `[mise]` and no `tool_cache_uid` is still refused.
- **Binary.** The image bakes mise 2026.11.14 at `/usr/local/libexec/fleet/mise`, root-owned, with the per-arch sha256 checked at build, and writes `tool_cache_uid` from `id -u fleet-job`. With no `[mise]` table, `tool-install-exec` checks the binary by owner, mode, directory and size (`verify_mise_unpinned`), not by sha256 or signature. With a table, `verify_mise` runs as before.
- **Kept.** Registry names with exact versions, the egress ceiling check, the server stamp and the `profile:tools` capability.
- **Lockfile (L2).** The install passes `--locked` only when `run/<id>/mise.lock` exists. fleetd writes none, so `cargo-nextest` installs unlocked. Slice 2 lane 3 is done by this change.
- **Disk (L3).** `docker-data.sh` already bind-mounts the scratch claim at `/var/lib/fleet/jobs` and `/var/lib/fleet/tools`, so a cold toolchain install and `target/` use the 15 GiB claim. Slice 2 lane 1 is done in the script. Unverified: the claim holds a cold `rust` install (a minimal toolchain is a few hundred MiB; Inferred, not part of the design) plus a cold fleet build.
- **Still baked.** The baked toolchain stays the default for a job with no tools. A Profile with `rust` installs its own copy through mise.
- Unverified: a live `mise install` of `rust` and `cargo-nextest` in the install unit, including whether mise needs a host beyond the egress set.

## Amendment 2026-11-28: install egress caps and refusal log

The first live install failed with `tunnel error: unexpected end of file` on `api.github.com` and a failed `rust-std` download, each in under 1 ms. The proxy answers every refusal, host list or otherwise, with a complete `403` line (`FORBIDDEN`), which a client reports as an unsuccessful tunnel. A bare end of file therefore comes from a layer before the proxy answers. The host list is cleared: `install_tools` runs `check_tool_hosts` before the unit starts, and `tool_hosts` and `deploy/box/config.toml` both hold every host in the table in `.workmux/REPORT.md`.

- **Caps.** The forwarder closed a connection unread past `MAX_FORWARDED` (4). A toolchain install holds one tunnel per component download plus pooled connections, so the fifth connection got an end of file. The install forwarder (`MAX_INSTALL_FORWARDED`) and the proxy `max_tunnels_per_job` are now 16 and the job socket `MAX_CONNECTIONS` is 24, so each layer stays above the one in front of it. The agent forwarder keeps `MAX_FORWARDED` at 4. Worst case per box: jobs x 16 tunnels of up to 1 GiB each. Inferred, not part of the design: this cap is the cause. A live run confirms it.
- **Log.** The install forwarder reads the `CONNECT` line of each connection and writes one line to the unit journal per host: `egress proxy refused host <host>` for a non-`200` answer, `egress connection closed before the proxy replied for host <host>` for a bare close, a client close or an idle timeout before the reply, `egress forwarder at its connection cap` once, and `egress further hosts suppressed` once when 64 (kind, host) pairs are spent. The forwarder buffers up to 8 KiB until the `CONNECT` line ends, so a split write names the whole host, and judges the reply once 12 bytes arrived (`HTTP/1.1 200` or `HTTP/1.0 200` passes). The line holds the lowercase host and nothing else. The agent forwarder does not log.
- Unverified: that mise or rustup needs no host beyond the table, for example a sigstore host for attestation checks.

## Amendment 2026-11-28: cache layout follows mise

The probe on 0.6.32 failed with `agent path refused: tool is not in the cache`. The install unit had succeeded. `ToolCache` looked for `root/<name>/<version>`, while mise with `MISE_DATA_DIR=/var/lib/fleet/tools` writes `installs/<install dir>/<version>`, and names the aqua install dir `aqua-nextest-rs-nextest-cargo-nextest`. So `cargo-nextest` never hit.

- **Layout.** `ToolCache` now reads `root/installs/<install dir>/<version>` and checks `installs`, the name dir and the entry as real, owner-matching, non-group-writable directories. `rust` is unchanged: `rustup/toolchains/<version>-<triple>`, whose `bin` holds `cargo` and `rustc`. mise's `installs/rust/<version>` is a symlink to `cargo/bin`, which holds rustup proxies, so the cache never uses it.
- **PATH.** `rust` puts the toolchain `bin` on the agent `PATH`, `cargo-nextest` puts its entry directory (the binary sits at the entry root), other tools put `bin`. Each directory must also canonicalize to a place inside the cache root.
- **Logs.** A refusal logs a fixed text naming the registry tool and the checked directory shape, no job input. The preflight logs `tool install finished` (`install_unit` succeeded or failed) and `tool preflight resolved` with the bin dirs.
- **Probe order.** mise names an install directory after the configured spelling, kebab-cased (`aqua:jqlang/jq` gives `aqua-jqlang-jq`). The cache probes a candidate list per tool, aqua-derived name first and wire name second (`install_dirs`), and takes the first with a usable entry. Core tools use their own name. Inferred, not part of the design: the aqua names of `jq`, `just` and `uv` follow the `cargo-nextest` name seen live.
- **Bin dir.** The agent `PATH` takes the first of `bin`, the entry root and, for `uv`, a `uv-*` wrapper directory that holds the tool's probe binary, canonicalized, owner-checked and confined to the cache. Single-binary installs (`cargo-nextest`, `jq`, `just`) sit at the entry root. Unverified: `go`, `java`, `node` and `python` flatten into `bin` per mise source only.
- **rust.** One resolver serves lookup, lease and touch, so `rust` is the rustup toolchain everywhere. The toolchain directory name must be `<version>-<host triple>` with no pre-release tag, and two matches refuse. `rust` is never evicted and its bytes are outside the cache budget, since `rustup/` is shared with `cargo/`.
- **Legacy.** `evict` moves the old `root/<name>/` directories aside and deletes them. No daemon code calls `evict` yet.

## Amendment 2026-11-28: install unit seals the cache

Probe 0.6.33 failed with `tool rust is not in the cache, checked rustup/toolchains/<version>-<triple>` after the install unit exited 0. mise 2026.11.14 runs `rustup toolchain install 1.99.0` with `RUSTUP_HOME` and `CARGO_HOME` taken from `MISE_RUSTUP_HOME` and `MISE_CARGO_HOME`, so the toolchain lands in `rustup/toolchains/1.99.0-<host triple>`, a real directory, as the cache expects. The install unit ran with `UMask=0007`, so rustup and mise created `rustup`, `toolchains` and the toolchain directory as `0770`. The cache refuses a group-writable directory, so every entry the unit made missed.

Inferred, not part of the design: the mode is the cause. No live listing exists yet.

- **Umask.** The install unit runs with `UMask=0027`.
- **Seal.** After any exit, `tool-install-exec` clears group and other write bits under `MISE_DATA_DIR` (`seal_cache`), skipping symlinks and the `cache` and `state` directories. This also repairs directories an earlier run left at `0770`.
- **Diagnostic.** A `NotCached` or `BinDir` refusal logs a second warning, `tool cache layout`: at most 64 entries to depth 4 (`rustup` and `installs` first, a `+N more` marker on a cut), breadth first, `<path> <kind><octal mode> u<uid>`, names sanitised to `[A-Za-z0-9._+-]` and 48 characters, no symlink target, no contents. The probe shows the real layout and modes.
- **Confinement.** Unchanged: real directories, owner, no group or other write, canonical path inside the cache root. A toolchain directory that is a symlink out of the cache is a miss.

## Amendment 2026-11-29: agent egress for cargo

Every cargo run of a `rust-probe` job failed with `CONNECT tunnel failed, response 403`. The cause is in `runner.rs`: before the agent starts, the runner narrows the job to its runner's `model_hosts`, which is `api.anthropic.com` for Claude (ADR-0038, ADR-0044). The Box ceiling in `deploy/box/config.toml` already lists the crates hosts, but a narrowed job only gets the part of the ceiling it declares. The install forwarder is a separate path and was not affected. An Environment does not help: its declared hosts reach the Setup unit only (ADR-0067).

- **Change.** `AgentRunner::agent_hosts` adds `crates.io`, `index.crates.io` and `static.crates.io` to the declared hosts of a job whose Profile carries the `rust` tool. The proxy keeps only hosts inside the Box `egress_allow` ceiling, so a Box without them still refuses them.
- **Scope.** A job with no `rust` tool in its Profile gets no new host, including a job on a Box with a baked toolchain and no Profile tools. A Profile still has no egress field: the three hosts are fixed in fleetd and follow the tool, so ADR-0034 and ADR-0038 stay true.
- **Decided.** The maintainer decided on 2026-11-29 that these three hosts open for the Rust profile only, and fleet is closed pre-alpha. `static.rust-lang.org` and `sh.rustup.rs` stay install-only.
- Unverified: a live `rust-probe` job reaches the crates hosts after a fleetd build with this change. An image that carries the change is also needed.

## Slice 2 lanes

Inferred, not part of the design: a split of slice 2 into lanes, one line each with the files it would touch.

1. Scratch for the job and tool trees: mount the scratch claim at `/var/lib/fleet/jobs` and `/var/lib/fleet/tools`, or bind them under it. Files: `deploy/sandbox/image/docker-data.sh`, `deploy/sandbox/image/Dockerfile`, `deploy/tmpfiles.d/fleet.conf`, `crates/fleet-server/src/boxes/spec.rs`.
2. Bundled mise in the sandbox image: the `[mise]` table, `tool_cache_uid` and the mise binary pin. Files: `deploy/sandbox/image/Dockerfile`, `deploy/box/config.toml`, `deploy/README.md`.
3. Locked install of `cargo-nextest`: write a lockfile with a URL and checksum per platform, or install it without `--locked`. Files: `crates/fleetd/src/tools.rs`, `deploy/fleet-tool-install@.service`.
4. Persistent `CARGO_HOME` registry and git seed: a per-user seed tree that jobs copy, capped by `MAX_SEED_BYTES`. Files: `crates/fleetd/src/tools.rs` (`warm_job_caches`, `CARGO_SUBDIR`, `MAX_SEED_BYTES`), `crates/fleetd/src/runner.rs`, `deploy/fleet-agent@.service`.
5. Persistent `CARGO_TARGET_DIR` keyed per user and per repo, never across users. Files: `crates/fleetd/src/tools.rs` (`rust_env`), `crates/fleetd/src/runner.rs`, `crates/fleetd/src/config.rs`.
6. Eviction and quota for the seed and target trees: an age and size sweep. Files: `crates/fleetd/src/tools.rs`, `crates/fleetd/src/config.rs`, `deploy/tmpfiles.d/fleet.conf`.
7. Limits for a cold build: pod cpu and memory, `MemoryMax` and `RuntimeMaxSec`, chosen after the cold build is measured. Files: `deploy/sandbox/box.yaml`, `crates/fleet-server/src/boxes/spec.rs`, `deploy/fleet-agent@.service`.
8. Docs and status lines. Files: this ADR, `docs/adr/README.md`, `docs/plan.md`, `deploy/README.md`.

## Researched facts

- `mise install --locked` with the core `rust` tool records only the top-level version and needs no URL. `cargo-nextest` resolves to `aqua:nextest-rs/nextest/cargo-nextest`, which needs a lockfile URL and checksum per platform in locked mode. Source: the mise docs (`mise.lock`) and `registry/cargo-nextest.toml`. fleetd writes no lockfile today, and reading the mise source at v2026.11.14 shows `--locked` with no lockfile fails for aqua tools, so the install of `cargo-nextest` fails until slice 1 writes a lockfile or drops `--locked` for it. The nextest archive puts the binary in `installs/aqua-nextest-rs-nextest-cargo-nextest/<version>/` with no `bin` directory, and `build_agent_path` puts that entry directory on the `PATH`.
- mise downloads `rustup-init` from `sh.rustup.rs` when rustup is not set up, and rustup fetches from `static.rust-lang.org`. Whether mise also calls `api.github.com` for a pinned version is unverified.
- The nextest asset exists for linux amd64 and arm64, macOS and Windows in the aqua recipe, so the registry entry resolves on every OS and architecture.

## Unverified

- A live `mise install` of `rust` with the minimal profile under the install unit sandbox, and the real toolchain directory name.
- The nextest archive layout and the `installs/aqua-nextest-rs-nextest-cargo-nextest/<version>` directory name are read from mise source and a failed unit output only; a live install has not confirmed the binary sits at the entry root.
- The cold build time of fleet on 2 cores. Inferred, not part of the design: it runs in tens of minutes, which is why the timeouts are raised.
- That `mold` is found by the linker without a `.cargo/config.toml` entry. A repo selects it with `-C link-arg=-fuse-ld=mold`; this slice does not set it.

## Consequences

- A Profile with `rust` and `cargo-nextest` builds and tests fleet in a box once the new base image is pinned and the Box allowlist lists the hosts.
- Every job repeats the crate download and the full build until slices 2 and 3.
- Raising scratch to 15 GiB raises the cluster quota to 165 GiB. Update 2026-11-25: homelab applied 190Gi (homelab commit `6017cdb`), and `deploy/boxes/resourcequota.yaml` now holds 190Gi. The reason for the 25Gi of headroom over 11 x 15 is not recorded in this repo.
