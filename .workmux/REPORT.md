# Report: fleet box logins remove deletes login files (round 4: verify fix)

## Design
- `RemoveLoginRequest { name, confirm, force }`. Without `confirm` the server refuses with `INVALID_ARGUMENT`. `dry_run` and `planned` are reserved.
- The plan is its own read-only RPC `PlanLoginRemoval(name)`, listed in `READ_RPCS`. The CLI calls it first. An old server answers `UNIMPLEMENTED` and the CLI refuses with "server too old, upgrade" before any `RemoveLogin` call, so nothing changes. The CLI sends `confirm = true` only with `--yes`.
- Durable `removing` state: `credentials.login_removing_at` and `login_removing_boxes` (migration 0084). Set in one transaction (row `FOR UPDATE`, active-job check inside) before any box is touched; fan-out rows deleted in the same transaction.
- While removing: enqueue returns `LoginNotReady`, claim skips the login, fan-out upsert/due/authorise/gated skip it, `report_login` leaves the row unchanged.
- Per-box deletes run concurrently (4 at a time), 30 s limit each.
- Kept boxes (unreachable, shell off, Own Box, lost/stopped): row stays in `removing`, pending boxes persisted; a re-run retries only those. Failure with the row kept clears the state.
- `--force` (needs `--yes`; server rejects force without confirm) removes the row and prints that files stay on unreachable boxes. A sweep may re-list a login whose files still exist.
- Errors: late Active is ABORTED, storage error after deletes is DATA_LOSS; the CLI text says files may already be deleted.
- After removal the CLI prints: revoke the token at the provider; deleting files is not a secure erase; per-box backups remain until purged.

## Verify fix (round 4)
- 12 `login_remove` sqlx tests failed on `fingerprint` NOT NULL: the test fixture `login` inserted a `credentials` row without it. The fixture now sets `fingerprint = ''`, the value `Logins` writes.
- `every_rpc_in_the_proto_is_classified` failed: `("FleetLogins", "PlanLoginRemoval:scoped")` is now in `CLASSIFIED` and the RPC has a row in ADR-0042.
- Ran against a throwaway Postgres 17 container (removed afterwards): all 2965 fleet-server tests pass, including the 12 fixed tests, `the_box_limit_outlasts_the_session_limit` and the classification test. fmt and clippy `-D warnings` are clean.
- The sqlx tests of round 3 therefore now ran for the first time; the migration, advisory lock and `MARK` merge SQL are exercised by them. Still unverified: a live box, and the fleet-cli and fleetd Postgres-backed tests (`mise run verify` was not run).

## Review round 2 fixes
| # | Finding | Fix | Test |
|---|---|---|---|
| 1 | new CLI plans through `RemoveLogin`, a real removal on an old server | `PlanLoginRemoval` RPC, `UNIMPLEMENTED` refuses | cli `remove_against_an_old_server_refuses_before_any_removal_call`; server `planning_a_removal_lists_the_boxes_and_changes_nothing`, `a_removal_without_confirm_is_refused_and_changes_nothing` |
| 2 | `BOX_LIMIT` = `SESSION_LIMIT` cancels `run_internal` early | `BOX_LIMIT` = `SESSION_LIMIT` + 5 s | `the_box_limit_outlasts_the_session_limit` |
| 3 | `lost` box pends forever | `lost` dropped like `gone`, `failed_start` | `a_lost_box_is_dropped_and_does_not_pend` |
| 4 | `SyncLogins` deletes a removing row | `login_removing_at IS NULL` guard in `SYNC` | `a_sync_keeps_a_removing_login_and_its_pending_boxes` |
| 5 | concurrent confirms | transaction-scoped advisory lock per user and login for the whole run, `ABORTED` when held; `MARK` merges pending lists in SQL | `a_second_removal_of_the_same_login_is_refused_while_one_runs` |
| 6 | `CLEAR` leaves pending boxes | `CLEAR` also sets `login_removing_boxes = '{}'` | assertion in the late-job test |
| 7 | pend error fails a forced removal | the error is logged and the row delete follows when it will run | none: needs a store fault injected between two statements |
| 8 | SEC-005 claim race | `begin` recounts active jobs after the mark commits and clears on a hit. Claim code read: it takes no row lock, but a claim only turns a QUEUED Job into RUNNING, and the first count already refuses any QUEUED or RUNNING Job; submit takes `FOR SHARE`. The recount covers a Job requeued between the count and the commit | none: needs a Job injected between commit and recount |
| 9 | SEC-006 own-prefix by name | Own Box resolved through `own_box` of the same owner; an `own-` name without a row is dropped | `an_own_box_keeps_its_files_until_force_removes_the_row`, `an_own_prefixed_name_without_an_own_box_row_is_dropped` |

Other deleters of a login row: `Logins::remove` has no caller outside tests and stays unguarded. The generic `DeleteCredential` tombstones or deletes only kinds that `CredentialKind` knows, which excludes `claude_login`; tombstoning applies to GitHub App rows only.

An old CLI against this server is now refused with `INVALID_ARGUMENT` instead of printing "removed" with nothing deleted. The earlier known limit is gone.

## Audit
No audit table fits per-box outcomes (`credential_audit` has only put/delete). Each box outcome is logged at warn with user id, login, box name and error class.

## Tests
| Test | Result |
|---|---|
| fleet-cli `box_logins`, `submit_platform` (24, incl. old-server refusal before any removal call) | pass |
| fleet-server lib, non-DB filter (6: box limit, client-open refusal, RPC classification) | pass |
| fleetd (2582 pass, 2 skipped, 5 fail) | 2 fail on `DATABASE_URL`; 3 fail because this sandbox has no `kill` binary (`bg_command` x2, `runner::a_setsid_descendant...`); fleetd changed only by a trait stub |
| doc tests | 0 tests, pass |
| fleet-server `login_remove` (10 sqlx: happy, active job, late job, partial then re-run, remover None, Own Box force, lost box, hung box, plan, unreachable) | not run, needs DATABASE_URL |
| fleet-server `login_rpc`, `login_jobs` (plan without confirm, force without confirm, force with kept box, submit refused, claim skipped) | not run, needs DATABASE_URL |
| fmt, clippy `-D warnings` | clean |

## Known limits
- SEC-003 (plan hash binding plan to confirm): skipped.
- SEC-004 (busybox `rm` behaviour): skipped.
- A live box is unverified. The Postgres-backed fleet-cli and fleetd tests did not run here.
- The private-pattern scan has one hit that predates this work, in the fleet-proto envelope_convert test.

## Decided
- Warn log in place of an audit row.
- Pending boxes stored on the row so a re-run survives the fan-out delete.
- `clear` keeps the pending list; deletes are idempotent.
