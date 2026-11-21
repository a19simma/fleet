# Claude login registry

Status: Proposed 2026-11-20. Built, not wired: the `FleetLogins` RPCs, the `claude_login` migration (`0063`), the fleetd reporter (`login.rs`) and `fleet box logins` exist. fleetd reports only when `FLEETD_LOGINS_DIR` names an absolute logins root, and no image sets it yet, so no runtime path reports a login. Blocked on a systemd box while `deploy/fleetd-systemd.service` sets `ProtectHome=yes` and the logins root is under `/home` (`deploy/boxes/README.md`). Job routing to a login is built and wired (ADR-0095), but a login Job runs only where `FLEETD_LOGINS_DIR` is set, so it is also not wired on a deployed box. Builds on ADR-0040, ADR-0087, ADR-0090 and ADR-0091.

## Context

ADR-0087 puts each Claude login in `~/.claude-logins/<name>/` on the User's home and bars Fleet from storing any Claude token. The server still needs to know which logins exist, so that submit can check a `--login` name, the cap of five holds, and `fleet box logins` can list them. The registry holds facts about a login and none of its contents.

## Decision

- **A resident credential.** Kind `claude_login`, shape `resident`: one row per login with name, state, created and last-checked times, and `loginExpiresAt` when fleetd reports it. The `ciphertext` column is null, under the CHECK of ADR-0087 that ties it to the shape. No secret, no file bytes, no token is stored.
- **Names are path segments.** A name matches `[a-z0-9-]{1,32}`. `LoginName` in `fleet-core` is the only constructor and it is fallible. It refuses empty, over 32 bytes, `/`, `..`, NUL, uppercase and non-ASCII. The CLI and the server both build it from the wire string at the boundary and pass the type on.
- **The server is the authority on the cap.** `MAX_LOGINS_PER_USER = 5` lives in `fleet-core`. The create takes `FOR UPDATE` on the owner's `users` row, counts that owner's logins and refuses the sixth with a fixed text. A name collision is refused with a distinct fixed text.
- **fleetd reports, the server records.** After the User signs in, fleetd runs `claude auth status` with `CLAUDE_CONFIG_DIR` set to the login directory and calls `ReportLogin` with the exit result and `loginExpiresAt`. fleetd never opens `.credentials.json`, and no server code reads it. Exit 1 or an expiry in the past marks the login `auth_failed`. A transient network error leaves the state as it was (ADR-0087). fleetd sweeps every login every 30 minutes, and checks a login that is not yet ready every 10 seconds for 30 minutes after its directory first appears, so a finished sign-in reaches the server in seconds. Unverified: the exit codes of `claude auth status` and its output shape come from no captured run. Inferred, not part of the design: `claude auth status` writes files in its config directory (anthropics/claude-code issue 105093: https://github.com/anthropics/claude-code/issues/105093) and may run `apiKeyHelper` (issue 97770: https://github.com/anthropics/claude-code/issues/97770). fleetd opens no file in the login directory itself, but the `claude` it runs does.
- **States.** `ready` and `auth_failed` come from ADR-0087. Inferred, not part of the design: a `pending` state covers the time between the wizard naming a login and the first successful report.
- **Owner binding.** `ReportLogin` accepts only the box token of the box's owner. A token of another User's box is refused and the row stays unchanged.
- **Listing.** `ListLogins` and `fleet box logins` print name, state and expiry. Every printed server field goes through `Scrub`.
- **Report rules.** Inferred, not part of the design: a report for an existing name updates state, check time and expiry. A `pending` report for an existing name is refused as a name collision. A `ready` or `auth_failed` report for a new name creates the row, subject to the cap. The row lives in `credentials` with `host = 'claude'` and the name in `label`. `ListCredentials` skips `claude_login` rows. Pool membership of a login (ADR-0086) is not built.
- **Removal.** Removing a login removes the row. Removing the directory is a Box shell action by the User. Inferred, not part of the design: Phase 2 builds no `fleet box logins remove`.

## Alternatives rejected

- Store the credentials file encrypted on the server. Anthropic's docs bar a service from collecting or storing the credentials (ADR-0087).
- No registry, with the box as the only record. The server cannot validate `--login` at submit, enforce the cap, or show state without asking a box that may be down.
- Enforce the cap in fleetd. A modified fleetd would skip it, and the server must refuse the sixth login itself.
- A login row per box. Each User has one box, so the owner row is the right key.

## Consequences

- A User signs in again in the Box shell when a login goes `auth_failed`. There is no automatic repair of a dead refresh token (ADR-0087).
- Losing the home volume loses every login directory while the rows remain, until the next status check marks them `auth_failed` (ADR-0091).
- The grep acceptance for the server crate is: no read of `.credentials.json`.
