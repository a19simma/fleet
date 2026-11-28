# Login sync, removal and usage

Status: Proposed 2026-11-23. Built and wired where fleetd has `FLEETD_LOGINS_DIR` (the own-box installer): `SyncLogins`, `RemoveLogin`, the usage fields of `ListLogins`, `fleet box logins remove` and the expired-token retry in `fleet box setup`. Amends 0094. Builds on 0095 and 0100. Amended 2026-11-28: `RemoveLogin` deletes the login directory on the boxes (see Remove).

## Context

A login row stayed `ready` after the login directory was deleted by hand, because fleetd reports only the directories it finds (ADR-0094). `claude auth status` exits 0 for a login whose OAuth access token expired and could not refresh, so a smoke job failed with `API Error: 401 OAuth access token has expired` while the row read `ready`. No command removed a row, and `fleet box setup --login <name>` skipped the sign-in of a login that counted as ready. Users also had no view of how much each login is used.

## Decision

- **State follows the files.** A new RPC `SyncLogins(names)` on `FleetLogins`, per-Box token. After each full sweep (every 30 minutes, ADR-0094) fleetd sends the names of every directory under the logins root that passes `LoginName`. The server deletes the caller's `claude_login` rows that are `ready` or `auth_failed`, absent from the list, and bound to the reporting box. Every box, Managed or Own, matches only its own rows, since a user holds up to three Managed Boxes (ADR-0119) and one box's sweep says nothing about another's directory. `ReportLogin` still lets a Managed Box take over a row bound to another Managed Box. A `pending` row stays, because its directory does not exist until the sign-in starts. A row bound to an Own Box other than the caller stays. The fast watch does not sync. fleetd sends nothing when the root cannot be listed or holds more than `MAX_LOGIN_SYNC_NAMES` (64) directories, so a failed or cut listing removes nothing. The server refuses a longer list.
- **Hard delete.** The row is deleted. `RemoveLogin` also deletes a tombstoned row, so a user can clear a tombstone on their own login. A tombstoned row blocks the name for a later report (ADR-0094 report rules), and a login row has no `credential_use` history that a delete would orphan. A new sign-in under the same name creates a fresh row.
- **Remove.** A new RPC `RemoveLogin(name, dry_run)`, per-user token, deletes the caller's login: the directory on every box that holds it, the fan-out state, then the row. A name the caller does not hold, whether unknown or another user's, returns `NOT_FOUND` with one fixed text, so the answer does not tell a user whether another user has that name. `RemoveLogin` is a session write RPC and needs a CSRF token. Amended 2026-11-28, after a removed login left `~/.claude-logins/<name>` behind and `fleet box setup` took the stale files for a sign-in:
  - **Boxes.** The login box named in the row plus every managed box with a `login_fanout_target` row. The server opens one server-initiated `LoginRemove` shell session on each ready managed box, over the relay and session slot of ADR-0121, with a `shell_session` row of client kind `fanout`. A client that opens that target is refused. fleetd runs the fixed `REMOVE_SCRIPT` as the box user, not the typed `rm -rf` the first design rejected: it needs no terminal and no user shell, and the box user owns the directory, so the read-only mount of ADR-0095 does not apply. The script refuses a name with a slash or a leading dot, a login directory that is a symlink and a directory the box user does not own (the owner rule of the sweep). `rm -rf` unlinks a symlink inside the directory and never follows it. A missing directory is success.
  - **Refusals.** A login with a queued or running Job returns `FAILED_PRECONDITION` and touches nothing, and the row delete repeats that check. A name that fails `LoginName` is `INVALID_ARGUMENT`.
  - **Unreachable box.** An Own Box (no relay), a box that is not `ready`, a busy box, a failed session or an off Box shell leaves that box's files. The server then keeps the row, the fan-out state and the cached status and returns the boxes in `kept`. The row stays because a removed row would return with the next sweep while the directory exists, and the user sees which box to fix. Boxes in `gone` or `failed_start` hold no files and are skipped. A repeat run is safe, since a deleted directory counts as success.
  - **Confirmation.** `dry_run` returns the holding boxes and changes nothing. `fleet box logins remove <name>` prints them and refuses without `--yes`, as `fleet box backup purge` does.
  - **Backups.** The server does not touch them. A box backup is one CMS-encrypted archive of every login of the box (ADR-0131), so the server cannot cut one login out of it. The command prints a pointer to `fleet box backup list`, and `fleet box backup purge` deletes the archives.
- **Usage columns.** `ClaudeLoginInfo` gains `active_jobs`, `jobs_24h`, `tokens_24h` and `cost_24h_usd`, filled by `ListLogins` only. They come from `jobs` (state, `created_at`, `claude_login`) joined to `job_summary` (`tokens_in` plus `tokens_out`, `cost_est_usd`) for the last 24 hours. Cache tokens are left out because they dwarf the rest. The cost is the telemetry estimate. `fleet box logins` prints them after the four existing columns.
- **Expired token in setup.** `fleet box setup` signs in again for a login the server reports `auth_failed` (ADR-0094) and says so. When the smoke Job fails with `OAuth access token has expired` in its error or progress text, setup says the token expired and, on a terminal, asks to sign in again. On yes it opens the sign-in shell and submits the smoke Job once more. Without a terminal or on no it ends with fixed text. The sign-in wait that skips a ready login does not apply here, because the row is `ready`.

## Alternatives rejected

- Report absence through `ReportLogin` with a new state. fleetd does not know which rows the server holds and would need a `ListLogins` call with a user token it does not have.
- A server-side sweep that marks rows with no recent report. A box that is off would lose its rows.
- Tombstone on remove. See Hard delete.
- Type `rm -rf` into the box shell from `remove`. Replaced 2026-11-28 by the server-initiated `LoginRemove` script above, since the stale directory caused real failures.

## Not built

- Claude plan-limit usage (what `/usage` shows). Anthropic documents it only in the statusline input JSON of a running session (`rate_limits.five_hour.used_percentage`, https://code.claude.com/docs/en/statusline). Other routes (`rate_limit_event.unifiedWindows` in `stream-json`, `GET /api/oauth/usage`, `anthropic-ratelimit-unified-*` headers) are undocumented and reverse-engineered, and each costs a model turn or is rate limited. Unverified: none was run here.
- A readiness probe that makes a real API call. `claude auth status` reports stored state and `loginExpiresAt` (https://code.claude.com/docs/en/cli-reference), and issue 95822 and issue 108871 in anthropics/claude-code report `loggedIn: true` with a dead token. A probe would spend a model turn per login per sweep. Follow-up.

## Consequences

- Deleting a login directory by hand removes the row within 30 minutes, with no manual step.
- Inferred, not part of the design: an empty but listable logins root, such as a replaced home volume, removes every `ready` and `auth_failed` row bound to that box. ADR-0094 left those rows until a status check failed them.
- A queued Job that names a removed login stays queued, as it does for any missing login (ADR-0095).
