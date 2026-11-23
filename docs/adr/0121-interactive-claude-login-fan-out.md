# Interactive Claude login fan-out

Status: Draft 2026-11-23, stub. Types, wire arms and the fleetd scripts: `ShellTarget::LoginDerive` and `LoginInstall`, `FanoutMode`, `DerivedCredential`. No server path pipes a frame yet and the flag does not exist. Builds on 0087, 0095 and 0115.

## Context

Inferred, not part of the design: this stub records the number. The decision text lands with the fan-out lanes.

The owner opted in on 2026-11-23 to an interactive login fan-out behind `FLEET_LOGIN_FANOUT`, default off. fleetd on the login box derives an access-token-only credential from the real sign-in, and the server pipes one frame in memory to the owner's other boxes.

## Built so far

- `ShellLoginDerive` and `ShellLoginInstall` shell targets next to `ShellLoginToken`. The server validates `login` with `LoginName` and refuses `as_admin`. fleetd resolves both for the box user (L2) and runs `DERIVE_SCRIPT` or `INSTALL_SCRIPT` from `crates/fleetd/src/shell.rs`.
- `FanoutMode` (`SetupToken` default, `InteractiveFanout`) in fleet-core, carried as `ReportLoginRequest.fanout_mode`. Nothing reads it yet.
- `DerivedCredential` in fleet-core: one frame of 1 to `DERIVED_CREDENTIAL_MAX` (4096) bytes, wiped on drop, redacted Debug and Display. Nothing builds one yet.
- fleetd scripts (L2), built, not wired: `DERIVE_SCRIPT` runs `claude auth status` with `CLAUDE_CONFIG_DIR` set to the login directory, then prints one `jq`-built line holding `accessToken`, `expiresAt`, `scopes` and `subscriptionType`, so `refreshToken` is dropped. It refuses a symlinked directory, a directory holding `oauth-token`, a missing `.credentials.json`, a missing token or expiry, and a line of 4096 bytes or more. `INSTALL_SCRIPT` refuses a symlinked directory and `oauth-token`, prints `FLEET-LOGIN-INSTALL-READY`, reads one line, accepts only the single key `claudeAiOauth` holding exactly those four keys, and writes `.credentials.json` and the sidecar `fanout-expires` (epoch milliseconds) through noclobber temp files and `mv` with mode 0660 in the setgid directory's group. Both need `jq` on the box; the sandbox image installs it. fleetd reads only the sidecar, never through a symlink, and reports it as `expires_at_ms` in the login report. An expiry at or before now reports `AuthFailed`.
- Unverified: whether `claude auth status` refreshes an expired access token while a refresh token is present. The derive script calls it first so that behaviour sits in one place.
- Inferred, not part of the design: the template build installs `jq` on boxes, and the sandbox image now does too.
