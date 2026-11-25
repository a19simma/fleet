# Rust toolchain in the box

Status: Proposed 2026-11-24. Slice 1 built and wired, not run on a live box. Slices 2 and 3 designed, not built. Amends 0048 (registry gains `rust` and `cargo-nextest`), 0113 (base image gains build packages) and 0049 (egress hosts for the Rust toolchain). Builds on 0091, 0111 and 0119.

Fleet cannot develop fleet from a box. A hosted box has no cargo, no nextest, no linker and 2 cores. The maintainer chose to add the toolchain first and to cache it per user, with `target/` cached per user and per repo.

## Decision

### Slice 1 (built)

- **Base image.** `deploy/sandbox/image/base.Dockerfile` adds `gcc`, `libc6-dev`, `pkg-config` and `mold`. Only operating system pieces go in the image. Inferred, not part of the design: the Ubuntu 24.04 `universe` component carries `mold`. A new base digest needs the `image-base.yml` build and `pin-base-image.sh` before the box image carries the packages.
- **Registry.** `fleet-core` `ToolName` gains `rust` and `cargo-nextest`. Both take exact pins only, through the existing `Version` rule. Profile input, hashing and the server stamp (`profile:tools`) are unchanged, so no new capability gate exists.
- **Install.** fleetd writes `rust = { version = "<pin>", profile = "minimal" }` and `cargo-nextest = "<pin>"` into the per-job `mise.toml`. A repo `mise.toml` stays unread. The install unit sets `MISE_RUSTUP_HOME=/var/lib/fleet/tools/rustup` and `MISE_CARGO_HOME=/var/lib/fleet/tools/cargo`. The agent unit already mounts `/var/lib/fleet/tools` read-only.
- **Toolchain lookup.** mise makes `installs/rust/<version>` a symlink to the rustup proxy directory and keeps the toolchain under `RUSTUP_HOME`. The cache refuses symlinked entries. `ToolCache::lookup` therefore resolves `rust` to the real directory `rustup/toolchains/<version>-<triple>` and applies the same owner, real-directory and no-group-or-other-write checks. The agent `PATH` then names that directory's `bin`, which holds `cargo` and `rustc` directly. No rustup proxy and no `RUSTUP_HOME` reach the agent.
- **Agent environment.** For a job whose Profile carries `rust`, fleetd sets `CARGO_HOME` and `CARGO_TARGET_DIR` under the job home (`cargo-home`, `cargo-target`), plus `BASH_DEFAULT_TIMEOUT_MS` (30 min) and `BASH_MAX_TIMEOUT_MS` (60 min). A cold build exceeds the Claude Code defaults of 2 and 10 minutes. The names and units are from the Claude Code environment variable reference. `PATH` is built by fleetd as before; the Profile and the repo set none of these.
- **Egress.** `tool_hosts` adds `static.rust-lang.org`, `sh.rustup.rs`, `crates.io`, `index.crates.io` and `static.crates.io` for `rust`. `cargo-nextest` needs the GitHub hosts already in the set. The Box allowlist must list them exactly; `deploy/box/config.toml` gains the two Rust hosts and already listed the crates hosts. The same hosts serve the install and the agent's own cargo builds.
- **Permissions.** A Profile that carries the tools needs these allows in its `allow` list (a stored Profile choice, no code adds them): `Bash(cargo *)`, `Bash(cargo nextest *)` and `Bash(mold *)`. No Floor deny entry covers any of them, so `floor::apply` keeps them, and `git push`, `gh` and `curl` stay denied.
- **Scratch.** The scratch claim cap and default move from 8 GiB to 15 GiB: `MAX_SCRATCH_MIB`, the `scratch_size` default, the claim admission policy and the ResourceQuota (11 claims, 165 GiB). The Proxmox disk is already grown. The job home and its `cargo-target` sit under `jobs_dir`, which is scratch.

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

## Researched facts

- `mise install --locked` with the core `rust` tool records only the top-level version and needs no URL. `cargo-nextest` resolves to `aqua:nextest-rs/nextest/cargo-nextest`, which needs a lockfile URL and checksum per platform in locked mode. Source: the mise docs (`mise.lock`) and `registry/cargo-nextest.toml`. fleetd writes no lockfile today, so the `--locked` install of `cargo-nextest` is unverified.
- mise downloads `rustup-init` from `sh.rustup.rs` when rustup is not set up, and rustup fetches from `static.rust-lang.org`. Whether mise also calls `api.github.com` for a pinned version is unverified.
- The nextest asset exists for linux amd64 and arm64, macOS and Windows in the aqua recipe, so the registry entry resolves on every OS and architecture.

## Unverified

- A live `mise install` of `rust` with the minimal profile under the install unit sandbox, and the real toolchain directory name.
- The `<name>/<version>/bin` layout for `cargo-nextest`. The ADR-0048 cache assumes it, mise lays installs under `installs/<name>/<version>`, and aqua may not create `bin`.
- The cold build time of fleet on 2 cores. Inferred, not part of the design: it runs in tens of minutes, which is why the timeouts are raised.
- That `mold` is found by the linker without a `.cargo/config.toml` entry. A repo selects it with `-C link-arg=-fuse-ld=mold`; this slice does not set it.

## Consequences

- A Profile with `rust` and `cargo-nextest` builds and tests fleet in a box once the new base image is pinned and the Box allowlist lists the hosts.
- Every job repeats the crate download and the full build until slices 2 and 3.
- Raising scratch to 15 GiB raises the cluster quota to 165 GiB. Update 2026-11-25: homelab applied 190Gi (homelab commit `6017cdb`), and `deploy/boxes/resourcequota.yaml` now holds 190Gi. The reason for the 25Gi of headroom over 11 x 15 is not recorded in this repo.
