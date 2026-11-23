# Box-local Claude setup token

Status: Proposed 2026-11-23. Built and wired in the CLI, the server relay and fleetd, where the box shell is enabled. Not run on a live box: the PTY echo behaviour of the real `systemd-run --pty` unit, `claude auth status` with `CLAUDE_CODE_OAUTH_TOKEN` set, and the read of `oauth-token` through the `fleet-agent@` unit are built to the plan and unverified. Amends 0087 (setup tokens are no longer out of scope when they stay on the box) and 0095 (a box-local setup token is now an option next to the shared login directory). Builds on 0090, 0094, 0096 and 0112. Amended by 0116: a token login runs three Jobs at once by default.

## Context

ADR-0087 bars the server from collecting `claude setup-token` tokens, and ADR-0095 rejected a box-local setup token in favour of the shared login directory. The owner now wants `fleet box setup` to accept a long-lived token instead of the interactive Claude sign-in. The user keeps tokens in fnox and runs the CLI through `fnox exec`, so the token is in the CLI's environment. The server must still never hold it.

## Decision

- **One new relay target.** `ShellTarget` gains `LoginToken{login}` (proto `ShellLoginToken`) next to `BoxHome` and `Job`, on the existing `OpenShell` and `ServeShell` streams. `Open::parse` validates `login` once with `LoginName` and refuses an invalid name, or the `as_admin` override, with the fixed `SHELL_OPEN_INVALID` text. The `shell_session` row uses `target_kind = 'box'`, so no migration. The relay copies frames and keeps no byte of them: no column, no log line, no queue.
- **fleetd runs a fixed script.** For `LoginToken`, fleetd parses the name again with `LoginName` and starts `/bin/sh -c <TOKEN_SCRIPT> sh <login>` as the box user in the box home. The script sets `umask 007`, creates `$HOME/.claude-logins/$1` with `install -d -m 2770`, runs `stty -echo`, prints `FLEET-LOGIN-TOKEN-READY`, reads one line with `read -r` and checks it against `[A-Za-z0-9_-]` and writes it with the `echo` builtin to a fresh `noclobber` file in the directory that `mv` renames over `oauth-token`, so a symlink planted by a group member is replaced and never followed. It refuses a login directory that is a symlink. The token is never an argument. The file ends mode 0660, owned by the box user, with group `fleet-login` through the setgid root, and the directory ends mode 2770, so `login::verify` (ADR-0095) accepts it.
- **The CLI sends one frame after the marker.** `fleet box setup --login <name>` takes `--token-env <VAR>` or `--token-stdin`, mutually exclusive, both requiring `--login`. The CLI opens the `LoginToken` shell, drops all output until the marker, sends the token and a newline as one data frame, and drops all output after it. A hidden `--token <X>` always refuses with fixed text, and `--token-stdin` on a terminal refuses. `SetupToken` validates once (non-empty, at most 512 bytes, `[A-Za-z0-9_-]`) and prints as `SetupToken(..)`. It never goes through `Scrub`.
- **The wizard stores instead of signing in.** In step 2, when a token is given and the login is not `ready`, the wizard calls `ShellApi::store_token` instead of `sign_in`, then waits for `ready` as before. A named login that is already `ready` gets the token stored too, with a note, so a fresh token can replace an expired one. A smoke Job that fails with an expired token ends with fixed text when a token was given, because a stored token cannot be refreshed by a sign-in.
- **Pickup in a shell wrapper.** The runner (`claude_spec`, Login Jobs only) and the status unit (`SystemdStatus::argv`, and the local status path) start `claude` through `/bin/sh -c '[ -r "$CLAUDE_CONFIG_DIR/oauth-token" ] && CLAUDE_CODE_OAUTH_TOKEN=$(cat "$CLAUDE_CONFIG_DIR/oauth-token") && export CLAUDE_CODE_OAUTH_TOKEN; exec "$@"' sh claude ...`. The shell reads the file. fleetd never opens it, never writes the value to the `env` file or `spec.json`, and keeps the runner's strip of `CLAUDE_CODE_OAUTH_TOKEN` from the base env.
- **Decided inside the design.** `--token-stdin` is offered. No expiry sidecar: the 401 retry of ADR-0112 covers expiry. A token login counts toward `MAX_LOGINS_PER_USER`. A login may hold both `oauth-token` and `.credentials.json`; the token wins and the CLI prints a one-line note.

## Alternatives rejected

- **A server-side token store.** Bars invariant (c) of ADR-0087.
- **The token as an argument of the box script.** It would show in `ps` and in the unit's command line.
- **fleetd reads the file and injects the value.** It would put the token in the `env` file and `spec.json`, and make fleetd open a file the box user writes.
- **A new RPC that carries the token.** It would make the server parse and hold a credential field. The relay carries opaque bytes.

## Consequences

- The relay carries the token in server memory in transit, in one data frame. The server stores and logs nothing of it, and a hub test with a canary checks the session tables and the log output.
- An agent process in a Login Job shares the box user's uid and reads `oauth-token` and the exported variable, as it reads `.credentials.json` today (ADR-0024 Known limit). The token is hidden from other uids only.
- A box that holds the token file runs every Login Job under the token, until the user deletes the file. Opening the `LoginToken` shell marks the login a `token` login in the server, which sets its default cap of parallel Jobs to 3 (ADR-0116).
- Claude does not refresh a setup token. Expiry ends in a failed smoke Job and a fixed refusal.

## Inferred, not part of the design:

- Every member of group `fleet-login` can replace or delete `oauth-token`, because the directory has no sticky bit. All logins share that group (ADR-0095), so a Job on one login can plant a token in another. Accepted, as with `.credentials.json` today.
- The hidden `--token` flag receives the value on argv before it refuses. The refusal stops it from being used, and does not stop the value reaching `ps` or shell history of a user who typed it.

- Terms risk, accepted by the owner: the relay carrying the token through server memory may count as "intermediate Claude.ai credentials or session tokens" (requirements.md question 1 covers the sign-in code, question 5a covers this path). The design keeps the token off disk and out of logs on the server. Anthropic has not answered, and the risk is not resolved.
- The ready marker arrives before the token is sent because `stty -echo` runs first. A PTY that echoes input before `stty` ran would echo the line; the CLI drops all output after the marker, so the user never sees it, and the relay still carries it.
- systemd expands specifiers (`%s`) and some `$` forms in a unit command line. Both scripts avoid `%` and `$$` for that reason. Whether `systemd-run` passes the remaining `$` forms (`$1`, `$HOME`, `"$@"`) through unchanged is unverified on a live host.
- `claude auth status` reports a token login as logged in when `CLAUDE_CODE_OAUTH_TOKEN` is set. Not run on a live box.
