# Login refresh outside the job sandbox

Status: Proposed 2026-11-29, revised after review round 1. Built in fleetd: the `login-refresh` child, the per-login slot with its windows, the hardened unit, the pre-start refresh that fails closed on a rejected login. Not run on a live box: the root cause rests on code reading, see Unverified. Amends 0123 (the refresh action and its acceptance rule). Builds on 0094, 0095 and 0116.

## Context

On the dev box in 0.6.35 a Login Job ended with `API Error: 401 OAuth access token has expired`, and two later Login Jobs ended with `Not logged in` after 75 to 115 ms. `claude` run directly as the box user on the same login worked.

A Login Job runs `claude` with `CLAUDE_CONFIG_DIR` set to the login directory itself, with no copy (`login_dir` in `runner.rs`, ADR-0095). The agent unit has `PrivateNetwork=yes` and reaches the network only through the job proxy, which allows `api.anthropic.com` alone (`MODEL_API_HOST`). The OAuth refresh request goes to another host, so no job can renew an expired access token. Every job that starts after the access token expired ends on a 401. A refresh by the box user writes `.credentials.json` with mode 0600, which the Job account in the login group cannot read, and `claude` then reports `Not logged in`.

The refresh of 0123 ran `claude auth status`. No source says that call renews a token. Its acceptance rule read `loginExpiresAt`, which is the end of the sign-in and does not move on a refresh, so the rule could not tell a refresh from none.

The login directory is `box:fleet-login` 2770, so a Job writes in it. Anything the box user runs with that directory as its config dir executes what the Job planted: `settings.json` hooks, `apiKeyHelper`, `env`, MCP servers and plugins. Review round 1 found that the first design ran `claude -p` there, unsandboxed, with open network and the whole logins root bound.

## Decision

- **One writer.** Only the box user refreshes a login, outside the job sandbox, where the network is open. A job never rotates the refresh token, because it cannot reach the endpoint. The job proxy stays at `api.anthropic.com`.
- **The child.** `fleetd login-refresh --dir <login> --claude-bin <bin> [--if-stale]` runs as the box user and prints one word: `refreshed`, `dead` or `transient`. It opens the login directory once with `O_NOFOLLOW`. Every file read goes through `openat` with `O_NOFOLLOW`, an `fstat` for a regular file owned by the caller, and a size cap.
- **Isolated config.** The child copies only `.credentials.json` into a fresh scratch directory (0700, new name per run, removed on every exit) and runs `claude -p ok --model haiku --max-turns 1 --output-format json` there with `HOME` and `CLAUDE_CONFIG_DIR` set to it, a cleared environment, `--tools ""`, `--disallowedTools "mcp__*"`, `--strict-mcp-config --mcp-config '{"mcpServers":{}}'` and `--settings '{"disableAllHooks":true}'`. The scratch directory holds no `settings.json`, so nothing planted in the login directory is read. The child runs `claude` in its own process group and kills the group after every outcome.
- **Copy back.** When the scratch credentials differ from the copy-in and the result is not `dead`, the child writes them to a temporary file in the login directory (`O_EXCL`, `O_NOFOLLOW`, mode 0640, `fchmod`, `fsync`) and renames it over `.credentials.json`. A rename replaces a planted link and never follows it. A refresh that rotated the token and then failed the request still copies back, because the old refresh token is consumed.
- **Mode.** `.credentials.json` is group readable (0640) and only the refresh writes it. After every outcome, a timeout included, the child opens the file with `O_NOFOLLOW`, checks `fstat`, and calls `fchmod` on the descriptor. No `find` and no `chmod` run in a shell. The Job account reads the file and does not rewrite it.
- **The unit.** Under systemd the parent starts the child as the transient unit `fleet-login-refresh@<name>` under `login_status_user`: `ProtectSystem=strict`, `ProtectHome=tmpfs`, `BindPaths` and `ReadWritePaths` of the one login directory (the logins root is not bound), `PrivateTmp=yes`, `RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX`, `ProtectKernelTunables=yes`, `ProtectKernelModules=yes`, `LockPersonality=yes`, `MemoryMax=512M`, `TasksMax=64`, `NoNewPrivileges=yes`, an empty capability set and `RuntimeMaxSec=90`. A box without systemd runs the child as a child of fleetd. The `oauth-token` pickup of 0094 does not apply: a setup-token login is never refreshed.
- **One slot per login.** The slot holds the run in flight, the last result and the forced refreshes of the last 10 minutes. A refresh is a spawned task that the slot owns. A caller waits on a watch channel, so cancelling a caller drops the receiver and never the run, and the next caller joins it. A caller that arrives while a run is in flight joins it, except a forced caller behind a pre-start run, which waits and then runs its own.
- **Windows.** A good pre-start result answers later pre-start calls for 5 minutes while the mtime of `.credentials.json` is unchanged. A failed pre-start result, `dead` or `transient`, answers every pre-start call for 60 seconds. `dead` also answers forced calls for 60 seconds. A forced refresh that finished within 30 seconds, or after the caller asked, answers a forced caller. At most 3 forced refreshes run per login in 10 minutes, counted per login and not per Job; the next forced call gets `dead`.
- **Result classes.** `Refresh::Refreshed`, `Refresh::Dead` and `Refresh::Transient`. `refreshed` needs exit 0, subtype `success`, `is_error` false and a null `api_error_status`. `dead` is `api_error_status` 401, the text `invalid_grant`, or an error result that starts with a known sign-in text. A timeout, a spawn failure, a missing `systemd-run`, a network error, a 5xx, output over the cap, a signal exit and a child that prints nothing known are `transient`.
- **Freshness.** `--if-stale` reads `claudeAiOauth.expiresAt` from the copied credentials and skips the request while the token has more than 10 minutes left. No token field is ever printed or logged. A value that does not parse counts as stale. The parent reads only the mtime of the file, to void its memo when the file changed.
- **Before launch.** A Login Job whose login is not a setup-token login runs `LoginRefresh::ensure` before its job directory is built, with the lease kept alive. `dead` fails the job with `ERR_LOGIN_EXPIRED` and no launch, and the warning names the login. `transient` launches as before and logs the login name.
- **After a 401.** `refresh` always asks for a request. A `transient` answer is tried once more, then the job fails with `ERR_REFRESH_UNAVAILABLE` (`login refresh unavailable, retry`). `dead` fails it with `ERR_LOGIN_EXPIRED`. A `refreshed` login relaunches with `--resume` as in 0123.
- **Process ownership.** `login::collect` kills the child's process group when its future is dropped, and the refresh unit guard stops the unit through `systemctl kill` and `stop` when the call is dropped before it finished.
- **Removed.** `StatusCall`, the `auth status` group fix, the `loginExpiresAt` acceptance rule and the one-hour memo of the first design.

