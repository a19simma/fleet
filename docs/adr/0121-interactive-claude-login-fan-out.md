# Interactive Claude login fan-out

Status: Draft 2026-11-23, stub. Types and wire arms only: `ShellTarget::LoginDerive` and `LoginInstall`, `FanoutMode`, `DerivedCredential`, all refused or unused at runtime. Builds on 0087, 0095 and 0115.

## Context

Inferred, not part of the design: this stub records the number. The decision text lands with the fan-out lanes.

The owner opted in on 2026-11-23 to an interactive login fan-out behind `FLEET_LOGIN_FANOUT`, default off. fleetd on the login box derives an access-token-only credential from the real sign-in, and the server pipes one frame in memory to the owner's other boxes.

## Built so far

- `ShellLoginDerive` and `ShellLoginInstall` shell targets next to `ShellLoginToken`. The server validates `login` with `LoginName` and refuses `as_admin`. fleetd resolves neither, so the shell ends `Refused`.
- `FanoutMode` (`SetupToken` default, `InteractiveFanout`) in fleet-core, carried as `ReportLoginRequest.fanout_mode`. Nothing reads it yet.
- `DerivedCredential` in fleet-core: one frame of 1 to `DERIVED_CREDENTIAL_MAX` (4096) bytes, wiped on drop, redacted Debug and Display. Nothing builds one yet.
