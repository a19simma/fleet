# Box shell

Status: Proposed 2026-11-20, nothing built. Phase 1 builds none of it. Amended 2026-11-20 by the Phase 2 decisions: the web terminal is dropped, the shell gains a Job target (ADR-0095, ADR-0096) and an admin view, and a Job-target shell runs as the Job's uid. Amends ADR-0087 (shell mode). Builds on ADR-0016, ADR-0088 and ADR-0092.

## Context

systemd as PID 1 breaks `kubectl exec` in the guest, and a server that dials into a box inverts the pull-only rule of ADR-0016. ADR-0087 designed an outbound PTY relay for a login terminal only.

## Decision

- A **Box shell** is an interactive PTY session in a User's Managed Box, relayed by the server over a gRPC stream that fleetd opened outbound. The server never connects to a box and holds no `pods/exec`.
- The shell is a general shell. Only the box owner may open it. An admin may open a shell in any box only with an explicit `--as-admin` flag, and the audit row records `admin_override` and `client_kind`. The admin view of `ListShellTargets` lists every box (ADR-0096).
- A shell has one of two targets. A box target opens in the User's home. A Job target opens in the workdir of one running Job. `fleet exec` chooses the target (ADR-0096) and the Job target follows the Job routing of ADR-0095.
- The shell is disabled until the egress rules of ADR-0092 exist. This is a gate on enabling it, not on building it.
- Clients: the `fleet` CLI over a gRPC bidirectional stream with the User's API token. There is no web terminal: it left the plan with the Phase 2 decisions (ADR-0087). Browser clients are not designed.
- fleetd spawns the shell in its own transient unit, never as `fleetd` or root. A box-target shell runs as the `user` uid. A Job-target shell runs as that Job's uid (ADR-0031), so it reads and writes the files the Job owns. This replaces the earlier rule that the shell uid differs from the Job uid.
- Caps: frame size, rate, one session per box, 15 minute idle limit, hard limit set at build time, every read bounded by `take(cap + 1)`, a fixed error string with no client value.
- Audit records session details only: who, box, start, end, end reason, byte counts, client kind. The server never stores keystrokes or output.
- An open shell counts as activity, so a box with a shell does not scale away. After the idle limit ends the session, the idle grace of ADR-0088 applies.
- The Claude login of ADR-0087 runs in this shell. The `fleet box setup` wizard starts `claude` in it and the User signs in in their own browser. Credentials never pass through the server.

## Consequences

- Each User gets interactive compute and egress in their box. ADR-0092 is the box-level ceiling.
- Without keystroke recording there is no forensic replay.
- The shell can read whatever the User's Jobs leave in the box.
- A Job-target shell holds the Job's uid, which has group read on the login directory (ADR-0087). The shell owner is the Job owner, so no other principal gains access.
