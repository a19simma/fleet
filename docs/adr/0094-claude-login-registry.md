# Claude login registry

Status: Proposed 2026-11-20, login row amended by ADR-0116 (`login_auth`, `max_jobs`, `limited_until`). Built, not wired: the `FleetLogins` RPCs, the `claude_login` migration (`0063`), the fleetd reporter (`login.rs`) and `fleet box logins` exist. fleetd reports only when `FLEETD_LOGINS_DIR` names an absolute logins root, and only the own-box installer sets it (ADR-0105), so a managed box still reports no login. The status check unit and the shared login directory are built where `FLEETD_LOGINS_DIR` is set. The unit directives are shipped (`ProtectHome=tmpfs` with a bind of `/home/user/.claude-logins` in `fleetd-systemd.service` and `fleet-agent@.service`, `deploy/boxes/README.md`) and passed `systemd-analyze verify` only: no live host ran them. Job routing to a login is built and wired (ADR-0095), but a login Job runs only where `FLEETD_LOGINS_DIR` is set, so it is also not wired on a deployed managed box. Builds on ADR-0040, ADR-0087, ADR-0090 and ADR-0091. Amended by ADR-0105 and ADR-0112.

## Context

ADR-0087 puts each Claude login in `~/.claude-logins/<name>/` on the User's home and bars Fleet from storing any Claude token. The server still needs to know which logins exist, so that submit can check a `--login` name, the cap of five holds, and `fleet box logins` can list them. The registry holds facts about a login and none of its contents.

## Decision

- **A resident credential.** Kind `claude_login`, shape `resident`: one row per login with name, state, created and last-checked times, and `loginExpiresAt` when fleetd reports it. The `ciphertext` column is null, under the CHECK of ADR-0087 that ties it to the shape. No secret, no file bytes, no token is stored.
- **Names are path segments.** A name matches `[a-z0-9-]{1,32}`. `LoginName` in `fleet-core` is the only constructor and it is fallible. It refuses empty, over 32 bytes, `/`, `..`, NUL, uppercase and non-ASCII. The CLI and the server both build it from the wire string at the boundary and pass the type on.
- **The server is the authority on the cap.** `MAX_LOGINS_PER_USER = 5` lives in `fleet-core`. The create takes `FOR UPDATE` on the owner's `users` row, counts that owner's logins and refuses the sixth with a fixed text. A name collision is refused with a distinct fixed text.
- **fleetd reports, the server records.** After the User signs in, fleetd verifies the login directory (ADR-0095), runs `claude auth status` with `CLAUDE_CONFIG_DIR` set to it, as the box user in a transient unit (see Status check unit), and calls `ReportLogin` with the exit result and `loginExpiresAt`. fleetd never opens `.credentials.json`, and no server code reads it. Exit 1 or an expiry in the past marks the login `auth_failed`. A transient network error leaves the state as it was (ADR-0087). fleetd sweeps every idle login every 30 minutes (a login a Job is running on is skipped, ADR-0100), and checks a login that is not yet ready every 10 seconds for 30 minutes after its directory first appears, so a finished sign-in reaches the server in seconds. Unverified: the exit codes of `claude auth status` and its output shape come from no captured run. Inferred, not part of the design: `claude auth status` writes files in its config directory (anthropics/claude-code issue 105093: https://github.com/anthropics/claude-code/issues/105093) and may run `apiKeyHelper` (issue 97770: https://github.com/anthropics/claude-code/issues/97770). fleetd opens no file in the login directory itself, but the `claude` it runs does.
- **Status check unit.** `claude auth status` runs in a transient unit `fleet-login-status@<name>.service`, started with `systemd-run --wait --pipe --collect`. The unit carries `ProtectSystem=strict`, `ProtectHome=tmpfs`, a bind of the logins root, `NoNewPrivileges=yes`, an empty `CapabilityBoundingSet=`, `KillMode=control-group`, `RuntimeMaxSec=60`, the uid in `login_status_user` (default the box user) and `SupplementaryGroups` of the login group. fleetd refuses uid 0 and its own uid at startup and then disables login reports. On the client timeout fleetd runs `systemctl kill --kill-whom=all` and `systemctl stop` on the unit. A box without the systemd launcher runs the check as a child of fleetd, as before. Unverified: whether a Claude refresh renames a new file in with mode 0600, which third-party reports say (hive PR 17678). If so, a file last written by a Job is unreadable to the box user and the check can misreport. Switching `login_status_user` to the Job account is the fix if a live-host `strace` confirms it. Also unverified: that `systemd-run --uid` loads the supplementary groups and that `--wait` returns the exit code of `claude auth status` (the fallback is `systemctl show -p ExecMainStatus`), and the polkit rule for `fleet-login-status@` in the draft `deploy/polkit/60-fleet-shell.rules.draft`, which is not installed.
- **States.** `ready` and `auth_failed` come from ADR-0087. Inferred, not part of the design: a `pending` state covers the time between the wizard naming a login and the first successful report.
- **Owner binding.** `ReportLogin` accepts only the box token of the box's owner. A token of another User's box is refused and the row stays unchanged.
- **Listing.** `ListLogins` and `fleet box logins` print name, state, expiry and, after ADR-0112, the Jobs running now and the Jobs, tokens and estimated cost of the last 24 hours. Every printed server field goes through `Scrub`.
- **Report rules.** Inferred, not part of the design: a report for an existing name updates state, check time and expiry. A `pending` report for an existing name is refused as a name collision. A `ready` or `auth_failed` report for a new name creates the row, subject to the cap. The row lives in `credentials` with `host = 'claude'` and the name in `label`. `ListCredentials` skips `claude_login` rows. Pool membership of a login (ADR-0086) is not built.
- **Removal.** Removing a login removes the row. `fleet box logins remove` deletes the directory on every ready managed box that holds the login, then the row, and keeps the row when a box cannot delete (ADR-0112, amended 2026-11-28). A sweep also removes a row whose directory is gone (ADR-0112).

## Alternatives rejected

- Store the credentials file encrypted on the server. Anthropic's docs bar a service from collecting or storing the credentials (ADR-0087).
- No registry, with the box as the only record. The server cannot validate `--login` at submit, enforce the cap, or show state without asking a box that may be down.
- Enforce the cap in fleetd. A modified fleetd would skip it, and the server must refuse the sixth login itself.
- A login row per box. Each User has one box, so the owner row is the right key.

## Consequences

- A User signs in again in the Box shell when a login goes `auth_failed`. There is no automatic repair of a dead refresh token (ADR-0087).
- Losing the home volume loses every login directory. The next full sweep removes the rows (ADR-0112).
- The grep acceptance for the server crate is: no read of `.credentials.json`.

## Amendment 2026-11-22 (ADR-0105)

Own boxes report logins the same way. Whether the registry gates on the `sbx-` class in code is unverified (ADR-0105).

## Amendment 2026-11-23 (ADR-0112)

`SyncLogins` removes a `ready` or `auth_failed` row whose directory fleetd did not find. `RemoveLogin` and `fleet box logins remove` delete the login directory on its boxes and then the row on request. `ListLogins` carries usage figures per login.
