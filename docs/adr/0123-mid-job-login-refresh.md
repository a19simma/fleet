# Mid-job login refresh

Status: Proposed 2026-11-24. Built and wired in fleetd (slice 1): `auth_signal.rs`, the `AWAITING_REFRESH` phase, the relaunch in the runner, the local refresher over `claude auth status`. Not built: the server RPC `RefreshLogin` (slice 2). Not run against a real `claude`: four behaviours below are unverified. Builds on 0095, 0112, 0115, 0116 and 0121; the slice 2 seam reuses the 0121 derive and install.

## Context

A Job whose Claude access token expired and could not be refreshed by the headless `claude -p` ends on a 401 and dies (ADR-0112). An interactive OAuth login carries a refresh token, and the headless path often fails to use it (anthropics/claude-code issues 31095, 50743, 81937). The fix goes to that path: refresh the login and continue the Job, with no workaround in the prompt. fleetd is the credential proxy, so no credential reaches the agent (ADR-0095); the refresh runs on the box as the login user.

## Decision

- **Signal.** `auth_signal::classify` reads one agent stdout line of a non-judge Claude Job. A JSON object with `type` `result`, `is_error` true and `api_error_status` 401 is `Unauthorized`. With no integer `api_error_status`, a `result` text that starts with `Login expired`, `OAuth token has expired`, `OAuth session expired and could not be refreshed` or `API Error: 401` is the fallback. A `system` line with `subtype` `api_retry` and `error` `authentication_failed` is a hint and never acts. Tool output, assistant prose and file contents sit inside other line types or string values, so they never match.
- **Act at run end.** The process ends, the runner reaps it, and only a failed exit with an `Unauthorized` line acts. The phase becomes `AWAITING_REFRESH` (no new `JobState`), a report announces it, and the lease renews through `keep_alive` while the refresh runs. A refreshed login relaunches `claude -p <resume prompt> --resume <session>` in the same runner stream, so job id, `seq`, lease, busy-login hold and deadline carry over. The session is the latest `system/init` id, falling back to the first id the stream saw.
- **Caps.** `--max-turns` and `--max-budget-usd` of the first launch shrink by the summed `num_turns` and `total_cost_usd` of every `result` line. A cap already reached ends the Job with the max-turns or budget error. `RESUME_COUNTERS_CUMULATIVE` switches to unchanged caps.
- **Local refresh.** `StatusRefresh` runs `claude auth status` through the `StatusRunner` of ADR-0094. It accepts only a ready login whose `loginExpiresAt` is at least 10 minutes ahead and later than the last accepted expiry of that login in this process. The `LoginRefresh` trait is the seam: slice 2 adds an implementation that calls a server RPC `RefreshLogin` reusing the 0121 derive and install.
- **Limits.** At most 2 refreshes per Job, then `login expired again after the refresh limit`. A dead login fails the Job with `ERR_LOGIN_EXPIRED` (`login expired and could not be refreshed`), is not requeued, and the `auth_failed` limit observation of the 401 line rides on the terminal report, which the server records on the login (ADR-0116). A successful refresh drops that observation. A setup-token login (a file `oauth-token` in the login directory, ADR-0115) that gets a 401 fails with `login token expired, store a new token` and is never refreshed. A box with no refresher, or a Job with no login directory, ends as before.
- **Phase.** `PHASE_AWAITING_REFRESH` sits beside `PHASE_AWAITING_INPUT` in the runner.

## Unverified

Inferred, not part of the design: each item below is an assumption of the code, one line to change, and needs a probe with a real credential.

1. `claude auth status` refreshes an expired access token when a refresh token exists. If not, replace `StatusRefresh` behind `LoginRefresh`.
2. `claude -p --resume <session>` continues the session and keeps its id. If a resume writes a new id, the next `system/init` line carries it and the runner already follows it.
3. Turns and cost reported by a resumed run are not cumulative. If they are, set `RESUME_COUNTERS_CUMULATIVE` to true.
4. A transcript that ends in a dangling `tool_use` resumes. If not, the relaunched run exits non-zero and the Job fails with the ordinary exit error.
5. Also unverified: the `error` field name of the `api_retry` line, exit status 1 on a 401 `result`, and `loginExpiresAt` in epoch milliseconds.

## Consequences

- Nothing here ends in `AWAITING_REFRESH` on the server: the phase is a report string.
- The `claude auth status` baseline for "later than before" is per process. The first refresh after a fleetd restart checks only the 10 minute floor.
