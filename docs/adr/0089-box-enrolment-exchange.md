# Box enrolment exchange

Status: Proposed 2026-11-20. Server exchange built and wired: `FLEET_ENROL_LISTEN` starts a listener that serves only `EnrolService.EnrolBox`, `crates/fleet-server/src/auth/enrol_verifier.rs` verifies the projected token, `Users::enrol_box` in `crates/fleet-server/src/cred/users/enrol.rs` issues the token, and migration 0060 adds `managed_box`, `system_issued` and `box_enrol_audit`. Client built and wired: with `FLEETD_MANAGED=1`, `runtime.rs` calls `enrol::Enrolment::boot` before any consumer starts and spawns `Enrolment::renew`, and the heartbeat, poller, credential and environment clients read the shared `token::Token`. fleetd saves each box token in `/run/fleetd/box-token` (`0600`, tmpfs, kept across a service restart by `RuntimeDirectoryPreserve=yes`, gone with the pod) and presents the saved, unexpired token on the next boot, so a fleetd restart inside a ready pod enrols again; a saved token the server refuses is kept. When every renewal fails past the token's expiry, fleetd logs once and exits with status 78 (`TERMINAL_EXIT_STATUS`). A refusal that carries an `EnrolRefusal` marker (see Decision) ends the boot or the renewal at once with the same status 78 and the log line `enrolment refused by the server`. A boot whose deadline ends with a bare `Unauthenticated` exits 1, so systemd restarts it. `RestartPreventExitStatus=78` in `deploy/fleetd-systemd.service` stops systemd from restarting it, and the operator sees the unit `failed` with `managed box could not enrol` in the journal. A saved token the server refuses with a bare `Unauthenticated` stays on disk and is presented again; the attempt after a second refusal in a row presents none. Inferred, not part of the design: a ready box whose token expired during a server outage cannot enrol again, and only an admin delete frees it. The server marks each refusal that no retry changes with a status detail, so the client tells it from a transient `Unauthenticated`. `FLEETD_ALLOW_PLAINTEXT_CREDENTIALS` is refused in managed mode, so an enrol URL is `https` or loopback. Pod creation that records the pod UID is built and wired: `BoxManager::create_for_user` (ADR-0088) calls `create_pod` and `record_pod`. Reliability and abuse limits built and wired: the identity-refusal counter, a per-pod request budget for verified requests and a small global budget for requests that fail the identity check, so a flood of bad tokens never blocks a verified pod. Not built: the network policy and the `infra/` listener settings. Inferred, not part of the design: the listener serves plaintext h2c and the response carries the box token, so the pod network must be encrypted or TLS must end in front of port 7073 before production use; this is a precondition, not built. Amends ADR-0069 and ADR-0082. Builds on ADR-0088. Amended by ADR-0106.

## Context

A per-Box token is bound to the User who issued it (ADR-0069). A Managed Box must claim only its owner's Jobs, and no User acts when the server creates it. The static box worked around this by issuing the token as the owner and storing it in a Secret.

## Decision

- The **Enrolment exchange** turns a projected ServiceAccount token into a per-Box token for the box's owner.
- The pod mounts a projected token as a file, ServiceAccount `fleet-box`, audience `fleet-server-enrol`, `expirationSeconds: 600`. systemd does not pass environment to units, so fleetd reads the file at boot and calls `EnrolBox`. The pod holds no Secret and no stored box token.
- `EnrolBox` is served on a new listener, port 7073, which serves only `EnrolBox`. Port 7071 keeps the session-arm RPCs and boxes never reach it. A network policy separates the ports.
- The server verifies the token locally against the cluster JWKS with the ADR-0082 verifier, not by TokenReview. It requires audience `fleet-server-enrol` and subject `system:serviceaccount:fleet-boxes:fleet-box`. It reads the bound pod claims `kubernetes.io.pod.name` and `kubernetes.io.pod.uid` and matches them to a `managed_box` row in state `starting` whose recorded pod UID is equal. The owner comes from that row and from nothing the pod asserts.
- The server issues a box token of the ADR-0069 shape, the Managed Box name (`sbx-` and six hex digits, or a chosen name; ADR-0093), bound to the owner, with a TTL of 24 hours, issued by the system. It is exempt from the 20-token cap. In the same transaction it revokes older tokens for the name. fleetd keeps the plaintext in memory and in the saved-token file on the pod's tmpfs.
- Renewal: fleetd re-enrols with a fresh projected token before expiry. An enrol for a pod UID already `ready` also presents the current box token, which bounds replay of a stolen projected token. A deleted pod cannot re-enrol. Its token is revoked at `Retire` or ends at expiry.
- Refusals return a fixed `UNAUTHENTICATED` message and echo no client value (repo rule on raw client input in errors). A refusal after the identity check (pod not recorded, pod mismatch, bad box token, replay) writes an audit row. A refusal at the identity check writes none: any host that reaches the port can cause one, so the listener counts it in process and logs one line per 64. The identity check runs first. A verified pod gets 12 requests per minute and a global bucket of 60 per minute serves requests that fail the check; a spent bucket answers `RESOURCE_EXHAUSTED` with a fixed message, and bad tokens never spend a verified pod's budget.
- A refusal that no retry changes carries one `EnrolRefusal` value in the metadata key `x-fleet-enrol-refusal` of the status. The enum, the key and the status helpers live in `fleet-proto` and both sides use them. fleetd treats only a status that carries exactly one known value as terminal, and keeps retrying on its capped backoff on every other `UNAUTHENTICATED`, including a proxy or restarting-server reply with no marker. A terminal refusal ends the boot or the renewal with exit status 78 and a fixed log line. The server classifies each `UNAUTHENTICATED` source:

  | Refusal | Marker | Class |
  |---|---|---|
  | Identity check fails (bad, expired or early projected token, unknown key, wrong audience, subject or workload, no pod claim) | none | transient: a key refresh, a clock step or a rotated projected token changes it |
  | `no_such_pod` | none | transient: the pod can start before the server records its UID |
  | `pod_mismatch` | `pod_mismatch` | terminal |
  | `wrong_state` (box not `starting` or `ready`, or owner gone) | `wrong_state` | terminal |
  | `box_token_required` | `box_token_required` | terminal |
  | `box_token_invalid` (malformed, too long, unknown, expired, revoked, other name or user) | `box_token_invalid` | terminal |

  `RESOURCE_EXHAUSTED` and `INTERNAL` carry no marker and fleetd retries them. The marker is additive: an old fleetd ignores the metadata and behaves as before, and a new fleetd against an old server sees no marker and retries every `UNAUTHENTICATED`. Inferred, not part of the design: a renewal whose reply was lost leaves the client holding a token the server already revoked, so its next attempt is `box_token_invalid` and terminal, which a retry could not repair either.
- Managed Box names (`sbx-` and six hex digits, or a chosen name) join `box-<digits>` in `fleet_core::BoxName`.
- fleetd enrols through `EnrolBox` at boot in managed mode, instead of a mounted token.

## Consequences

- `fleet-box-static-identity` and `sandbox:enroll` go away once Managed Boxes serve the queue.
- The verifier needs a second audience and subject configuration, and the pod-bound claim check.
- Inferred, not part of the design: the cluster's projected tokens carry the `kubernetes.io` pod claims, as upstream documents for 1.21 and later. Phase 1 confirms it on the cluster before the check is relied on.

## Amendment 2026-11-22 (ADR-0106)

Pod-bound enrolment is not the only exchange. A one-time code serves a box on user hardware (ADR-0106).
