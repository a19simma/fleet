# Static box on the sandbox node

One fleet box runs as a privileged pod under the `kata-qemu` RuntimeClass. The node, its taint and label, the Kata install and the RuntimeClass live in the homelab repo (`docs/sandbox-node.md` there).

| File | Purpose |
|---|---|
| `block-pv.sh` | Creates a sparse 60G image on the node, attaches it to `/dev/loop20` with a systemd unit. It backs the local block PV. |
| `build-image.sh <tag> [--push]` | Cross-builds `fleetd` for x86_64 musl and builds the box image for linux/amd64 with Docker buildx. |
| `image/` | Ubuntu 24.04 with systemd as PID 1, Docker, polkit, the deploy units and claude. |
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

Build the image with the settings baked into `/etc/swarm/box.env`, because a pod gets no environment from systemd:

```
BOX_SERVER_URL=https://fleet.example BOX_ENROL_URL=https://fleet-enrol.example:7073 build-image.sh <tag>
```

| Build variable | Written as | Meaning |
| --- | --- | --- |
| `BOX_SERVER_URL` | `FLEET_SERVER_URL` | The server the box reports to. |
| `BOX_ENROL_URL` | `FLEETD_MANAGED=1`, `FLEETD_ENROL_URL` | The enrol listener. Both variables must be set, else the image stays static-only. |
| `BOX_ALLOW_PLAINTEXT=1` | `FLEETD_ALLOW_PLAINTEXT_CREDENTIALS=1` | Allows an `http://` enrol URL off loopback. |

The same keys work in `/etc/fleetd/config.toml` as `managed`, `enrol_url` and `enrol_token_file`; `managed-config.example.toml` shows them. fleetd refuses to start with `FLEET_TOKEN` set in managed mode.

The static path stays. `box-enroll` still runs when the Secret is mounted and rewrites `box.env` without the managed keys, so a box with a Secret behaves as before.

## Boot

systemd starts `box-enroll` (copies the mounted Secret into `/etc/swarm`), `docker-data` (formats and mounts the raw block volume at `/var/lib/docker`), `dockerd` and `fleetd`. fleetd runs agents through `fleet-agent@.service`. `kubectl exec` fails with systemd as PID 1.
