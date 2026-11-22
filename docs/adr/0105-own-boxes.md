# Own Boxes

Status: Proposed 2026-11-22, contract and stubs built in Wave 0. The fleetd half is built and wired: `FLEETD_OWN_BOX`, the exchange and renewal client, the `deploy/box/install.sh --enrol` installer and the login wiring. The server half is still a stub. Builds on ADR-0069, ADR-0087, ADR-0094 and ADR-0095. Amends ADR-0069, ADR-0093, ADR-0095 and ADR-0098 (through ADR-0106).

## Context

A user may want Jobs to run on their own hardware. A Static Box is shared and a Managed Box takes one of the 10 `fleet-boxes` slots (ADR-0088). The per-Box token already binds a box to a user and `ClaimJob` already filters to the owner's Jobs (ADR-0069). fleetd dials out, so a box behind NAT works.

## Decision

- **Name class.** `own-<n>`, allocated by the server. `fleet_core::BoxName` accepts the prefix and `is_own()` marks it. `issue_box_token` refuses an `own-` name (`BoxNameTaken`), so a user cannot mint a token for one.
- **Table.** `own_box` (migration 0069, empty in Wave 0). Not `managed_box`. `label` is client text, capped at 64 and sanitised.
- **Cap.** 5 per user. The constant lands with the own-box lane. Own boxes sit outside the 10 slots and have no reconciler.
- **Enrolment.** ADR-0106.
- **Routing.** The claim filter widens from `sbx-` to `sbx-` or `own-`, owner bound (amends ADR-0095). Any owner box may claim a plain Job, first come. A Login Job goes to the box that reports the login (ADR-0094). A Static Box still never takes a Login Job.
- **Logins.** `FLEETD_LOGINS_DIR` is set on an own box. The user signs in to unmodified `claude` there. fleetd never uploads `.credentials.json`. Route B holds (ADR-0087).
- **Credentials.** An own box gets only credentials its owner owns, never a shared pool credential.
- **Shell.** Off in alpha. The egress floor (ADR-0092) cannot be enforced on user hardware, so `fleet exec` and the shell do not extend to own boxes (ADR-0090).
- **Lifecycle.** The owner may remove their own box: the token is revoked and the row ends. Managed delete stays admin-only.
- **Liveness.** The heartbeat feeds `last_seen_at`. A Job with only an offline eligible box stays `QUEUED`.
- **Visibility.** An own box shows to its owner only (ADR-0071).
- **Platform.** Linux with systemd. Docker, macOS and a cloud image come later.
- **One box, one user.** A team-shared box is banned. The sales-approval trigger of ADR-0087 is unchanged.
- **Self-service.** `fleet box own` sits beside `fleet box add` (amends ADR-0093).

## Alternatives rejected

- Reusing `managed_box`. It couples a user-run machine to the provisioner.
- Keypair binding of the box. Deferred: a weaker boundary accepted in closed pre-alpha.

## Consequences

- A Job on an own box runs on hardware the owner controls, so the egress floor and the sandbox of ADR-0092 do not apply. The owner is also the only user of that Job.
- Migration 0069 is a reserved empty file. Wave 0 built the name class, the proto, the auth arms and stubs. Nothing enrols yet.

## Unverified

- Whether login reporting (ADR-0094) is gated on the `sbx-` class in code. Wave 1 reads it.
- The owner of a credential in an ADR-0086 pool, which decides the credential rule.
