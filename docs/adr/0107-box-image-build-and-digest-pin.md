# Box image build and digest pin

Status: Draft 2026-11-22, built, not run on CI. Amends 0088 (image source). Revised 2026-11-22: no pin pull request, no baked URLs. Amended by 0113 (2026-11-23): the apt layer moves to a pinned base image. Amended by 0114 (2026-11-23): the cargo builder is a pinned base image.

## Context

ADR-0088 turns Managed Boxes on when `FLEET_BOXES_IMAGE` holds a digest-pinned reference. Nothing built that image in CI: `build-image.sh` ran on a developer host and pushed a tag. The image had no `box` user, though the home volume mounts at `/home/box`.

## Decision

- **Build.** The `build-box` job of `.forgejo/workflows/image.yml` runs `deploy/sandbox/build-image.sh <version>-amd64 --push` on a release tag. `fleetd` is built inside Docker by `deploy/sandbox/Dockerfile.fleetd`. The image is amd64 only.
- **Digest.** The push writes a metadata file. The script reads `containerimage.digest` and prints `harbor.simonmalm.com/fleet/fleet-box@sha256:<64 hex>`. The job fails when the value does not match that shape.
- **Propagation.** The job prints the digest in its log and job summary and opens no pull request. At release the coordinator runs `pin-image.sh`, which writes the reference into `FLEET_BOXES_IMAGE` in `infra/deployment.yaml`, and commits it to `main`. Argo CD Image Updater cannot do this: it rewrites `image:` fields, not an env value. The value ships empty, which keeps boxes off.
- **Guest URLs.** The image bakes no URL. The server reads `FLEET_BOXES_SERVER_URL` and `FLEET_BOXES_ENROL_URL` (https origins) and puts `FLEET_SERVER_URL`, `FLEETD_MANAGED=1` and `FLEETD_ENROL_URL` in the pod's container env. A drop-in on `fleetd.service` lists them in `PassEnvironment=`, because systemd does not hand the pod environment to services. The admission policy allows literal `env` values.
- **User.** The image creates `box` (uid 2000, home `/home/box`, group `fleet-login`). It rewrites `/home/user/` to `/home/box/` in the tmpfiles file and the two unit files, and sets `FLEETD_LOGIN_USER=box` and `FLEETD_LOGINS_DIR=/home/box/.claude-logins`.
- **Admission.** The admission policy matches the repository prefix only, so a new digest needs no cluster change.

Inferred, not part of the design: the `docker` runner builds the Rust target inside `docker build` as it does for the server image, and `PassEnvironment=` delivers the pod environment to fleetd under Kata. Neither ran.

## Alternatives rejected

- Kustomize patch in the operator repo: a second place to edit per release.
- A pull request from CI with a `BOXES_PR_TOKEN` secret: a write token in CI for a value the coordinator sets at release anyway.
- URLs baked at build time from repository variables: a rebuild per URL change.
- Tag-pinned image: the server refuses a reference without a digest.
- Mount the home at `/home/user`: `user` may be a real account on an own box, and the managed box needs no such name.

## Amendment 2026-11-26 (ADR-0130)

The pinned image is no longer applied at create only: the reconciler recreates an idle box whose pod digest differs from the pin (ADR-0130). A release ends at the pin.
