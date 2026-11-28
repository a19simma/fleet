# Report: global --timing and --debug (after review)

## Flag design
- Global `--timing` and `--debug` (implies timing); `FLEET_DEBUG` = `1`, `true`, `yes` or `on`, any case, enables `--debug`.
- Everything goes to stderr; stdout is unchanged (test compares runs).
- Lines: `timing: <label> <step>s (at <total>s)` (3 decimals), `timing: total <s>s`; debug adds `debug: command <Variant>` and `debug: rpc <path> host=<host> http=<code> <s>s`.
- `crates/fleet-cli/src/trace.rs`: `Timer`, `Trace`, `TracedChannel`. ADR-0132, `docs/decisions.md` entries.

## Review fixes
1. Wizard: `Timer::wizard(trace.start())` keeps the stdout `timing:` lines at one decimal, same prefixes, on the trace's clock. Both totals come from one start instant.
2. `retries=0` dropped (the CLI does not retry); help text and ADR updated.
3. `grpc=` dropped; only `http` is shown. The gRPC status is in trailers and the trace does not read them. Transport failure shows `http=-`. No Status Debug is logged.
4. Trace is built in `run_flags` before any early return; `run_traced` holds the old body; `trace.finish()` runs from the one wrapper exit, so `box_setup_token` refusals and `auth login`/`logout` report. `login::Context` carries the trace.
5. `FLEET_DEBUG` parse: `eq_ignore_ascii_case` on `1`, `true`, `yes`, `on`.
6. Tests in `tests/it/list.rs`: error status (no server message or token in trace), `FLEET_DEBUG=0`/`false`/empty with `--timing` (no debug lines) and `On` (debug), hostile token and `user:hunter2@` URL never in trace, early refusal still prints total.

## Redaction
Fixed labels, proto RPC path, host only (no scheme, user info, port, path), HTTP status, durations, command variant name.

## Known limits
- A dropped (cancelled) call prints no line; no drop guard.
- RPC duration stops at response headers, not stream end.
- No gRPC status in the line.
- `auth login`/`logout` get the total and connect line, but no test drives them (they use the real token stores).
- `box setup` under `--timing` prints its stdout lines and the stderr lines; totals agree.

## Not verified
- Workspace-wide clippy and doc tests did not run here; `fleet-cli` clippy is clean.
- Postgres-backed fleet-cli tests did not run.
- Not run against a real TLS server.
