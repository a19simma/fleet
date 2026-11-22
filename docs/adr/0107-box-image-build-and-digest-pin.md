# Box image build and digest pin

Status: Draft 2026-11-22, built, not run on CI. Amends 0088 (image source).

## Context

ADR-0088 turns Managed Boxes on when `FLEET_BOXES_IMAGE` holds a digest-pinned reference. Nothing built that image in CI: `build-image.sh` ran on a developer host and pushed a tag. The image had no `box` user, though the home volume mounts at `/home/box`.

## Decision

- **Build.** The `build-box` job of `.forgejo/workflows/image.yml` runs `deploy/sandbox/build-image.sh <version>-amd64 --push` on a release tag. `fleetd` is built inside Docker by `deploy/sandbox/Dockerfile.fleetd`. The image is amd64 only.
- **Digest.** The push writes a metadata file. The script reads `containerimage.digest` and prints `harbor.simonmalm.com/fleet/fleet-box@sha256:<64 hex>`. The job fails when the value does not match that shape.
- **Propagation.** With the secret `BOXES_PR_TOKEN` set, the job runs `pin-image.sh`, commits the value into `infra/deployment.yaml` on branch `chore/box-image-<version>` and opens a pull request. Argo CD Image Updater cannot do this: it rewrites `image:` fields, not an env value. The value ships empty, which keeps boxes off.
- **Baked settings.** `BOX_SERVER_URL` and `BOX_ENROL_URL` come from repository variables and land in `/etc/swarm/box.env`.
- **User.** The image creates `box` (uid 2000, home `/home/box`, group `fleet-login`). It rewrites `/home/user/` to `/home/box/` in the tmpfiles file and the two unit files, and sets `FLEETD_LOGIN_USER=box` and `FLEETD_LOGINS_DIR=/home/box/.claude-logins`.
- **Admission.** The admission policy matches the repository prefix only, so a new digest needs no cluster change.

Inferred, not part of the design: the `docker` runner builds the Rust target inside `docker build` as it does for the server image. The workflow did not run.

## Alternatives rejected

- Kustomize patch in the operator repo: a second place to edit per release.
- Tag-pinned image: the server refuses a reference without a digest.
- Mount the home at `/home/user`: `user` may be a real account on an own box, and the managed box needs no such name.
