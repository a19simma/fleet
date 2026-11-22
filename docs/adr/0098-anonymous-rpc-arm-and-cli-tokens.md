# Anonymous RPC arm and CLI tokens

Status: Accepted 2026-11-21, server side built and wired (migration, token expiry, `FleetCliLogin` RPCs, the `Anonymous` arm, the reaper sweep). The approval pages are built and wired (ADR-0097). The CLI is built and wired (ADR-0097). `StartCliLogin` answers `UNAVAILABLE` when the server has no web origin. Amends ADR-0042 and ADR-0072. Serves ADR-0097. Amended by ADR-0106.

## Context

Every gRPC path today needs a credential. `requirement()` in `crates/fleet-server/src/auth.rs` has no anonymous arm, and an unknown path is `Unknown` and refused. A CLI that has no token cannot call anything, so the browser sign-in of ADR-0097 needs three RPCs that run before the caller has a credential. `api_tokens` (migration 0017) holds `id`, `user_id`, `hash`, `label`, `created_at` and `revoked_at` only, so it cannot mark a token as minted by a CLI sign-in or let it expire. The lookup `FIND_TOKEN` checks `revoked_at IS NULL` only.

## Decision

### 1. The `Anonymous` requirement

`Requirement::Anonymous` admits a request with no credential. It applies to an exact list of paths in a const array and to nothing else:

- `/fleet.v1.FleetCliLogin/StartCliLogin`
- `/fleet.v1.FleetCliLogin/PollCliLogin`
- `/fleet.v1.FleetCliLogin/ExchangeCliLogin`

Any other path stays `Unknown` and is refused, including a method added to `FleetCliLogin` later. `RevokeOwnCliToken` in the same service has its own Person arm, listed below. On these three paths the `authorization`, `x-fleet-session` and `x-fleet-csrf` headers are ignored: a bearer token or a session header neither helps nor hurts the request, and the handler never reads a `Caller`. The public listener keeps refusing the session header on every other path. The three RPCs sit in `WRITE_RPCS`, and `owner_reads.rs::CLASSIFIED` tags them `anonymous`, a new tag next to `scoped`. The session-only list in `session_arm.rs` is unchanged, because an anonymous path is not session-only.

`FleetCliLogin.RevokeOwnCliToken` is a Person RPC in `WRITE_RPCS`, tagged `scoped`. The request names no id: the calling token revokes itself, and only when its origin is `cli_login`. A web token and a session get one fixed `NOT_FOUND`.

Abuse limits stand in for the missing credential: per-IP start limits, a global pending cap, and fixed refusal strings that never echo input (ADR-0097). `READ_RPCS` stays at 49 entries and `WRITE_RPCS` grows from 61 to 65.

### 2. Token origin and expiry

Migration: `api_tokens.origin text NOT NULL DEFAULT 'web' CHECK (origin IN ('web', 'cli_login'))` and `api_tokens.expires_at timestamptz NULL`. Every existing row and every token from `CreateApiToken` is `web` with no expiry. `FIND_TOKEN` adds `AND (t.expires_at IS NULL OR t.expires_at > $now)`, with `$now` taken from the injected `Clock`. A regression test pins that a web token with no expiry keeps resolving. `/tokens` shows the origin and the expiry date. `WhoAmIReply` gains the additive field `token_expires_at`.

### 3. Cap on CLI tokens

A user holds at most 10 live `cli_login` tokens (`MAX_LIVE_CLI_TOKENS`). They also count toward the 50 of `MAX_LIVE_API_TOKENS`. The redeem transaction locks the user row `FOR UPDATE` and counts both before it inserts. At the cap the redeem answers `RESOURCE_EXHAUSTED` "too many cli sign-ins; revoke one on /tokens" and mints nothing. A token is live when `revoked_at IS NULL` and its expiry is null or in the future.

### Unchanged

API tokens still cannot mint or revoke tokens other than their own CLI token (ADR-0072). `CreateApiToken`, `RevokeApiToken` and `DeletePasskey` stay session-only. A CLI token is an ordinary per-user API token for every other RPC and has the same reach as a web token of that user.

## Alternatives rejected

- A separate `cli_tokens` table. It would need its own lookup on the hot path and its own revoke on `reset-passkeys`. One table keeps `reset-passkeys` and the `/tokens` page correct.
- Expiry on all tokens. It would break existing CLI and fleetd configuration at the next deploy.
- An anonymous arm by service prefix. A later RPC added to `FleetCliLogin` would become anonymous without review. The exact list fails closed.
- Letting a CLI token mint further CLI tokens. A stolen token would then outlive its expiry and revocation.

## Consequences

- ADR-0042 gains a row for `FleetCliLogin` and `RevokeOwnCliToken` in its table (amendment below the 0072 table).
- A new anonymous path needs an entry in the const array, a `CLASSIFIED` tag of `anonymous` and a threat note in this ADR.
- Inferred, not part of the design: the per-IP limits count one shared bucket while the server cannot read a client IP from the gRPC peer behind the ingress.

## Unverified

- The client IP that tonic exposes behind the ingress; this is a gap until measured on the dev instance.

## Amendment 2026-11-22 (ADR-0106)

The exact anonymous list grows from three paths to five: `ExchangeOwnBoxCode` and `RenewOwnBoxToken` of `FleetOwnBoxEnrol`. Both are tagged `anonymous` in `CLASSIFIED` and have a threat note in ADR-0106.
