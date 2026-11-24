# Box base image

Status: Draft 2026-11-23, built, not run on CI. Amends 0107 (image source). Pattern reused by 0114. Amended by 0124 (the apt layer gains gcc, libc6-dev, pkg-config and mold).

## Context

The `build-box` job installed the apt package list on every release. On v0.6.10 `archive.ubuntu.com` served about one package per 17 s and the job ran over 20 minutes (v0.6.9: 7 minutes). The package list changes rarely.

## Decision

- **Base image.** `deploy/sandbox/image/base.Dockerfile` is `ubuntu:24.04` plus the apt layer: systemd, systemd-sysv, dbus, polkitd, iptables, kmod, procps, xz-utils, ca-certificates, curl, iproute2, git, jq, gcc, libc6-dev, pkg-config, mold. It sets `Acquire::Retries "5"` for the build and removes the file afterwards.
- **Pin.** The box `Dockerfile` starts with `ARG BASE_IMAGE=harbor.simonmalm.com/fleet/fleet-box-base@sha256:<64 hex>` and `FROM ${BASE_IMAGE}`. `deploy/sandbox/pin-base-image.sh <ref>` rewrites the line and refuses anything that is not a digest-pinned reference. `test-pin-base-image.sh` checks the pin shape and the script; CI runs it.
- **Build.** `.forgejo/workflows/image-base.yml` runs `build-box-base` on a push to `main` that touches `base.Dockerfile`, or by `workflow_dispatch`. It pushes `fleet-box-base:base-<sha7>` (amd64) and prints the digest in the log and job summary. A new digest is pinned by hand with `pin-base-image.sh` and committed.
- **Release path.** `build-box` is unchanged and pulls the pinned base. The release runs no apt for the image.
- **Left in the box Dockerfile.** The docker static binary and the claude binary, both fetched by version and sha256. They change on a version bump, which would otherwise force a base rebuild.

Inferred, not part of the design: the two downloads are less exposed than the Ubuntu mirror. Not measured.

## Still on the network

- The `tooling` step of `build-box` runs `apt-get install docker.io curl` on the runner. It stays on the release path and has no retries.
- The docker and claude downloads, and the pull of the base image from Harbor.

## Alternatives rejected

- Retries only: still pays the mirror time on every release.
- Bake docker and claude into the base: a base rebuild per version bump.
- A main-push trigger in `image.yml`: every job in that file would run on a base change.
