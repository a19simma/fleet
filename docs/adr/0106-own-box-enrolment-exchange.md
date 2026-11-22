# Own-box enrolment exchange

Status: Proposed 2026-11-22, built and wired end to end. The server exchange and renewal carry per-client limits (SEC-002), and the fleetd client (`own_enrol.rs`) is tested against a fake server. Builds on ADR-0089 and ADR-0105. Amends ADR-0098 (two more anonymous paths).

## Context

ADR-0089 enrolls a box with a projected ServiceAccount token, so a machine outside the cluster cannot use it. An own box needs a one-time code from a signed-in user and a token it can renew.

## Decision

- **Code.** `fleet box own` calls `AddOwnBox` as the signed-in user. It returns a 128-bit one-time code, hashed at rest, valid 15 minutes, single use, 5 pending per user, and the install command.
- **Exchange.** fleetd calls `FleetOwnBoxEnrol.ExchangeOwnBoxCode` with the code and receives the allocated `own-<n>` name and a box token. The call is anonymous.
- **Renewal.** `RenewOwnBoxToken` is anonymous and carries the current token in the body. The token lives 7 days and renews at half life. The old token is revoked on renewal.
- **Clone detection.** A revoked token presented again revokes the box. This needs the token in the body: an auth-layer rejection would hide the replay. It is why renewal is anonymous.
- **Refusals.** One fixed message (`ERR_OWN_BOX_REFUSED`) for an unknown, used, expired or revoked credential. Nothing echoes input.
- **Anonymous count.** `ANONYMOUS_RPCS` grows from 3 to 5 exact paths. Each has a `CLASSIFIED` tag of `anonymous`. Any other path of `FleetOwnBoxEnrol` is unknown and refused.
- **Classification counts.** `READ_RPCS` is 53 and `WRITE_RPCS` is 71. The asks and own-box RPCs add 4 reads (`ListAsks`, `GetAsk`, `GetAskImage`, `ListOwnBoxes`) and 6 writes (`AnswerAsk`, `ReopenAsk`, `AddOwnBox`, `RemoveOwnBox` and the two enrolment paths). The enrolment paths sit in the write list and are anonymous at the auth layer.

## Threat note

| Path | Attacker | Control |
|---|---|---|
| `ExchangeOwnBoxCode` | Guesses a code | 128 bits, hashed at rest, 15 minute life, single use, per-IP limit |
| `ExchangeOwnBoxCode` | Floods to fill the pending table | 5 pending per user caps rows; per-IP limit |
| `RenewOwnBoxToken` | Replays a stolen token | Rotation; the second use of a revoked token revokes the box |
| both | Reads refusal text to learn state | One fixed message |

Inferred, not part of the design: per-IP limits share one bucket while the server cannot read a client IP behind the ingress (ADR-0098 gap).

## Alternatives rejected

- Renewal as an authenticated arm. It prevents clone detection.
- Keypair binding. Deferred for pre-alpha.

## Consequences

- ADR-0098 counts change from three anonymous paths to five.
- A stolen token yields only that owner's Jobs for at most 7 days.

## Unverified

- The client IP behind the ingress, as in ADR-0098.

## Amendment 2026-11-22 (Wave 1 server)

- **Limits.** Exchange allows 5 attempts per client address and 20 overall per 15 minutes. Renewal allows 10 and 200. A refused attempt counts, a successful one releases its slot. A client with no resolved address shares one bucket.
- **Client address.** The handler reads `ClientAddr`, which the trusted proxy hop count of ADR-0098 fills from `X-Forwarded-For`. Behind an ingress that does not set the header, every caller shares the `None` bucket, so the global limit is the only brake.
- **Refusals.** Every refusal on both paths is `PERMISSION_DENIED` with one fixed text. An expired, used, unknown or malformed code, and an unknown, expired or replayed token, look the same.
- **Clone detection.** Presenting a token that was revoked before its expiry marks the box `revoked` and revokes its tokens. The owner removes the row and adds a new box.
- Inferred, not part of the design: a renewal reply lost in transit leaves the client holding the revoked token, and its retry revokes the box.
