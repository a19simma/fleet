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

## Boot

systemd starts `box-enroll` (copies the mounted Secret into `/etc/swarm`), `docker-data` (formats and mounts the raw block volume at `/var/lib/docker`), `dockerd` and `fleetd`. fleetd runs agents through `fleet-agent@.service`. `kubectl exec` fails with systemd as PID 1.
