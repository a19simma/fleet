# Managed Box provisioning by fleet-server

Status: Proposed 2026-11-20. Amended by ADR-0119: a User owns up to three boxes. Phase 1 server side built and wired: `FLEET_BOXES_IMAGE` turns boxes on, `BoxManager` in `crates/fleet-server/src/boxes/manager.rs` creates and deletes box pods under the advisory lock, `main.rs` starts `run_reconciler` every 5 s and the `FleetManagedBoxes` admin RPCs (`CreateManagedBox`, `DeleteManagedBox`, `ListManagedBoxes`) and `fleet box create|delete|list` call it. Reconcile treats a pod in phase `Failed` or `Succeeded` as gone (`restartPolicy: Never` leaves the object behind): a `starting` box becomes `failed_start`, a `ready` box becomes `lost`, and the move to `lost` or `gone` closes the box tokens in the same transaction. A `draining` box whose pod still exists gets the delete again each pass. The slot check counts the larger of the live rows and the labelled pods that are not over, and a quota refusal from the cluster is `RESOURCE_EXHAUSTED`, not an auth failure. Labelled pods that do not parse are skipped with a warning. `runtime_class` accepts only `kata-qemu` and startup refuses anything else. If the admin audit row fails after a create, the server deletes the box again and logs its id; after a delete it logs the id. Inferred, not part of the design: `delete` marks the box `draining`, deletes the pod at once and does not wait for `Retire`, and a `starting` box with no enrolment after 180 s becomes `failed_start`. Amended 2026-11-20: Phase 2 self-service create is built and wired (ADR-0093) and idle scale to zero is designed in ADR-0111 (amended 2026-11-22). Not built: the fleetd drain and `Retire` handshake, automatic desired counts, fairness across Users, and the applied Role, quota and policy (drafts in `deploy/boxes/`). Amends ADR-0011, ADR-0016 and ADR-0025. Supersedes the KEDA section of ADR-0087. Builds on ADR-0069 and ADR-0082. Amended by ADR-0105 and ADR-0111.

## Context

ADR-0016 left a seam for KEDA to feed Jobs. ADR-0087 chose a KEDA ScaledObject per login with an external scaler. The server already holds the queue, the pool order, the limit state and the shell sessions, which are the whole input to the number of boxes a User needs. The user decided against KEDA.

## Decision

- A **Managed Box** is a Box whose pod fleet-server creates and deletes. Each User has at most one (three after ADR-0119). All of a User's Jobs and shells run in it.
- A reconcile loop inside fleet-server creates and deletes box pods from its own queue state. A Postgres advisory lock around each pass keeps one active reconciler, so a rollout overlap cannot double-create.
- There is no KEDA, no ScaledObject, no external scaler and no separate controller crate. The code is a module tree, `crates/fleet-server/src/boxes/`: a `BoxPlatform` trait with a kube-rs implementation and a fake, a pure pod and PVC builder, and the reconciler.
- Every box lives in the one namespace `fleet-boxes`. There are no per-User namespaces. fleet-server holds a Role in `fleet-boxes` only: `pods` get, list, watch, create, delete; `persistentvolumeclaims` get, list, watch, create, delete; `events` get, list, watch. It holds no `pods/exec`, `pods/attach`, `secrets`, `serviceaccounts/token` or ClusterRole.
- A box is a bare Pod with `restartPolicy: Never`, `runtimeClassName: kata-qemu`, the sandbox toleration, requests and limits of 4 CPU and 8Gi by default (amended 2026-11-26: `FLEET_BOXES_CPU` and `FLEET_BOXES_MEMORY` set them, capped at 4 and 8Gi because four boxes at the true Kata cost fill the 24 vCPU node; the admission policy and the `fleet-boxes` quota carry the same numbers), a digest-pinned image from server config, a fixed ServiceAccount and a projected audience-bound ServiceAccount token. The pod holds no Secret. Kata adds 1 vCPU and 2 GB for the guest base, so a default box is a 5 vCPU, 10 GB guest. Resource tiers are future work: the builder takes the size from one value and builds no tier logic.
- State lives in a `managed_box` table: owner, name (`sbx-` and six hex digits, or a name the owner chose; amended 2026-11-23 by ADR-0093), pod UID, state, timestamps. States: `requested`, `creating`, `starting`, `ready`, `draining`, `paused` (ADR-0111), `gone`, plus `failed_start` and `lost`. The server records the pod UID at create.
- Phase 1 builds admin-only create and delete (RPC and CLI) for a given User. Phase 2 adds self-service create, `fleet box add`, open to any signed-in User with no capability gate (ADR-0093). Admin create and delete stay. Automatic desired counts and fairness across Users are later phases and keep these terms: **Desired boxes** is the count the reconciler wants for one owner, **Box slot** is one unit of sandbox-node capacity.
- Drain: the reconciler marks a box `draining`, fleetd stops claiming, finishes or yields its Job and calls `Retire`, then the reconciler deletes the pod. Delete without drain happens only past a hard bound.
- Capacity: 10 boxes. The slot cap in the reconciler and a ResourceQuota `pods: 10` in `fleet-boxes` enforce it. The RuntimeClass overhead is raised to the true per-box cost so the scheduler sees real pressure.
- Idle scale to zero replaces the deferral (ADR-0111, Proposed, built not wired). A `paused` box has no pod and holds no slot, and the slot cap counts active pods. Until the lifecycle flag is on, a box that exists stays until an admin deletes it, ten Users fill the node and the eleventh add is refused with a fixed no-free-slot message (ADR-0093).
- A server restart adopts pods by label. Orphans with no row are deleted.

## Alternatives rejected

- KEDA with an external scaler: two control loops, HPA semantics for 1 to N that the design does not use, and the server still computes the number.
- A separate controller deployment: a second deployment and an RPC for desired counts. Revisit if the server's kube Role becomes a security concern.
- A StatefulSet per User: a second controller whose replica count the server must patch anyway.

## Consequences

- fleet-server gains a kube client and a namespaced Role that the homelab applies (ADR-0025 still limits `infra/` kinds, so the Role, RoleBinding, ResourceQuota and admission policy live in `deploy/boxes/` as drafts for the homelab repo).
- Delete before drain loses nothing the lease does not already requeue (ADR-0021).
- Inferred, not part of the design: a start bound of 180 s is enough, from the measured 10 to 17 s starts. Phase 1 records start times and sets the bound from them.

## Amendment 2026-11-22 (ADR-0105)

Capacity is the 10 `fleet-boxes` slots. Own boxes sit outside them (ADR-0105).

## Amendment 2026-11-22 (ADR-0111)

The deferral of idle scale to zero is replaced by the `paused` state. Capacity counts active pods: a paused box holds no slot (ADR-0111).

## Amendment 2026-11-26 (ADR-0130)

A `ready` box whose pod runs an older image digest than `FLEET_BOXES_IMAGE` is rolled onto the new image on the same row and home volume (ADR-0130).
