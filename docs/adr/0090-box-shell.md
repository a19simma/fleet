# Box shell

Status: Proposed 2026-11-20, amended 2026-11-27 by ADR-0131 (credentials and the server). Built, gated off. The server relay (`service/shell.rs`, `shell_session` table, `FLEET_BOX_SHELL`), fleetd's `ServeShell` loop (started in managed mode, ends a Job-target shell when the Job ends) and the clients `fleet exec` (ADR-0096) and the `fleet box setup` wizard are built and have runtime callers. `FLEET_BOX_SHELL` defaults to off and the egress floor probe (`deploy/boxes/probe-egress.sh`, ADR-0092) has not run, so no deployed server serves the shell. The journey test turns the flag on against fakes. Amended 2026-11-20 by the Phase 2 decisions: the web terminal is dropped, the shell gains a Job target (ADR-0095, ADR-0096) and an admin view, and a Job-target shell runs as the configured job account. Amended 2026-11-21 by review: the account comes from the `job_user` key, not from the owner of the Job directory. Amends ADR-0087 (shell mode). Builds on ADR-0016, ADR-0088 and ADR-0092. Amended by ADR-0105.

## Context

systemd as PID 1 breaks `kubectl exec` in the guest, and a server that dials into a box inverts the pull-only rule of ADR-0016. ADR-0087 designed an outbound PTY relay for a login terminal only.

## Decision

- A **Box shell** is an interactive PTY session in a User's Managed Box, relayed by the server over a gRPC stream that fleetd opened outbound. The server never connects to a box and holds no `pods/exec`.
- The shell is a general shell. Only the box owner may open it. An admin may open a shell in any box only with an explicit `--as-admin` flag, and the audit row records `admin_override` and `client_kind`. The admin view of `ListShellTargets` lists every box (ADR-0096).
- A shell has one of two targets. A box target opens in the User's home. A Job target opens in the workdir of one running Job. `fleet exec` chooses the target (ADR-0096) and the Job target follows the Job routing of ADR-0095.
- The shell is disabled until the egress rules of ADR-0092 exist. This is a gate on enabling it, not on building it.
- Clients: the `fleet` CLI over a gRPC bidirectional stream with the User's API token. There is no web terminal: it left the plan with the Phase 2 decisions (ADR-0087). Browser clients are not designed.
- fleetd spawns the shell in its own transient unit, never as `fleetd` or root. A box-target shell runs as the `user` uid. A Job-target shell runs as the job account named by `job_user` (default unset, so every Job target is refused), with that account's uid and primary gid, so it reads and writes the files the Job's uid owns (ADR-0031). The owner of the Job directory is `fleetd` and is never used. fleetd refuses uid 0 and its own uid, and refuses a Job directory that is a symlink, a non-directory or has a dot or non-alphanumeric id. This replaces the earlier rule that the shell uid differs from the Job uid.
- Caps: frame size, rate, a per-User open rate (20 per minute, never refunded), a per-User and a global cap on streams that await their first frame (both answer `RESOURCE_EXHAUSTED` with one fixed text), one session per box, 15 minute idle limit, hard limit set at build time, every read bounded by `take(cap + 1)`, a fixed error string with no client value.
- A refused open writes a `shell_session` row with end reason `REFUSED` when the box exists and the caller is not its owner and not an admin using the flag, or uses the flag without being an admin. The row holds the box id and the validated `client_kind`, never the client-supplied box name. `ListShellTargets` with `as_admin` writes an `admin_audit` row with action `shell_targets_list` (migration 0066). The server reads the caller's `is_admin` from the user row under `FOR SHARE`, not from the token, and an admin-override session re-reads it on a timer (30 seconds) and ends with `REFUSED` once the User is demoted. Inferred, not part of the design: the box row is also read `FOR SHARE`, so a box change waits for the open transaction.
- Audit records session details only: who, box, start, end, end reason, byte counts, client kind. The server never stores keystrokes or output.
- An open shell counts as activity and binds the pause deadline: while a shell is open the box does not pause (ADR-0111).
- The Claude login of ADR-0087 runs in this shell. The `fleet box setup` wizard starts `claude` in it and the User signs in in their own browser. Credentials never pass through the server in the shell (amended 2026-11-27 by ADR-0131: the encrypted box backup stores the login files on the server, outside the shell relay).

## Server relay wire contract

- `FLEET_BOX_SHELL=on` turns the relay on and needs `FLEET_BOXES_IMAGE`. While it is off every `FleetBoxShell` RPC answers `FAILED_PRECONDITION`.
- One `ServeShell` stream serves one session. fleetd opens it with its per-Box token and sends `ready` first within the pairing expiry (60 s). The server checks that the token's user owns the box and that the box is `ready`. The stream then waits for a client. When a session pairs, the server sends `start`, relays `data` and `resize`, and ends with `close`. On `resize` fleetd sets the PTY size and sends `SIGWINCH` to the launcher process, because the PTY is not that process's controlling terminal and the kernel raises no signal. fleetd opens a new stream for the next session.
- `OpenShell`: the first client frame is `open`. The server validates it once, authorises the owner, claims the box's one session slot, writes the `shell_session` row, and waits up to the pairing expiry for a `ServeShell` stream. It sends `opened` when it has sent `start` to fleetd. fleetd sends no acknowledgement.
- A session ends with one `ended` frame to the client and a `close` frame to fleetd. The reasons are `EXITED` (fleetd sent `ended`; its `exit_code` is relayed), `CLIENT_CLOSED`, `IDLE`, `HARD_LIMIT`, `BOX_GONE`, `PAIRING_EXPIRED` and `REFUSED` (oversize data frame, client frame rate over the cap, a malformed or repeated `open`). A box-side `ended` with reason `IDLE` or `HARD_LIMIT` keeps that reason in the audit row. The relay keeps one pending frame per direction and sends through `reserve`, so one direction's blocked send does not stall the other, and the idle deadline moves on activity in either direction. The hard limit reports `HARD_LIMIT` even when the idle deadline is later. The server records a `server_stopped` end for every session row still open when it starts, before the listeners bind, retries a failed end write up to three times with a short backoff, and bounds the final `ended` send. A box offer leaves the hub when its relay stream closes.
- Data frames over `SHELL_FRAME_MAX` from either side end the session. The decoder limit is `SHELL_FRAME_MAX` plus 4096 bytes of framing. Limits are injected through `ShellLimits`; the server default is the `fleet-core` constants, 60 s pairing and 200 client frames per second.
- The `shell_session` row holds user, box, target kind, Job id, `client_kind`, `admin_override`, start, end, end reason and the two byte counts. `admin_override` is true when the caller does not own the box. A row is closed once and never deleted.
- A Job-target `open` is accepted only for a `RUNNING` Job of the box owner on that box. The server checks at open only and does not watch the Job afterwards. fleetd ends the shell when the Job ends (ADR-0096, built). fleetd does not re-check ownership.

## Consequences

- Each User gets interactive compute and egress in their box. ADR-0092 is the box-level ceiling.
- Without keystroke recording there is no forensic replay.
- The shell can read whatever the User's Jobs leave in the box.
- A Job-target shell holds the job account's uid. The job account is a member of `fleet-login`, so the shell reads and writes the login directories (ADR-0095). The shell owner is the Job owner, so no other principal gains access.

## Amendment 2026-11-22 (ADR-0105)

The shell does not extend to own boxes in alpha (ADR-0105).

## Amendment 2026-11-22 (ADR-0111)

An open shell means the box has no pause deadline (ADR-0111).
