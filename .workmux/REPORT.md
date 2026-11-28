# Report: fleet box logins remove deletes login files (round 2)

## Design
- `RemoveLoginRequest { name, confirm, force }`. `confirm` unset (default) is a plan: lists boxes, changes nothing, reply has `planned = true`. Old field `dry_run` is reserved.
- CLI sends `confirm = true` only with `--yes`. A reply without `planned` means an old server: the CLI refuses with "server too old, upgrade".
- Durable `removing` state: `credentials.login_removing_at` and `login_removing_boxes` (migration 0084). Set in one transaction (row `FOR UPDATE`, active-job check inside) before any box is touched; fan-out rows deleted in the same transaction.
- While removing: enqueue returns `LoginNotReady`, claim skips the login, fan-out upsert/due/authorise/gated skip it, `report_login` leaves the row unchanged.
- Per-box deletes run concurrently (4 at a time), 30 s limit each.
- Kept boxes (unreachable, shell off, Own Box, lost/stopped): row stays in `removing`, pending boxes persisted; a re-run retries only those. Failure with the row kept clears the state.
- `--force` (needs `--yes`; server rejects force without confirm) removes the row and prints that files stay on unreachable boxes. A sweep may re-list a login whose files still exist.
- Errors: late Active is ABORTED, storage error after deletes is DATA_LOSS; the CLI text says files may already be deleted.
- After removal the CLI prints: revoke the token at the provider; deleting files is not a secure erase; per-box backups remain until purged.

## Audit
No audit table fits per-box outcomes (`credential_audit` has only put/delete). Each box outcome is logged at warn with user id, login, box name and error class.

## Tests
| Test | Result |
|---|---|
| fleet-cli `box_logins` (14: old-server refusal, force, force without yes, Aborted/DataLoss text, happy path text) | pass |
| fleetd spawn (41, incl. not-owned directory refusal) | pass |
| fleet-server unit `a_client_cannot_open_a_login_remove_session` | pass |
| fleet-server `login_remove` (10 sqlx: happy, active job, late job, partial then re-run, remover None, Own Box force, lost box, hung box, plan, unreachable) | not run, needs DATABASE_URL |
| fleet-server `login_rpc`, `login_jobs` (plan without confirm, force without confirm, force with kept box, submit refused, claim skipped) | not run, needs DATABASE_URL |
| fmt, clippy `-D warnings` | clean |

## Known limits
- SEC-003 (plan hash binding plan to confirm): skipped.
- SEC-004 (busybox `rm` behaviour): skipped.
- Old CLI against a new server sees a plan, prints "removed", and deletes nothing.
- Postgres tests and a live box are unverified.
- The private-pattern scan has one hit that predates this work, in the fleet-proto envelope_convert test.

## Decided
- Warn log in place of an audit row.
- Pending boxes stored on the row so a re-run survives the fan-out delete.
- `clear` keeps the pending list; deletes are idempotent.
