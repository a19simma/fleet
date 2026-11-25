# Homelab ownership of the box cluster objects

Status: Accepted 2026-11-22, not wired end to end. Amends 0025 and 0088. Amended by ADR-0111 (2026-11-22).

## Context

ADR-0025 limits `infra/` to Deployment, Service, ServiceAccount, NetworkPolicy, ExternalSecret and Password in `fleet-server`. Managed Boxes need a Role and RoleBinding in `fleet-boxes`, a ResourceQuota, a ValidatingAdmissionPolicy with its binding, a CiliumNetworkPolicy and a RuntimeClass overhead change, plus the box namespaces. The operator's Argo CD projects for fleet allow none of the cluster-scoped kinds.

## Decision

Homelab owns the static box cluster objects and applies them through GitOps from its own repository. There is no operator and no hand apply. `deploy/boxes/` stays in this repository as drafts that homelab copies and edits.

Storage uses the classes that already exist in the cluster: `longhorn` for the box home and `lvm-local-nvme` for scratch. `infra/deployment.yaml` names them through `FLEET_BOXES_STORAGE_CLASS` and `FLEET_BOXES_SCRATCH_STORAGE_CLASS`. The fleet-owned StorageClass objects and the loop-device PVs (`deploy/boxes/storageclass.yaml`, `loop-pvs.sh`, `loop-pvs.yaml`, `reset-slot.sh`) are superseded and kept only as history.

Homelab also adds the gateway route `https://fleet-enrol.simonmalm.com` to the enrol Service port. The quota (11 pods, 21 PVCs, raised to 24 PVCs by ADR-0111) and the `fleet-box-static` namespace are homelab's.

## Alternatives rejected

- Operator repo app with a wider Argo CD project: a larger authority grant for a closed pre-alpha.
- Hand apply: no drift correction.

## Amendment 2026-11-22 (ADR-0111)

The lifecycle adds these cluster objects for homelab to apply before `FLEET_BOXES_LIFECYCLE` goes on: the PVC quota of 24 and scratch class storage of at least 165 GB (190Gi as homelab applied it, ADR-0124), a pod admission rule that allows PVC volumes named `^(home|scratch)-[0-9]+$` while the ephemeral rule stays during rollout, a claim policy (scratch Block, at most 15 GB, ReadWriteOncePod, label `fleet.simonmalm.com/owner` equal to the id in the claim name; drafts in `deploy/boxes/admission-policy.yaml`), and a ClusterRole with `persistentvolumes` get and patch for the fleet-server ServiceAccount with a ValidatingAdmissionPolicy that limits it to changing `persistentVolumeReclaimPolicy` to `Delete` on PVs bound to a `scratch-<id>` claim in `fleet-boxes` with class `lvm-local-nvme` (draft in `deploy/boxes/pv-reclaim.yaml`). The box Role needs no new PVC verbs. Homelab also lists the Released PVs that fleet box scratch left, 21 cluster-wide today, and deletes only those owned by `fleet-boxes`.
