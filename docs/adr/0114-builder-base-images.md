# Builder base images

Status: Draft 2026-11-23, built locally, not run on CI, not pinned yet. Amends 0107 (image source) and 0113 (base image pattern).

## Context

`Dockerfile.fleet-server`, `Dockerfile.release` and `deploy/sandbox/Dockerfile.fleetd` installed `python3-pip` with apt, `cargo-zigbuild` and an unpinned `ziglang` with pip, and the musl targets with rustup on every build. They then fetched the crates registry. `Dockerfile.fleet-ui` ran `npm ci` on every build. The cache mounts in those files persist only if the runner keeps its BuildKit state, which is not verified. Test verification ran by hand in `rust:1.99-trixie` containers that reinstalled clippy and nextest each run, and as root, where three tests fail.

## Measurement

CI step logs need a Forgejo session and were not readable from this lane. Job totals from v0.6.10: `build-server` 5 min 37 s, `build-ui` 4 min 23 s. The per-step split below comes from a local arm64 build (18 cores, warm network, cold BuildKit cache) of the unchanged Dockerfiles, then of the new ones.

| Step | Before | After |
| --- | --- | --- |
| apt `python3-pip` | 15.3 s | 0 |
| pip `cargo-zigbuild` and `ziglang` | 7.0 s | 0 |
| `rustup target add` | 4.1 s | 0 |
| registry fetch | about 5 s | 0 |
| third-party compile (`-p fleet-server`, one target) | about 16 s | 11.5 s |
| workspace compile and link | about 53 s | 51 s |
| `fleet-server` image, total | about 107 s | 68 s |
| `npm ci` | 31.6 s | 0 |
| `npm run build` and prune | 7.3 s | 5.8 s |
| `fleet-ui` image, total | about 40 s | 9 s |

The workspace compile dominates and no base image removes it. Third-party compile is 11 to 16 s locally. Inferred, not part of the design: a CI runner with a fifth of the cores pays about five times that, roughly one minute. Not measured.

## Decision

- **Cargo builder.** `deploy/builder/Dockerfile` is `rust:1.99-bookworm` plus the rustup targets `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, clippy, rustfmt, `cargo-zigbuild` 0.24.0 with `ziglang` 0.17.1, and `cargo-nextest` 0.9.150. The nextest tarball is checked against a sha256 per architecture. The pip packages are pinned by version, not by hash. A non-root user `builder` (uid 1000) owns `/usr/local/cargo` and `/cache/target`.
- **Registry layer.** `deploy/builder/skeleton.sh` copies the manifests and `Cargo.lock` and writes empty target files, so `cargo fetch --locked` runs without the sources. The registry (about 850 MB) is baked in. Third-party crates are not precompiled: the saving is under a minute on CI, and release, debug and clippy builds, two targets and two package sets would each need their own artifact tree.
- **UI builder.** `deploy/ui-builder/Dockerfile` is the pinned node image plus `npm ci` from `ui/package.json`, `ui/package-lock.json` and `ui/.npmrc`. It writes `/home/node/ui-manifest.sha256` with the hashes of those three files. `Dockerfile.fleet-ui` checks its own copies against that file and fails on a mismatch, then copies the sources over the baked `node_modules`. It never runs `npm ci` over the baked tree, and runs `npm prune --omit=dev` only in the app stage.
- **Tag.** Both images are tagged `deps-<16 hex>`. The hash covers the builder Dockerfile and either the registry-sourced entries of `Cargo.lock` (workspace members are left out, so a version bump does not change it) or the three UI manifest files. The CI job skips the build when Harbor has the tag.
- **CI.** `image-builder.yml` and `image-ui-builder.yml` run on a push to `main` that touches `deploy/builder/**` and `Cargo.lock`, or `deploy/ui-builder/**` and the UI manifests, and by `workflow_dispatch`. A source-only UI change triggers neither. Each prints the digest in the log and job summary.
- **Pin.** The consumers start with `ARG BUILDER_IMAGE=...@sha256:<64 hex>` (three Rust files) or `ARG UI_BUILDER_IMAGE=...@sha256:<64 hex>` (`Dockerfile.fleet-ui`) and `FROM --platform=$BUILDPLATFORM ${...}`. `deploy/builder/pin-builder.sh <cargo|ui> <ref>` rewrites the lines and refuses anything that is not a digest-pinned reference. `deploy/builder/test-builder.sh` checks every consumer pin, the script and the hash rules, and CI runs it. The committed digest is all zeros until the first image is pushed.
- **Registry cache mount.** The consumers drop the `/usr/local/cargo/registry` cache mount, since an empty mount would hide the baked registry. The `/src/target` mount stays.
- **Verify.** `mise run verify` builds the builder for the host architecture, starts a throwaway `postgres:17` under a unique name, and runs fmt, clippy with `-D warnings`, nextest and doc tests as uid 1000, with named volumes for the target dir and the registry. It removes the container on exit. `mise run verify-ui` runs `svelte-check`, lint, vitest, build and the CSS class check in the UI builder.

## Still on the network

- The `tooling` step of every job in `image.yml` and the new workflows runs `apt-get install docker.io`. A runner job image with docker preinstalled removes it.
- The pull of the builder from Harbor, the base images, and crates the lockfile adds after the last builder build.
- The builder build itself: apt, pip, rustup, the nextest download and `cargo fetch`.
- The builder is amd64 only. An arm64 release leg needs a second build and a manifest list.

## Alternatives rejected

- Precompiled third-party crates (cargo-chef style): see above.
- Registry cache export (`--cache-to`): cache mounts are excluded, and the runner needs a `docker-container` builder or the containerd store.
- `npm ci` in the app stage over the baked tree: it deletes `node_modules` first.
- Rebuilding the cargo builder on every `Cargo.lock` change: each release bumps the workspace versions in the lockfile.