## Shared group

All logins carry the same group, `fleet-login`. Per-login separation is the mount view of each Job (0095), which binds only that Job's login. A process that escapes the mount view can read every login the box holds. A per-login group would close this: one group per login, the Job unit gets only its own. Not built: it changes the wizard, `install.sh` and the group lookup of `login_access`.

## Alternatives rejected

- **Allow the OAuth host in the job proxy.** Jobs would rotate the refresh token. Two jobs on one login, or a job and the sweep, then race for a single-use token, and the loser clears the login. It also weakens the egress boundary of 0095.
- **A copy of the login per job.** Ruled out by the answer of 2026-11-21 in `docs/decisions.md`: a copy goes stale when the refresh token rotates.
- **Run `claude -p` in the login directory.** Round 1 showed it executes what a Job planted.
- **`--bare` for the request.** It never reads OAuth credentials.
- **Serialise Login Jobs per login.** The cap of 0116 already limits an `oauth` login to one Job. The slot covers the case where the owner forces a higher cap.
- **Keep `claude auth status` as the refresh.** Not known to renew a token.

## Unverified

Inferred, not part of the design: each item needs a probe on a live box.

1. The refresh request is blocked by the job proxy. It follows from the code, the live logs show two `api_retry` lines then a 401, and no log of the refused host was read.
2. `claude -p` renews an expired access token before the request. The direct run on the dev box succeeded, and that run may have refreshed.
3. Claude rewrites `.credentials.json` with mode 0600, in place or by rename. The mode fix covers both.
4. `--model haiku` is a valid alias on the pinned `claude`.
5. The shape of an auth failure under `--output-format json`: `api_error_status` 401, the exit code and the `invalid_grant` text. The researcher found the fields `type`, `subtype`, `is_error` and `api_error_status` in the docs, and the failure values in issue reports only.
6. The empty MCP config `{"mcpServers":{}}` and `--settings '{"disableAllHooks":true}'` are accepted. `--setting-sources ""` is not passed: the CLI documents `user`, `project` and `local` and the empty value is undocumented. The scratch directory holds no settings file, and managed policy settings load regardless.
7. `claudeAiOauth.expiresAt` is the access expiry in milliseconds. It comes from issue reports. A wrong name makes every call stale and costs one request.
8. No switch is known that disables `apiKeyHelper` or plugins. The scratch directory holds neither.
9. The box user can execute `/usr/local/bin/fleetd`, and `ProtectHome=tmpfs` with a `BindPaths` of the one login directory mounts it.
10. `fleetd` does not read the mtime of the file when it is not in the login group: the call then returns none and the memo falls back to the expiry check in the child.

## Consequences

- The first Login Job after a restart of fleetd, and one after the access token ran short, pays one Haiku request.
- A login the owner signed in again is picked up by the next refresh, since the child reads the directory.
- An access token that expires mid-job still ends in a 401 and the 0123 path.
- A rejected login fails a job in seconds, before a launch.
- Operators must sign in again a login whose refresh token a direct `claude` run consumed in another process. Fleet does not detect this beyond the `dead` result.
