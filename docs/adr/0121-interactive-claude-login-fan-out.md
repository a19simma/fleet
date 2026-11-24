# Interactive Claude login fan-out

Status: Proposed 2026-11-23, built and wired behind `FLEET_LOGIN_FANOUT` (default off): the server broker, the claim gate, `SetLoginMode` and `ListLoginFanout`, `fleet box logins set-mode` and `fleet box logins fanout status`, and the fleetd derive and install scripts. Not run on a live box: the one-managed-box-per-owner limit leaves the broker no target (see the open question). Builds on 0087, 0095, 0111, 0115 and 0116.

## Context

The owner opted in on 2026-11-23 to an interactive login fan-out behind `FLEET_LOGIN_FANOUT`, default off. fleetd on the login box derives an access-token-only credential from the real sign-in, and the server pipes one frame in memory to the owner's other boxes.

## Server broker

`FLEET_LOGIN_FANOUT` is `on` or `off` (default `off`) and needs `FLEET_BOX_SHELL`. With it off no scheduler runs and a login report with `fanout_mode` `INTERACTIVE_FANOUT` is refused with `FAILED_PRECONDITION` and the fixed text "interactive login fan-out is off".

- Tables: `login_fanout` (owner, login name, login box id, mode, expiry, derive failure count) and `login_fanout_target` (one row per box the credential reached, with its expiry). Migration 0072. No column holds the credential.
- A report with `INTERACTIVE_FANOUT` from an owner's managed box upserts the row and resets the failure count. `SETUP_TOKEN` deletes the row. `UNSPECIFIED` leaves it. An Own Box cannot be a source: the row keys a managed box id.
- The scheduler passes every 60 s. For each `ready` login in the mode whose login box is `ready`, it lists the owner's other `ready` boxes that have no target row or whose expiry is under 3 h away. If any exist it opens one `LoginDerive` session on the login box, then a `LoginInstall` session on each such box, and moves the one frame in memory. A session ends at 30 s.
- Sessions are server-initiated through the shell hub, with the box's one session slot and a `shell_session` row of client kind `fanout`. Only byte counts and the end reason are recorded.
- Derive protocol: the box sends one data frame of at most 4096 bytes, then ends with exit code 0. Install: the server sends one data frame and the box ends with exit code 0. Any other end, a second frame, an oversize frame, a missing `claudeAiOauth.expiresAt` or the 30 s limit is a failed session.
- Checks before a session opens: the fan-out row, the login box and the target share one owner, both boxes are `ready`, the target is not the login box. The session open repeats the owner and `ready` check under a row lock.
- Failure: two derive failures in a row mark the login `auth_failed` with the hint "login credential could not be derived, sign in again". A login box that is offline, paused or busy gives no push and no failure. A target that is offline or fails is skipped and retried on the next pass.

Open question: migration 0060 allows one live managed box per owner, and the shell relay serves managed boxes only. Until an owner can have a second shell-capable box, the broker finds no target and does nothing. The broker tests drop that index to exercise the target set.

Inferred, not part of the design: the frame is the Claude credentials JSON, and the broker reads only `claudeAiOauth.expiresAt` from it to record the expiry. `Broker::ensure_fresh` is the claim-time push: the claim gate starts it in a background task.

## Thresholds

| Threshold | Value | Where it acts |
|---|---|---|
| Push | 3 h | The scheduler pushes to a box whose token has less than 3 h left (`PUSH_BEFORE`). |
| Claim gate | 2 h 15 min | A box claims a Login Job of a login in fan-out mode only with at least 2 h 15 min left (`CLAIM_MARGIN`): the 2 h Job cap plus 15 min. |

An interactive access token lives 8 h, so a pushed token starts well above both.

## Claim gate

With `FLEET_LOGIN_FANOUT` on, the claim SQL skips a queued Job when its login is in `interactive_fanout` mode and the claiming box has no `login_fanout_target` row with an expiry at least 2 h 15 min away. With the flag off, or the login in `setup_token` mode, the predicate is true and the claim is unchanged. The login box has no target row, so it never claims a Login Job of its own fan-out login.

