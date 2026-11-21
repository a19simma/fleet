# Homelab egress floor probe

Status: probe written, NOT run against the cluster. Result pending.

Probe: `deploy/boxes/probe-egress.sh`. Policy under test: ADR-0092.

## Run

Run the script inside a running box guest in `fleet-boxes`, on the sandbox node. Pass every target through the environment (see `--help`). Exit 0 means all probes matched, 1 a probe mismatch, 2 an absent precondition, 64 bad usage. Set `PROBE_PEER_POD_LIVE=1` and `PROBE_IPV6_LIVE=1` after the liveness pre-check in `deploy/boxes/README.md`; the script exits 2 without them.

## Probes

| Probe | Expect | Directive tested |
|---|---|---|
| RFC1918 address | timeout | RFC1918 refused |
| Node address | timeout | node management range refused |
| Kubernetes API | timeout | API address refused |
| fleet-server port 7071 | timeout | 7071 closed to boxes |
| Peer box pod | timeout | other pods refused by default-deny |
| IPv6 address | timeout | IPv6 egress refused |
| fleet-server port 7073 | open | 7073 allowed |
| Registry | open | registry allowed |
| Anthropic login host | open | login needs it |
| Anthropic API host | open | model host allowed |

Each refused probe runs a registry connect first as its positive control. A fast refusal instead of a timeout fails the probe: the address is reachable and the policy is not dropping it. A probe error (DNS failure, no `/dev/tcp`) also fails it.

## Preconditions

- The probe runs inside a box guest under `kata-qemu` on the sandbox node. The script does not verify this.
- `bash` opens `/dev/tcp` sockets, checked by a loopback connect.
- The registry connect succeeds (network up, policy not over-blocking).

## Open gaps

- A policy draft exists (`deploy/boxes/ciliumnetworkpolicy.yaml`), not applied. Its Cilium syntax is unverified against a live cluster.
- The script cannot confirm that a refused target is live. Before the run, confirm from a pod outside the policy that each refused address and port accepts a connection.
- Policy applied is inferred from the refusals plus the control. No policy object is inspected.
- Cilium enforcement on the Kata veth is unverified until this run.

## Result

| Date | Cluster | Exit code | Output |
|---|---|---|---|
| pending | | | |
