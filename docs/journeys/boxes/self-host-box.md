# Journey: host your own box and run a Job on it

Status: stub. Nothing is built; the own-box RPCs answer `UNIMPLEMENTED`. Stage: alpha (docs/features.md).

- **User**: a signed-in fleet User with a Linux machine that runs systemd.
- **Critical**: no. It serves Users who bring their own hardware.
- **Features spanned**: own-boxes, claude-logins, job routing.
- **Journey test**: not written. It lands with the Wave 1 lanes.

## Steps

| # | User does | User sees |
|---|---|---|
| 1 | Runs `fleet box own add` | A one-time enrol code, valid 15 minutes, and the install command |
| 2 | Runs the install command on their machine | fleetd starts and exchanges the code; the box is named own-<n> |
| 3 | Signs in to `claude` on the machine | The login shows ready |
| 4 | Submits a Job | The Job runs on the own box and never on another User's box |
| 5 | Removes the box | The token is revoked and the box leaves the list |

## Readiness review

| Item | Answer |
|---|---|
| Failure modes | Code expired or used; machine offline (Job stays queued); token stolen (7 day life, clone detection) |
| Rollback | The owner removes the box; the anonymous paths can be dropped from the const array |
| Probe and SLO | None while alpha |
