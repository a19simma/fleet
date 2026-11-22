# Ask job channel

Status: Proposed 2026-11-22. Server side built, not wired: `SubmitAsk` and `PollAsk` demand a box token and the job lease, with a 25 s long poll. `ServiceName::Ask` and the `ask_enabled` config field are built; fleetd does not call the RPCs yet. Builds on ADR-0036, ADR-0039 and ADR-0101. Amends ADR-0036 and ADR-0039.

## Context

A Job reaches fleetd through its per-Job unix socket (ADR-0036). The agent must block on an Ask without losing its lease or tripping the runner timeout.

## Decision

- **Service.** `ServiceName::Ask` (`ask`) joins the closed enum. Only the agent unit may select it. The setup and install units refuse it, as they refuse every non-egress service (ADR-0039).
- **Opt-in.** Per Job, default off. fleetd serves `ask` only when `ask_enabled` is true in its config file. The default is false.
- **Tool path.** `fleetd ask-mcp` is a stdio MCP server the runner injects with `--mcp-config` and `--strict-mcp-config`. Tools: `ask_decision`, `submit_plan`, `ask_wait`. The workspace has no MCP crate, so the server is hand-written.
- **Plan hook path.** A `PreToolUse` hook on `ExitPlanMode` relays through the existing hook path. Allow with `updatedInput` is approve or steer. Deny with a reason is reject, reroll or steer text. A profile picks the path.
- **Long poll.** fleetd calls `PollAsk` with `wait_s` at most 25 (`MAX_POLL_WAIT_S`) and repeats. It is a pull, so ADR-0016 holds and an Ask works behind NAT. The agent blocks inside its tool call.
- **Idle timeout.** The runner sets `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0`. `ask-mcp` also sends a progress notification every 30 seconds.
- **Phase.** `AWAITING_INPUT` is an additive phase string. `JobState` is unchanged. `ReportJob` keeps running every 30 seconds, so the lease holds.
- **Clock pause.** The runner wall-clock timeout pauses while an Ask is open, bounded by the Ask TTL.
- **Frames.** Frames are lines under the 64 KiB cap. Image chunks on the socket are at most 36 KiB (`MAX_JOB_SOCKET_CHUNK_BYTES`), base64 inside the frame.
- **Peer identity.** Unchanged: the cgroup peer check names the Job. A Job asks only for itself.

## Alternatives rejected

- A hook-only design. It gives no structured steps or decisions.
- Server push to fleetd. ADR-0016 forbids it.
- A new JobState. It touches every consumer of the state enum.

## Consequences

- ADR-0036 and ADR-0039 gain one service. The matrix test covers four services by three units.
- Inferred, not part of the design: the stuck detector `monologue` rule sees no events while waiting and does not fire. Its clock was not read.

## Unverified

- That `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0` removes the idle limit in the pinned `claude` version.
- That `ExitPlanMode` reaches the hook with `planFilePath` in the pinned version.
