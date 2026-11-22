# Homelab ownership of the box cluster objects

Status: Accepted 2026-11-22, not wired end to end. Amends 0025 and 0088.

## Context

ADR-0025 limits `infra/` to Deployment, Service, ServiceAccount, NetworkPolicy, ExternalSecret and Password in `fleet-server`. Managed Boxes need a Role and RoleBinding in `fleet-boxes`, a ResourceQuota, a ValidatingAdmissionPolicy with its binding, a CiliumNetworkPolicy and a RuntimeClass overhead change, plus the box namespaces. The operator's Argo CD projects for fleet allow none of the cluster-scoped kinds.

## Decision

Homelab owns the static box cluster objects and applies them through GitOps from its own repository. There is no operator and no hand apply. `deploy/boxes/` stays in this repository as drafts that homelab copies and edits.

Storage uses the classes that already exist in the cluster: `longhorn` for the box home and `lvm-local-nvme` for scratch. `infra/deployment.yaml` names them through `FLEET_BOXES_STORAGE_CLASS` and `FLEET_BOXES_SCRATCH_STORAGE_CLASS`. The fleet-owned StorageClass objects and the loop-device PVs (`deploy/boxes/storageclass.yaml`, `loop-pvs.sh`, `loop-pvs.yaml`, `reset-slot.sh`) are superseded and kept only as history.

Homelab also adds the gateway route `https://fleet-enrol.simonmalm.com` to the enrol Service port. The quota (11 pods, 21 PVCs) and the `fleet-box-static` namespace are homelab's.

## Alternatives rejected

- Operator repo app with a wider Argo CD project: a larger authority grant for a closed pre-alpha.
- Hand apply: no drift correction.
