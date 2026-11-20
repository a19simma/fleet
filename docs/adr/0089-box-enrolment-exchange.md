# Box enrolment exchange

Status: Proposed 2026-11-20. Server exchange built and wired: `FLEET_ENROL_LISTEN` starts a listener that serves only `EnrolService.EnrolBox`, `crates/fleet-server/src/auth/enrol_verifier.rs` verifies the projected token, `Users::enrol_box` in `crates/fleet-server/src/cred/users/enrol.rs` issues the token, and migration 0060 adds `managed_box`, `system_issued` and `box_enrol_audit`. Client built and wired: with `FLEETD_MANAGED=1`, `runtime.rs` calls `enrol::Enrolment::boot` before any consumer starts and spawns `Enrolment::renew`, and the heartbeat, poller, credential and environment clients read the shared `token::Token`. Inferred, not part of the design: a fleetd restart inside a ready pod presents no box token and the server refuses it, so the pod restarts until the server frees the box. Pod creation that records the pod UID is built and wired: `BoxManager::create_for_user` (ADR-0088) calls `create_pod` and `record_pod`. Not built: the network policy and the `infra/` listener settings. Amends ADR-0069 and ADR-0082. Builds on ADR-0088.

## Context

A per-Box token is bound to the User who issued it (ADR-0069). A Managed Box must claim only its owner's Jobs, and no User acts when the server creates it. The static box worked around this by issuing the token as the owner and storing it in a Secret.

## Decision

- The **Enrolment exchange** turns a projected ServiceAccount token into a per-Box token for the box's owner.
- The pod mounts a projected token as a file, ServiceAccount `fleet-box`, audience `fleet-server-enrol`, `expirationSeconds: 600`. systemd does not pass environment to units, so fleetd reads the file at boot and calls `EnrolBox`. The pod holds no Secret and no stored box token.
- `EnrolBox` is served on a new listener, port 7073, which serves only `EnrolBox`. Port 7071 keeps the session-arm RPCs and boxes never reach it. A network policy separates the ports.
- The server verifies the token locally against the cluster JWKS with the ADR-0082 verifier, not by TokenReview. It requires audience `fleet-server-enrol` and subject `system:serviceaccount:fleet-boxes:fleet-box`. It reads the bound pod claims `kubernetes.io.pod.name` and `kubernetes.io.pod.uid` and matches them to a `managed_box` row in state `starting` whose recorded pod UID is equal. The owner comes from that row and from nothing the pod asserts.
- The server issues a box token of the ADR-0069 shape, name `sbx-<id>`, bound to the owner, with a TTL of 24 hours, issued by the system. It is exempt from the 20-token cap. In the same transaction it revokes older tokens for the name. fleetd keeps the plaintext in memory only.
- Renewal: fleetd re-enrols with a fresh projected token before expiry. An enrol for a pod UID already `ready` also presents the current box token, which bounds replay of a stolen projected token. A deleted pod cannot re-enrol. Its token is revoked at `Retire` or ends at expiry.
- Refusals return a fixed `UNAUTHENTICATED` message and echo no client value (repo rule on raw client input in errors). Each refusal writes an audit row.
- Name class `sbx-<digits>` joins `box-<digits>` in `fleet_core::BoxName`.
- fleetd enrols through `EnrolBox` at boot in managed mode, instead of a mounted token.

## Consequences

- `fleet-box-static-identity` and `sandbox:enroll` go away once Managed Boxes serve the queue.
- The verifier needs a second audience and subject configuration, and the pod-bound claim check.
- Inferred, not part of the design: the cluster's projected tokens carry the `kubernetes.io` pod claims, as upstream documents for 1.21 and later. Phase 1 confirms it on the cluster before the check is relied on.
