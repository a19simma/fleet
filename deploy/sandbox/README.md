# Static box on the sandbox node

One fleet box runs as a privileged pod under the `kata-qemu` RuntimeClass. The node, its taint and label, the Kata install and the RuntimeClass live in the homelab repo (`docs/sandbox-node.md` there).

| File | Purpose |
|---|---|
| `block-pv.sh` | Creates a sparse 60G image on the node, attaches it to `/dev/loop20` with a systemd unit. It backs the local block PV. |
| `build-image.sh <tag> [--push]` | Builds `fleetd` for x86_64 musl in Docker (`Dockerfile.fleetd`) and the box image for linux/amd64 with `docker build`. With `--push` it pushes, reads the digest from the `docker push` output and prints `repo@sha256:<64 hex>` and writes it to `$BOX_IMAGE_REF_FILE`. The `build-box` CI job runs it. A push build reuses the layers of the `fleet-box:buildcache` tag (inline cache, keyed on the Dockerfile text, build args and base digest) and moves that tag after the push. It prints the seconds elapsed after each phase. `test-build-image.sh` checks the flags with a stub `docker`. |
| `pin-image.sh <ref> [file]` | Writes a digest-pinned reference into `FLEET_BOXES_IMAGE` in `infra/deployment.yaml`. Refuses anything that is not `repo@sha256:<64 hex>`. |
| `pin-base-image.sh <ref> [file]` | Writes a digest-pinned reference into `ARG BASE_IMAGE` in `image/Dockerfile`. Refuses anything that is not `repo@sha256:<64 hex>`. `test-pin-base-image.sh` checks it. |
| `image/base.Dockerfile` | The apt layer (systemd, polkit, git and the rest) on Ubuntu 24.04. Built by the `image-base` workflow only when this file changes, and pinned by digest in `image/Dockerfile`. |
| `image/` | The box image on the pinned base: Docker, the deploy units and claude. |
| `namespace.yaml` | `fleet-boxes`, pod security `privileged`. |
| `box.yaml` | Local block PV and PVC, and the box pod. |
| `smoke.yaml` | A busybox pod for checking the guest kernel. |

## Run

```
mise run sandbox:enroll     # issues the box token, stores it as Secret fleet-box-static-identity
mise run sandbox:apply      # namespace, pull secret copy, PV, PVC, pod
```

`sandbox:enroll` issues the token as the `claude` service user. A box token carries its issuer, and the box claims only jobs of that user.

## Managed boxes

A managed box needs no Secret. fleetd enrols at boot through `EnrolService.EnrolBox` with the pod's projected service account token (default file `/run/box-enrol/token`, set by `FLEETD_ENROL_TOKEN_FILE` or `enrol_token_file`), takes its box name and 24 h token from the reply and renews the token at two thirds of the lifetime.

The image bakes no URL. fleet-server sets `FLEET_SERVER_URL`, `FLEETD_MANAGED=1` and `FLEETD_ENROL_URL` in the pod environment from `FLEET_BOXES_SERVER_URL` and `FLEET_BOXES_ENROL_URL`, and a drop-in on `fleetd.service` (`PassEnvironment=`) hands them to fleetd, because systemd does not pass the pod environment to services. Unverified: `PassEnvironment=` delivering them under Kata.

```
build-image.sh <tag> [--push]
```

In CI the `build-box` job builds and pushes the image and prints the digest in the job log and job summary. It opens no pull request. The apt layer lives in the base image (ADR-0113), so a release runs no apt for it. The coordinator pins the digest at release with `pin-image.sh` (Release steps in `infra/README.md`).

The same keys work in `/etc/fleetd/config.toml` as `managed`, `enrol_url` and `enrol_token_file`; `managed-config.example.toml` shows them. fleetd refuses to start with `FLEET_TOKEN` or `FLEETD_ALLOW_PLAINTEXT_CREDENTIALS` set in managed mode, so the enrol URL is `https` or loopback. fleetd logs `managed box` or `static box` at start, which tells a static pod with a misnamed Secret key from a managed one.

fleetd saves the box token in `/run/fleetd/box-token` (`0600`, tmpfs) and presents it after a service restart, because the server refuses a re-enrol of a ready box that presents no token. The unit sets `TimeoutStartSec=180`, above the 120 s boot deadline plus one 30 s attempt. When renewal fails past the token's 24 h expiry, fleetd exits non-zero and systemd restarts it. Inferred, not part of the design: a ready box whose token expired cannot enrol again, and only an admin delete frees it.

The static path stays. `box-enroll` still runs when the Secret is mounted and rewrites `box.env` without the managed keys, so a box with a Secret behaves as before.

## Boot

systemd starts `box-enroll` (copies the mounted Secret into `/etc/swarm`), `docker-data` (formats the raw block volume with `mkfs.ext4` only when `blkid` finds no signature, runs `e2fsck -p` on an ext4 volume, refuses any other signature, and mounts it at `/var/lib/docker`), `dockerd` and `fleetd`. fleetd runs agents through `fleet-agent@.service`. `kubectl exec` fails with systemd as PID 1.

The image build runs `systemctl enable` for the five units, so `RequiredBy=` takes effect: a failed `docker-data` stops `dockerd`, and a failed `box-enroll` stops `fleetd`. A `box-enroll` skipped by its condition (no Secret mounted, the managed case) counts as success.

## Boot log

`box-bootlog` appends `journalctl -b -f` to `/var/log/fleet/boot.log`, a root-owned directory the box user cannot write (the log is on the container filesystem and does not survive a pod restart), preceded by a dump of failed units, the `fleetd` status, the name and size of each file in `/run/box-enrol` and the names of the fleet variables set for `fleetd`. It never writes token contents or variable values. Each start keeps the last 1 MiB of the previous log. The log is mode 0640, group `fleet-log`, and the box user is a member, so `cat /var/log/fleet/boot.log` works in the box. The Job account is not a member. `kubectl logs` is empty under Kata, so the rest of the guest journal reaches you through `fleet box logs` once fleetd ships it (ADR-0128). For a box that boots without enrolling, fleetd never ships anything: read it on the node through the container filesystem.
