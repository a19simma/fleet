# Per-login job cap

Status: Proposed 2026-11-23. Built and wired in the server: the migration `0071`, the claim gate, the backoff after a limit hit, `SetLoginCap`, the new `ClaudeLoginInfo` fields and the default login ranking. Not built: the `fleet` command and web control for `SetLoginCap`, fleetd reporting `login_auth` (the field exists, fleetd sends `UNSPECIFIED`), and the fleetd side of parallel Jobs (ADR-0109). Not run on a live host. Amends 0095 ("no gate, no lock" on a login), 0094 (the login row gains three columns), 0100 (the default login ranks load over cap) and 0115 (a token login runs three Jobs at once). Builds on 0086 and 0087.

## Context

The owner wants one Claude login to run several Jobs in parallel on the same credentials. ADR-0095 states that many Jobs per login run with no gate and no lock, and that holds only because fleetd runs one Job at a time per box. A fleetd that runs Jobs in parallel (ADR-0109) with no server gate lets one login run as many Jobs as the User queues. Before this ADR `CLAIM_JOB` checked owner, login ownership and box binding, and nothing about the load on the login.

## Decision

- **Three columns on the login row.** `credentials.login_auth` (`token` or `oauth`), `credentials.max_jobs` (`smallint`, 1 to 8, null for the default) and `credentials.limited_until` (`timestamptz`), all null for any kind other than `claude_login` (a CHECK). Migration `0071` sets `login_auth = 'oauth'` on every existing login row.
- **Caps.** The default cap is 3 for a `token` login and 1 for an `oauth` login. The hard maximum is `MAX_LOGIN_JOBS` (8) in fleet-core, with `DEFAULT_TOKEN_LOGIN_JOBS` and `DEFAULT_OAUTH_LOGIN_JOBS` beside it. The SQL function `login_cap(auth, max_jobs)` holds the same two defaults and every query reads the cap through it. A test compares the function to the constants.
- **How a login becomes `token`.** A `ReportLogin` request carries `login_auth`. `UNSPECIFIED` creates the row as `oauth` and leaves an existing row unchanged. Opening a `LoginToken` shell target (ADR-0115) for a login the caller owns marks that login `token` in the same transaction as the session row. A login registered by a report with no `login_auth` stays `oauth`.
- **`SetLoginCap(name, max_jobs, force)`.** A per-user token, the caller's own login only: another User's name answers `NOT_FOUND` with the fixed `login not found`. `max_jobs` outside 1 to 8 is `INVALID_ARGUMENT`. A value above 1 on an `oauth` login is `FAILED_PRECONDITION` with a fixed text unless `force` is set. The row is locked `FOR UPDATE` for the auth read and the write. The RPC is a session write RPC and needs a CSRF token.
- **Claim gate.** `claim_job_for` with a per-Box token first locks the owner's live login rows `FOR UPDATE` in id order, then runs the claim statement. The statement skips a queued Login Job whose login has `RUNNING` Jobs at or above the cap, or whose `limited_until` lies after the store clock now, and takes the next eligible Job by `created_at`. Two claimers of one User queue on the lock, so the second sees the first one's committed `RUNNING` row. A static box token claims no Login Job and takes no lock. Another User's box never claims a Login Job (ADR-0095).
- **Backoff after a limit hit.** A Login Job that reports `FAILED` with error class `credential_limit` and an `exhausted` limit observation of any kind, with no cancel requested, sets `limited_until` on its login and goes back to `QUEUED` with `not_before` at that time. The time is the latest future `reset_at` of the exhausted observations, else 5 minutes doubled once per earlier requeue of the Job, never more than `MAX_EXHAUSTED_WAIT` after now and never earlier than a `limited_until` already stored. A Job past `MAX_CREDENTIAL_REQUEUES` requeues stays `FAILED` with `credential limits exhausted`, and the login stays limited. The pool steps of ADR-0086 do not run for a Login Job, which draws no pool credential.
- **Default login.** `Logins::default_login` orders the ready logins by the queued and running Job count divided by the cap, a login in backoff last, then the oldest latest Job, then the oldest row. This replaces the plain count of ADR-0100.
- **Proto.** `ClaudeLoginInfo` gains `max_jobs` (effective cap), `running_jobs` (filled by `ListLogins`, zero in a `ReportLogin` or `SetLoginCap` reply), `login_auth` and `limited_until_ms` (set only while in the future). `ReportLoginRequest` gains `login_auth`. `LoginAuth` is a new enum.
- **Credential path.** This change reads, stores and emits no credential value. The only credential path it touches is the one ADR-0115 built: the setup token reaches the `claude` process through the login wrapper's environment. That stays as the one known exception, and the credential proxy design (a separate architect task) removes it. This ADR does not extend it.

## Alternatives rejected

- **A cap in fleetd alone.** A box-local limit does not bound a login that runs on several boxes of one User, and a fleetd change with no server gate allows unbounded Jobs per login.
- **Late binding of Jobs to logins.** Choosing the login at claim time spreads load best and moves the login choice, the box binding and the Job pins to claim. Not built. The ranking at submit time covers the common case.
- **Raising the cap on an `oauth` login by default.** An interactive login refreshes its own token. Several Jobs refreshing one token is the unverified clash of ADR-0087. The force flag keeps the choice with the owner.
- **A per-login lock file in fleetd.** Serialises Jobs, which is the limit this ADR lifts.
- **One cap column that is not null.** A login that flips from `oauth` to `token` would keep its old default and could not tell a chosen 1 from the default.

## Consequences

- Each claim by a per-Box token takes row locks on at most `MAX_LOGINS_PER_USER` rows of one User, so one User's claims run one at a time and a `ReportLogin` for that User waits for a claim in flight.
- A login registered before `0071` is `oauth` with cap 1, including a login that holds a setup token. It becomes `token` when the owner opens `fleet box setup --login <name> --token-env VAR` again or when fleetd reports `login_auth`.
- Lowering a cap below the running count stops new claims and leaves running Jobs alone.
- A limit hit on one Job limits the whole login. Its other running Jobs finish or fail on their own reports.
- A queued Login Job whose login row was removed passes the gate and runs with no cap, because the gate blocks only on a live row. Failing closed would leave such a Job queued forever.
- Opening a `LoginToken` shell marks the login at open, before a token is stored, and only when the row exists. A login first reported after the shell opened stays `oauth` until fleetd reports `login_auth`. Nothing sets a login back to `oauth`.
- An explicit `max_jobs` is never cleared, so a login set to 1 keeps 1 after it becomes a token login.
- A reset time in a limit observation can hold a login back for up to `MAX_EXHAUSTED_WAIT` and nothing clears it short of removing the login.
- `limited_until` is judged by the store clock in the claim and by the database clock in the displayed value and the default login ranking. They differ only under clock skew.

## Inferred, not part of the design:

- The doubling backoff counts requeues of one Job. Two Jobs of one login that hit a limit together set one `limited_until` (the later of the two), and each requeues once.
- Whether Anthropic counts parallel Jobs on one subscription as "ordinary, individual usage" is unanswered. It is asked as requirements.md question 3a. Cap 3 ships before the answer under the owner's route B decision (ADR-0087, amended 2026-11-27 by ADR-0131: restoring a login backup into a second box adds another holder of the same token, which this cap does not count).
- Parallel refresh of one setup token is unaffected, because Claude does not refresh a setup token. Parallel refresh of an `oauth` login is the reason for cap 1 there, and its behaviour stays unverified.
