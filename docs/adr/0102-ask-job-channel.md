# Ask job channel

Status: Proposed 2026-11-22. Built: the server half (`SubmitAsk` and `PollAsk` demand a box token and the job lease, 25 s long poll; `ServiceName::Ask`, the `ask_enabled` config field) and the fleetd half (job socket service, `fleetd ask-mcp`, `fleetd ask submit` and `fleetd ask wait` for an agent with no MCP, runner injection, `AWAITING_INPUT`, clock pause). The plan hook path is not built.
