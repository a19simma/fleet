# Asks: decisions and plans

Status: Proposed 2026-11-22. Built, not wired: the server store (migration 0068), `SubmitAsk`, `PollAsk`, `ListAsks`, `GetAsk`, `AnswerAsk`, the 6 s undo hold and the reaper sweep. Not built: `ReopenAsk`, the revoke RPC, images, and any job-side caller. Builds on ADR-0063, ADR-0064 and ADR-0069.

## Context

A running Job sometimes needs its owner: a choice between approaches, or approval of a plan before it edits files. Today it guesses or stops. The owner reads the answer on a phone, so the request must be small, structured and safe to render. Job text is untrusted model output and can carry prompt injection from repository content.

## Decision

- **An Ask is a request from one Job to its owner.** Two kinds: `decision` (2 to 5 options) and `plan` (steps, risks, embedded decisions). It is not the `docs/decisions.md` log and not a Defer (ADR-0064).
- **An answer is data to the model, never a permission grant.** There is no "approve this tool call" Ask. Permissions stay in managed settings (ADR-0024). A plan is never auto-approved: an expired plan stops the Job.
- **One validator.** `fleet_core::ask` parses the spec and the outcome once, at the server boundary and again in fleetd as an early reject. Every job-supplied string passes `fleet_core::text` (ADR-0063) and is refused, never cut, when over its cap. The wire carries `spec_json` and `outcome_json` as canonical JSON strings so the proto holds no second field list.
- **States.** `open`, `rerolling`, `answered`, `dismissed`, `expired`, `cancelled`. The last four are terminal, except that Reopen can revive an expired plan. `cancelled` is set when the Job ends or goes `LOST`.
- **Outcomes.** Decision: `pick`, `reroll`, `dismiss`, `expired`. Plan: `approve`, `steer`, `reject`, `reroll`, `expired`. `expired` is server-only: a client that sends it is refused.
- **Reroll.** Keeps the `ask_id` and bumps `version`. The cap is 3 rerolls per Ask (designer item U21). At the cap the client hides Reroll and the Job is told to choose or dismiss.
- **Stale answers.** `AnswerAsk` carries the `version` it answers. A different current version gets `FAILED_PRECONDITION` (`ERR_ASK_STALE`), which stops a double swipe.
- **Stable decision keys (U24).** Every decision has a `key`. A reroll that reuses a key carries the earlier answer over. Plan steps reuse their `key` across versions for the same reason, and the client diffs versions by `key`.
- **Step dependencies (U20).** A plan step may name `depends_on` step keys. Keys must exist in the same plan and may not form a cycle.
- **Reopen (U22).** `ReopenAsk` turns an `expired` plan back into `rerolling` while the Job is alive and rerolls remain. It counts as a reroll. Decisions never reopen.
- **TTL.** Decisions default to 30 minutes, plans to 2 hours, both capped at 4 hours, minimum 60 seconds. At expiry a decision takes `default_key` or the Job decides and records its assumption.
- **Caps.** 3 open Asks per Job, 20 per Job lifetime, 50 open per user, spec at most 48 KiB. Errors are fixed strings that never echo job text.
- **Rendering.** The client shows plain text only and a "from job" header the Job cannot change.
- **Answerers.** The session and any per-user API token may answer. Static tokens and box tokens may not. No narrow phone scope in alpha.

## Alternatives rejected

- Auto-approve a plan at expiry. A timeout would defeat the gate.
- A proto field per spec field. Two field lists drift, and the validator would run twice.
- Permission asks. They turn an Ask into a grant path that prompt injection can aim at.

## Consequences

- Migration 0068 holds `ask`, `ask_version`, `ask_image` (table only) and `ask_version_image`. Every query is owner scoped.
- `ReopenAsk`, `GetAskImage` and `PutAskImage` still refuse: `ReopenAsk` answers `UNIMPLEMENTED`, the image calls answer `FAILED_PRECONDITION`. No revoke RPC exists, because the proto has no field for it; the store has `Asks::revoke`.
- Nothing outside the tests calls `SubmitAsk` or `PollAsk` yet. fleetd wiring belongs to its own lane.
- Inferred, not part of the design: Reopen counting as a reroll bounds how often a forgotten plan can come back.

## Unverified

- Whether a model follows the outcome text reliably. Wave 1 measures it with a fake agent and one real run.
