# Box storage

Status: Proposed 2026-11-20, nothing built. Amends ADR-0087 (Storage). Builds on ADR-0088.

## Context

A box needs a persistent home and a block device for `/var/lib/docker`, since overlay2 fails on virtio-fs. The sandbox node has one 200 GB disk. The user decided against a second disk and against a CSI driver for now.

## Decision

- Everything stays on the node's existing 200 GB disk. Persistent volumes are loop-device local PVs with `volumeMode: Block`, as `deploy/sandbox/block-pv.sh` makes today. There is no second disk, no LVM and no LUKS-capable class.
- The home directory persists per User. It is a 2 GB ReadWriteOncePod PVC that survives scale to zero. It holds the User's files and the Claude logins under `~/.claude-logins/<name>/`, one `CLAUDE_CONFIG_DIR` per login.
- Workdirs and Docker data are ephemeral scratch of 8 GB per box, lost when the pod goes. The Docker image cache is ephemeral and counts as scratch.
- Budget: 10 boxes, 2 GB home plus 8 GB scratch each, 100 GB at most, which fits the disk. The slot cap and the ResourceQuota are sized for 10.
- Phase 1 pre-creates the loop PVs for the 10 slots. Pre-created PVs fix the count and give no capacity awareness. A disk or a dynamic provisioner is future work.
- Kata block-backed `emptyDir` ignores size limits and `subPath` is unsupported, so the design uses neither. Inferred, not part of the design: the 8 GB scratch limit is enforced by the size of the block device that backs it.
- The operator holds all data. No volume encryption is added.

## Consequences

- A User's Docker builds start cold after every box start.
- Losing the node disk loses every home. The server holds no copy.
- Retention of idle homes is not decided. The PVC stays until an admin deletes the box.
