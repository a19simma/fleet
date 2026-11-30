# Job-account login probe

Status: Proposed 2026-11-30. Built in fleetd and the CLI: `fleetd login-probe`, the `fleet-login-probe@<name>` unit, the second stage of the login sweep and the `unreadable` refusal in `fleet box setup`. Not run on a live box, see Unverified. Amends 0094 (what `ready` proves) and 0133 (the `unreadable` state). Builds on 0095 and 0116.

## Context

The status check of 0094 runs `claude auth status` as the box user. A login can be `ready` while a Job fails: the job account reads the login through the group `fleet-login` and the Job mount view, and the box user does not. The `unreadable` state of 0133 closes one such gap, the file group and mode, but only as the box user sees it. `fleet box setup` proves a login today by running a real Job, about 10 s and $0.06 to $0.14.

## Decision

- **Two stages.** The sweep runs the check of 0094 as the box user. When that says `ready`, it runs a second check as the job account. The second check is `fleetd login-probe --dir <login>` in the transient unit `fleet-login-probe@<name>`. The unit has the uid and gid of `job_user`, the supplementary group `fleet-login`, and the sandbox properties of `fleet-agent@.service` that shape what the account can open: `ProtectSystem=strict`, `ProtectHome=tmpfs`, the bind of the logins root, `PrivateNetwork=yes`, `PrivateTmp=yes`, `ProtectProc=invisible`, an empty capability set, `NoNewPrivileges=yes`, `RestrictSUIDSGID=yes`, `LockPersonality=yes`, `MemoryMax=256M`, `TasksMax=64` and `RuntimeMaxSec=60`.
- **The probe.** `login_refresh::probe_access` opens the login directory with `O_NOFOLLOW`, opens `oauth-token` when it exists and `.credentials.json` through the directory descriptor with `O_NOFOLLOW`, accepts a regular file of any owner, reads the credentials up to the 64 KiB cap and checks the JSON holds a `claudeAiOauth` object. It changes no mode or owner, runs no `claude`, makes no request and prints nothing, so no field value reaches a log. Exit 0 is usable, exit 78 is a file the account cannot open or that is not a regular file, exit 79 is credentials that are no login.
- **Combining.** A login the box user finds `ready` becomes `unreadable` when the probe exits 78 or 79. A probe that ends any other way (a timeout, a spawn failure, a foreign exit) makes the login `unknown` and the sweep skips the report, as for any unknown check. A login that is not `ready` for the box user is not probed. Expiry is not judged by the probe: `loginExpiresAt` comes from the box-user check and the fan-out sidecar as before, and an expired access token is renewed by the pre-start refresh of 0133.
- **No new wire.** The state stays `LOGIN_STATE_UNREADABLE` (0133). The meaning widens to "the job account cannot read or load the login". No RPC, field or migration changes.
- **Without `job_user`.** A box with the direct launcher or no `job_user` runs no probe and logs one warning at start. Its `ready` keeps the meaning of 0094.
- **`fleet box setup`.** After the login step the wizard lists the logins and refuses with fixed text when the chosen login is `unreadable`, before it spends a smoke Job. The step prints nothing on success. The smoke Job keeps running by default, and `--no-smoke` skips it.

## What a ready login proves

A `ready` login of a box with `job_user` proves, as of the last sweep (up to 30 minutes old, `LOGIN_REPORT_PERIOD`; a login not yet ready is checked every 10 seconds for 30 minutes):

- the box user's `claude auth status` exits 0 and the sign-in is not past its expiry;
- the job account, with the Job group and mount view, reaches the login directory, opens the credentials file and the setup token, and the credentials hold a login.

It does not prove:

- a refresh token that the provider revoked or rotated away. Only a real request sees it. The pre-start refresh and the 401 path of 0133 catch it;
- the model API, the job proxy allowlist, plan limits, tool installs or forge access;
- that `claude` run as the job account accepts the file. The probe runs no `claude`.

A full proof needs the smoke Job.

## Alternatives

- **A `CheckLogin` RPC for an on-demand check.** The server has no command channel to a box, and a push design is larger than this problem. Rejected.
- **A new state or a `job_checked_at` field.** It needs a migration and a change to the gate in submit, claim and default login for little gain over reusing `unreadable`. Rejected.
- **Run `claude auth status` in the job unit.** Inferred, not part of the design: `auth status` may need the network, and the unit has `PrivateNetwork=yes`. A failure there would make every login `unreadable`. The probe leaves `claude` to the box-user stage. Rejected.
- **Drop the smoke Job.** The probe cannot see a revoked token. Rejected.

## Unverified

1. The unit starts under `ProtectSystem=strict` and an empty capability set, and `fleet-job` can execute `/usr/local/bin/fleetd`.
2. The bind of the logins root gives the probe the same view as a Job.
3. A Job group member that is not `box` opens the credentials file mode 0640 in a 3770 directory.
4. The probe runs on the dev box and reports `ready` for a login a Job can use.

## Consequences

- A Job on a login the job account cannot use is refused at submit, not after 0.1 s.
- A sweep of an idle login starts one more transient unit.
- A box without `job_user` gains nothing.
