# Homelab ownership of the box cluster objects

Status: Draft 2026-11-22, not decided. Amends 0025 and 0088 if accepted.

## Context

ADR-0025 limits `infra/` to Deployment, Service, ServiceAccount, NetworkPolicy, ExternalSecret and Password in `fleet-server`. Managed Boxes need a StorageClass, local PVs, a Role and RoleBinding in `fleet-boxes`, a ResourceQuota, a ValidatingAdmissionPolicy with its binding, a CiliumNetworkPolicy and a RuntimeClass overhead change. The operator's Argo CD projects for fleet allow none of the cluster-scoped kinds.

## Options

- **Operator repo app.** A new Argo CD project and application in the operator repo applies copies of `deploy/boxes/`. Reviewable and drift-corrected. The project needs a wider kind allow-list, which is a larger authority grant.
- **Hand apply.** The maintainer runs `kubectl apply` in the README order. No new authority, no drift correction.

## Decision

None yet. The maintainer picks. Until then `deploy/boxes/` stays in this repository as drafts and the operator applies it by hand.

Inferred, not part of the design: the hand route suits a closed pre-alpha with one cluster.
