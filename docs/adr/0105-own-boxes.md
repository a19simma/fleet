# Own Boxes

Status: Proposed 2026-11-22, built and wired end to end. Server side and `fleet box own` (migration 0069, store, RPCs, claim filter, login pin), and the fleetd half (`FLEETD_OWN_BOX`, the exchange and renewal client, the `deploy/box/install.sh --enrol` installer and the login wiring). Builds on ADR-0069, ADR-0087, ADR-0094 and ADR-0095. Amends ADR-0069, ADR-0093, ADR-0095 and ADR-0098 (through ADR-0106).

## Context

A user may want Jobs to run on their own hardware. A Static Box is shared and a Managed Box takes one of the 10 `fleet-boxes` slots (ADR-0088). The per-Box token already binds a box to a user and `ClaimJob` already filters to the owner's Jobs (ADR-0069). fleetd dials out, so a box behind NAT works.

## Decision

- **Name class.** `own-<n>`, allocated by the server. `fleet_core::BoxName` accepts the prefix and `is_own()` marks it. `issue_box_token` refuses an `own-` name (`BoxNameTaken`), so a user cannot mint a token for one.
- **Table.** `own_box` (migration 0069, empty in Wave 0). Not `managed_box`. `label` is client text, capped at 64 and sanitised.
- **Cap.** 5 per user. The constant lands with the own-box lane. Own boxes sit outside the 10 slots and have no reconciler.
- **Enrolment.** ADR-0106.
- **Routing.** The claim filter widens from `sbx-` to `sbx-` or `own-`, owner bound (amends ADR-0095). Any owner box may claim a plain Job, first come. A Login Job goes to the box that reports the login (ADR-0094). A Static Box still never takes a Login Job.
- **Logins.** `FLEETD_LOGINS_DIR` is set on an own box. The user signs in to unmodified `claude` there. fleetd never uploads `.credentials.json`. Route B holds on an own box (ADR-0087); the box backup of ADR-0131 does not cover own boxes (cross-reference added 2026-11-27).
- **Credentials.** An own box gets only credentials its owner owns, never a shared credential. ADR-0118 removed the agent pool.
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
- Migration 0069 adds `own_box`, widens the `box_tokens` name check to `own-` and adds `credentials.login_box`. The server enrols, renews, lists and removes own boxes. fleetd cannot redeem a code yet, so no real own box exists.

## Verified in Wave 1

- Login reporting (ADR-0094) was gated on the Managed Box owner row. `cred/logins.rs` now accepts an enrolled own box of the same user as a second reporter.
- `GetJobCredentials` releases the forge credential only for a lease whose job owner is the box token owner, so an own box never reaches another user's credentials. The static client token cannot claim as an `own-` name.

## Decided in Wave 1

- Inferred, not part of the design: the redeem command `fleetd enrol-own --server <url> --code <code>` printed by `fleet box own add` is a placeholder until the fleetd lane defines it.
- Inferred, not part of the design: `fleet submit` warns only when the Job names a Claude login, every enrolled own box has had no heartbeat for 120 seconds and the user has no Managed Box.
