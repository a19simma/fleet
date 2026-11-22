# Box network floor

Status: Proposed 2026-11-20, nothing built. Policy draft exists (`deploy/boxes/ciliumnetworkpolicy.yaml`), not applied. Egress probe script written (`deploy/boxes/probe-egress.sh`), not yet run; record in `docs/research/claude-tos-login/homelab.md`. Amends ADR-0049 and ADR-0082. Builds on ADR-0088. Amended by ADR-0105.

## Context

fleetd's egress proxy (ADR-0038, ADR-0049) bounds each Job inside the guest. Root in the guest can bypass it. The shell of ADR-0090 gives a User arbitrary egress. ADR-0082 limited network access for fleet-server and left boxes open.

## Decision

- A Cilium network policy in `fleet-boxes` is the box-level floor. It is applied from the homelab repo, since `infra/` ships no such kind (ADR-0025). The draft lives in `deploy/boxes/`.
- Ingress: deny all. Boxes pull, so nothing dials them.
- Egress allows: cluster DNS; fleet-server on its public gRPC port and on 7073 only; the container registry; the model and build hosts the operator lists. Other internet destinations are allowed except RFC1918, link-local, CGNAT, the node and hypervisor management ranges and the Kubernetes API address.
- Port 7071 stays closed to boxes. The fleet-server ingress policy admits `fleet-boxes` pods to 7073 only (ADR-0082 amended).
- fleetd's egress proxy remains the per-Job ceiling. The floor is the box ceiling.
- Admission policy for `fleet-boxes` bounds what a compromised fleet-server can create: `kata-qemu` runtime class, fixed ServiceAccount `fleet-box` with no RBAC and no automount, image digest prefix, no host namespaces, `hostPath` or `hostPort`, no `nodeName`, volumes limited to emptyDir, projected and PVC, and requests equal to limits of 1 CPU and 2Gi.
- The Kata drop-in must set `privileged_without_host_devices = true`, so a privileged pod under Kata sees no host device nodes. The homelab drop-in already sets it.

## Consequences

- The shell stays disabled until a probe from inside a guest shows RFC1918 and node addresses refused and the registry allowed.
- Inferred, not part of the design: Cilium enforces at the pod's host-side veth, outside the guest, which applies to Kata pods. The Phase 2 probe verifies it.

## Amendment 2026-11-22 (ADR-0105)

The egress floor is not enforceable on user hardware, so it does not extend to own boxes (ADR-0105).
