# Default login and idle status check

Status: Proposed 2026-11-21, amended by ADR-0116 and ADR-0118 (the `--no-login` flag is removed; a Job with no login is refused at release). Built and wired in the server, the CLI and fleetd, where `FLEETD_LOGINS_DIR` is set (only the own-box installer sets it, ADR-0094). Builds on ADR-0094 and ADR-0095. Amends ADR-0095 (the CLI no longer refuses several ready logins) and ADR-0094 (the sweep skips a login a Job is running on).

## Context

ADR-0095 made the CLI refuse a submit when the User has several ready logins and names none. The owner decided on 2026-11-21 that a Job naming no login goes to the User's least-used ready login (`docs/decisions.md`). The same decision log says idle logins get a scheduled in-box `claude auth status` check and that no prompt is sent. The reporter of ADR-0094 already sweeps every login every 30 minutes, including a login a Job is using.

## Decision

- **Ready.** A login is ready when its state is `ready` and its reported expiry is unset or in the future. `pending` and `auth_failed` logins and logins past their expiry are never defaulted. Inferred, not part of the design: the expiry test is stricter than the check of a named login at submit, which reads the state only, so a User can still name a login whose reported expiry has passed.
- **Least used.** Amended by ADR-0116: order by that number divided by the login's cap, a login in backoff last, then the rest as below. The earlier text: order the ready logins by the number of the User's Jobs on that login in state `QUEUED` or `RUNNING`, then by the creation time of the latest Job on the login with a login that no Job has used first, then by the age of the login row. The first is the default. The server computes it in one query (`Logins::default_login`) and `ListLogins` returns it as `default_login`. No client ranks logins.
- **One definition, every path that can default.** The CLI reads `default_login` from `ListLogins`. The web submit form calls `Logins::default_login` for the signed-in User. A path that names a login, or that has no User choice, does not default. The table lists every path that creates a Job.
- **No ready login.** The CLI refuses with the existing fixed text that names `--no-login` when logins exist and none is ready. A User with no login, and a server that answers `UNIMPLEMENTED`, submit with no login as before. The web form submits with no login in both cases, as before logins existed.
- **Idle status check.** fleetd keeps a `BusyLogins` count shared by the runner and the reporter. The runner holds a guard from the moment the login directory verifies until the Job's agent run ends. The sweep, full and fast, tests each login for a guard immediately before it verifies and checks it, and drops the result when a guard appeared during the check, so a login with a running Job, or one a Job takes mid-sweep, is not checked or reported that round. The next sweep after the Job ends checks it. No prompt is sent: the check stays `claude auth status`. A Job proves its login works while it runs, and the check no longer touches a directory a Job refreshes.
- **Cadence.** Unchanged: every 30 minutes for all idle logins, every 10 seconds for 30 minutes for a login not yet ready (ADR-0094).

## Submit paths

| Path | Names a login | Default |
|---|---|---|
| `fleet submit` (`SubmitJob` through the CLI) | `--login <name>` | `default_login` from `ListLogins`; `--no-login` skips |
| `SubmitJob` from a client that sends an empty `claude_login` | no | none: the server takes the empty field as "no login" so `--no-login` stays possible and an idempotent retry matches the stored Job |
| `fleet box setup` smoke Job | always, the login the wizard just made | not needed |
| Web submit form (`POST /submit`) | no field | the login of the User's Job already stored under the key, else `Logins::default_login` for the session User |
| `SubmitBatch` | no | none, not built: the batch insert has no login column and no User choice |
| CI fix Job (`ci_retry`) | no | none, not built: inheritance of the parent's login stays open (ADR-0095) |
| Judge Job | no | none: a server-created Job with no User choice |

## Alternatives rejected

- Default inside `SubmitJob`. An empty field already means `--no-login`, and a retry with the same key compares the stored login with the request. A server default would need a new request flag and a conflict rule.
- Round-robin by a counter. It needs state that survives a restart and ignores load.
- Rank by usage in the CLI. Each submit path would carry its own ranking.
- A prompt to prove the login works. It spends the User's quota and the check does not need it.

## Consequences

- The web submit looks up the Job the User already stored under the form key before it defaults. A repeat submit reuses that Job's login, so a Job that started between two submits of one form cannot move the default and cause a key conflict.
- A login with a long-running Job is not reported for the Job's length. A login that goes `auth_failed` during the Job stays `ready` on the server until the Job ends and the next sweep runs.
- The default counts Jobs the User submitted, not Jobs of one box, which equals the same set while a box has one owner.