When a box asks for work and finds no Job, the server lists the owner's queued Jobs the gate held back for that box and writes one fixed reason into `jobs.queue_reason` (migration 0076, shown by `fleet status` as `queued:`; the claim clears it):

| Case | Reason | Action |
|---|---|---|
| The login box is `ready` | "waiting for a fresh login token to reach this box" | `Broker::ensure_fresh` runs in a background task, one at a time per login and box. The claim never waits on a session. |
| The login box is not `ready` and the margin is gone | "the login box is down and this box's login token is too old" | No push. The Job stays queued until the login box returns or another box holds a token with margin. |
| The claiming box is the login box | "the login box takes no jobs of a login in fan-out mode" | None. |

The Job stays `QUEUED` in all three cases: nothing is lost and a later poll retries. A claim-triggered derive that fails counts toward the two failures that mark the login `auth_failed`, like a scheduled one. The gate runs only on a poll that claimed nothing; the scheduler keeps tokens above the gate otherwise.

## Owner commands

- `SetLoginMode` (per-user token): the owner check (the login must be the caller's) comes first and a foreign or unknown login answers `NOT_FOUND`. `interactive-fanout` is refused with `FAILED_PRECONDITION` while the flag is off, and when the login is not bound to a live managed box. `setup-token` deletes the fan-out row.
- `ListLoginFanout` (per-user token): per login the mode, the login box, the expiry of the last derived credential and the failure count, and per box the expiry and the time of the last push. It reads the two tables only, so no token can reach the reply.
- CLI: `fleet box logins set-mode <name> --mode setup-token|interactive-fanout` and `fleet box logins fanout status`. Neither prints a token.

## Built so far

- `ShellLoginDerive` and `ShellLoginInstall` shell targets next to `ShellLoginToken`. The server validates `login` with `LoginName` and refuses `as_admin`. fleetd resolves both for the box user (L2) and runs `DERIVE_SCRIPT` or `INSTALL_SCRIPT` from `crates/fleetd/src/shell.rs`.
- `FanoutMode` (`SetupToken` default, `InteractiveFanout`) in fleet-core, carried as `ReportLoginRequest.fanout_mode`. The server broker reads it on a login report.
- `DerivedCredential` in fleet-core: one frame of 1 to `DERIVED_CREDENTIAL_MAX` (4096) bytes, wiped on drop, redacted Debug and Display. The broker wraps each derived frame in one.
- fleetd scripts (L2), run through the `ShellLoginDerive` and `ShellLoginInstall` targets: `DERIVE_SCRIPT` runs `claude auth status` with `CLAUDE_CONFIG_DIR` set to the login directory, then prints one `jq`-built line holding `accessToken`, `expiresAt`, `scopes` and `subscriptionType`, so `refreshToken` is dropped. It refuses a symlinked directory, a directory holding `oauth-token`, a missing `.credentials.json`, a missing token or expiry, and a line of 4096 bytes or more. `INSTALL_SCRIPT` refuses a symlinked directory and `oauth-token`, prints `FLEET-LOGIN-INSTALL-READY`, reads one line, accepts only the single key `claudeAiOauth` holding exactly those four keys, and writes `.credentials.json` and the sidecar `fanout-expires` (epoch milliseconds) through noclobber temp files and `mv` with mode 0660 in the setgid directory's group. Both need `jq` on the box; the sandbox image installs it. fleetd reads only the sidecar, never through a symlink, and reports it as `expires_at_ms` in the login report. An expiry at or before now reports `AuthFailed`.
- Unverified: whether `claude auth status` refreshes an expired access token while a refresh token is present. The derive script calls it first so that behaviour sits in one place.
- Inferred, not part of the design: the template build installs `jq` on boxes, and the sandbox image now does too.
