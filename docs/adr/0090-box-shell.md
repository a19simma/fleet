# Box shell

Status: Proposed 2026-11-20, nothing built. Phase 1 builds none of it. Amends ADR-0087 (shell mode). Builds on ADR-0016, ADR-0088 and ADR-0092.

## Context

systemd as PID 1 breaks `kubectl exec` in the guest, and a server that dials into a box inverts the pull-only rule of ADR-0016. ADR-0087 designed an outbound PTY relay for a login terminal only.

## Decision

- A **Box shell** is an interactive PTY session in a User's Managed Box, relayed by the server over a gRPC stream that fleetd opened outbound. The server never connects to a box and holds no `pods/exec`.
- The shell is a general shell. Only the box owner may open it. An admin override is audited.
- The shell is disabled until the egress rules of ADR-0092 exist. This is a gate on enabling it, not on building it.
- Clients: the `fleet` CLI over a gRPC bidirectional stream with the User's API token, and a web terminal over a WebSocket (session cookie, CSRF token, Origin check) after a designer spec.
- fleetd spawns the shell as the `user` uid in its own transient unit, never as `fleetd` or root. The uid differs from the Job uid of ADR-0031.
- Caps: frame size, rate, one session per box, 15 minute idle limit, hard limit set at build time, every read bounded by `take(cap + 1)`, a fixed error string with no client value.
- Audit records session details only: who, box, start, end, end reason, byte counts, client kind. The server never stores keystrokes or output.
- An open shell counts as activity, so a box with a shell does not scale away. After the idle limit ends the session, the idle grace of ADR-0088 applies.
- The login terminal of ADR-0087 is this shell. A User runs the Claude login in it, and credentials never pass through the server.

## Consequences

- Each User gets interactive compute and egress in their box. ADR-0092 is the box-level ceiling.
- Without keystroke recording there is no forensic replay.
- The shell can read whatever the User's Jobs leave in the box.
