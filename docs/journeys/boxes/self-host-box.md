# Journey: host your own box and run a Job on it

Status: built end to end (server, CLI, fleetd client and installer). Stage: alpha (docs/features.md).

- **User**: a signed-in fleet User with a Linux machine that runs systemd.
- **Critical**: no. It serves Users who bring their own hardware.
- **Features spanned**: own-boxes, claude-logins, job routing.
- **Journey test**: `journey_the_own_box_enrols_claims_an_owner_job_renews_and_stops_when_revoked` in `crates/fleetd/tests/it/own_box.rs`. It covers the fleetd half against a fake server: enrol, claim an owner job, renew at half life, stop on revocation. The server half is covered by `crates/fleet-server/tests/it/own_box.rs`. No test drives both halves together, and the install command `fleet box own add` prints is still the placeholder `fleetd enrol-own`, not `install.sh --enrol`. The installer is checked by `deploy/box/test-install.sh`, not on a live host.

## Steps

| # | User does | User sees |
|---|---|---|
| 1 | Runs `fleet box own add` | A one-time enrol code, valid 15 minutes, and the install command |
| 2 | Runs `install.sh --enrol <code> --server-url <url>` on their machine | fleetd starts, exchanges the code and stores its token; the box is named own-<n> |
| 3 | Signs in to `claude` as the installer prints | The login shows ready in `fleet box logins` |
| 4 | Submits a Job | The Job runs on the own box and never on another User's box |
| 5 | Removes the box | The token is revoked and the box leaves the list |

## Readiness review

| Item | Answer |
|---|---|
| Failure modes | Code expired or used; machine offline (Job stays queued); token stolen (7 day life, clone detection) |
| Rollback | The owner removes the box; the anonymous paths can be dropped from the const array |
| Probe and SLO | None while alpha |
