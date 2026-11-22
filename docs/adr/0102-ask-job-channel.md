# Ask job channel

Status: Proposed 2026-11-22, the MCP tool path is built and wired in fleetd (job socket service, `fleetd ask-mcp`, runner injection, `AWAITING_INPUT`, clock pause), the plan hook path is not built, the server half is not built. Builds on ADR-0036, ADR-0039 and ADR-0101. Amends ADR-0036 and ADR-0039.

## Context

A Job reaches fleetd through its per-Job unix socket (ADR-0036). The agent must block on an Ask without losing its lease or tripping the runner timeout.

## Decision

- **Service.** `ServiceName::Ask` (`ask`) joins the closed enum. Only the agent unit may select it. The setup and install units refuse it, as they refuse every non-egress service (ADR-0039).
- **Opt-in.** Default off. fleetd serves `ask` and injects the MCP server only when `ask_enabled` is true in its config file and the launcher is systemd. Built: every Claude Job on such a box gets the tools. Inferred, not part of the design: a per-Job flag needs a field in `fleet-core`, the server and the CLI, which the fleetd lane does not own.
- **Tool path.** `fleetd ask-mcp` is a stdio MCP server the runner injects with `--mcp-config` and `--strict-mcp-config`. Tools: `ask_decision`, `submit_plan`, `ask_wait`. The workspace has no MCP crate, so the server is hand-written.
- **Plan hook path.** A `PreToolUse` hook on `ExitPlanMode` relays through the existing hook path. Allow with `updatedInput` is approve or steer. Deny with a reason is reject, reroll or steer text. A profile picks the path.
- **Long poll.** fleetd calls `PollAsk` with `wait_s` 8 (`POLL_WAIT_S`) and repeats, because the shared gRPC channel cuts a call at 10 seconds. The server cap stays 25 (`MAX_POLL_WAIT_S`). It is a pull, so ADR-0016 holds and an Ask works behind NAT. The agent blocks inside its tool call.
- **Idle timeout.** The runner sets `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0`. `ask-mcp` also sends a progress notification every 30 seconds when the client sent a progress token. Each `ask_wait` returns `pending` after 60 seconds.
- **Phase.** `AWAITING_INPUT` is an additive phase string. `JobState` is unchanged. `ReportJob` keeps running every 30 seconds, so the lease holds.
- **Clock pause.** The runner wall-clock timeout pauses while an Ask is open. On close the deadline moves out by the time the Ask was open, at most the longest TTL among the Asks open in that stretch.
- **Budget.** A Job may request at most 8 hours of Ask time to live in total (`MAX_GRANTED_TTL_S`); further submits answer `limit`. fleetd reads an outcome only from an `Answered` poll reply.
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
- That `ExitPlanMode` reaches the hook with `planFilePath` in the pinned version. With claude 2.1.289 the tool is absent from the tool list of `claude -p`, so a hook on it does not fire there (spike 2026-11-22, `docs/decisions.md`).
- That `--allowedTools mcp__fleet_ask` composes with a profile's own `--allowedTools` in the pinned version.
- That the 60 second `ask_wait` slice does not exhaust `--max-turns` on a long wait.
