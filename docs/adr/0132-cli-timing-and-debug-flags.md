# CLI timing and debug flags

Status: Proposed 2026-11-28, built in `crates/fleet-cli` (`trace.rs`). Not run against a production-shaped server.

Relates to ADR-0055: that ADR times a Job on the box and reads back with `fleet timing <id>`. This one times the CLI process itself and leaves ADR-0055 alone.

## Context

A slow `fleet` call showed nothing about where the time went: connect, token load, each RPC or local work. Only `fleet box setup` printed `timing:` lines.

## Decision

- **Flags.** Global `--timing` and `--debug`. `--debug` implies `--timing`. `FLEET_DEBUG` set to `1`, `true` or `yes` turns on `--debug`.
- **Streams.** Every line goes to stderr. Stdout is byte-identical with and without the flags. `fleet box setup` keeps its own `timing:` lines on stdout from the same shared `Timer`.
- **Lines.** `timing: <label> <step>s (at <total>s)` for each step, then `timing: total <s>s`. Durations print with three decimals; the wizard used one, which shows `0.0s` for a normal RPC. The steps are `token load`, `connect` and `rpc <path>`. `--debug` adds `debug: command <Variant>` and `debug: rpc <path> host=<host> http=<code> grpc=<code> <s>s retries=0`.
- **Where.** One `TracedChannel` wraps the tonic `Channel` under every client, so each command gets the lines without per-command code. A `Trace` handle travels in the resolved configuration.
- **Duration.** An RPC is timed from the call to the response headers. A streaming reply keeps running after that. `grpc` shows `grpc-status` only when the reply is trailers-only, and `-` otherwise. The CLI never retries a call, so `retries` is always `0`.
- **Redaction.** A line holds a fixed label, a proto-defined RPC path, the host of the server URL (no scheme, user info, port or path), an HTTP status, a gRPC code, a duration and the enum variant name of the command. It never holds a token, a header value, a cookie, a body, an argument or a file path.
- **Not covered.** `fleet auth login` and `fleet auth logout` open their channel without a trace. DNS and TLS time sit inside `connect`.

## Alternatives rejected

- **A process-wide global.** Parallel tests in one process would share it.
- **A tonic interceptor.** It runs before the call, sees no path and cannot time the reply.
- **`tracing` spans.** A new dependency and a subscriber for a few fixed lines.
