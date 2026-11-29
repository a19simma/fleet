# Login refresh outside the job sandbox

Status: Proposed 2026-11-29. Built in fleetd: the refresh call, the per-login lock, the refresh before launch and the group fix. Not run on a live box: the root cause rests on code reading, see Unverified. Amends 0123 (the refresh action and its acceptance rule) and 0094 (the status unit script). Builds on 0095 and 0116.

## Context

On the dev box in 0.6.35 a Login Job ended with `API Error: 401 OAuth access token has expired`, and two later Login Jobs ended with `Not logged in` after 75 to 115 ms. `claude` run directly as the box user on the same login worked.

A Login Job runs `claude` with `CLAUDE_CONFIG_DIR` set to the login directory itself, with no copy (`login_dir` in `runner.rs`, ADR-0095). The agent unit has `PrivateNetwork=yes` and reaches the network only through the job proxy, which allows `api.anthropic.com` alone (`MODEL_API_HOST`). The OAuth refresh request goes to another host, so no job can renew an expired access token. Every job that starts after the access token expired ends on a 401. A refresh by the box user writes `.credentials.json` with mode 0600, which the Job account in the login group cannot read, and `claude` then reports `Not logged in`.

The refresh of 0123 ran `claude auth status`. No source says that call renews a token. Its acceptance rule read `loginExpiresAt`, which is the end of the sign-in and does not move on a refresh, so the rule could not tell a refresh from none.

## Decision

- **One writer.** Only the box user refreshes a login, outside the job sandbox, where the network is open. A job never rotates the refresh token, because it cannot reach the endpoint. The job proxy stays at `api.anthropic.com`.
- **The call.** `StatusCall::Refresh` runs `claude -p ok --model haiku --max-turns 1 --output-format json` through the status runner of 0094: the transient unit `fleet-login-refresh@<name>` under `login_status_user`, or a child of fleetd on a box without systemd. It is the only call known to renew a token. It counts as a refresh when the exit code is 0 and the JSON result has `is_error` false.
- **One lock per login.** `StatusRefresh` holds a tokio mutex per login name. A caller waits for the running refresh. The mutex also holds the time of the last good refresh.
- **Before launch.** A Login Job whose login is not a setup-token login runs `LoginRefresh::ensure` before its job directory is built, with the lease kept alive. `ensure` skips the call when the last good refresh is less than `FRESH_FOR` (1 hour) old. A failed refresh before launch is logged and does not stop the job: the access token may still be valid, and a 401 takes the path of 0123.
- **After a 401.** The path of 0123 stays: `refresh` always runs the call, the job relaunches with `--resume`. A dead login fails the job with `ERR_LOGIN_EXPIRED`.
- **Group fix.** The status unit script runs the call as a child, then opens the regular files and directories of the login directory top level that the caller owns to the group (`chmod g+rwX`), as the setup wizard does. It applies to `auth status` too. The Job account reads and rewrites the file afterwards. `find -type` does not follow a link a Job planted in the shared directory. Inferred, not part of the design: the gap between `find` and `chmod` leaves a swap race that the wizard idiom has too.
- **Removed.** The `loginExpiresAt` acceptance rule (`accepted`, `MIN_ACCESS_LIFE`) and the per-process expiry map. A refresh is judged by the answer to the request.

## Alternatives rejected

- **Allow the OAuth host in the job proxy.** Jobs would rotate the refresh token. Two jobs on one login, or a job and the sweep, then race for a single-use token, and the loser clears the login. It also weakens the egress boundary of 0095.
- **A copy of the login per job.** Ruled out by the answer of 2026-11-21 in `docs/decisions.md`: a copy goes stale when the refresh token rotates.
- **Serialise Login Jobs per login.** The cap of 0116 already limits an `oauth` login to one Job. The lock covers the case where the owner forces a higher cap.
- **Keep `claude auth status` as the refresh.** Not known to renew a token.

## Unverified

Inferred, not part of the design: each item needs a probe on a live box.

1. The refresh request is blocked by the job proxy. It follows from the code, the live logs show two `api_retry` lines then a 401, and no log of the refused host was read.
2. `claude -p` renews an expired access token before the request. The direct run on the dev box succeeded, and that run may have refreshed.
3. Claude writes `.credentials.json` with mode 0600 by rename, so the group fix is needed. The wizard relies on the same fact.
4. `--model haiku` is a valid alias on the pinned `claude`.
5. The unit `RuntimeMaxSec` of 120 seconds and the client limit of 90 seconds cover one request.

## Consequences

- The first Login Job after a restart of fleetd, and one a hour after the last, pays one Haiku request.
- A login the owner signed in again is picked up by the next refresh, since the call reads the directory.
- An access token that expires mid-job still ends in a 401 and the 0123 path.
- Operators must sign in again a login whose refresh token a direct `claude` run consumed in another process. Fleet does not detect this beyond the dead-login failure.
