# Report: tool install egress on the box

## Finding

The host allowlist is not the refusing layer (proved by code reading, not by a live run).

- The proxy answers every refusal with a complete `HTTP/1.1 403 Forbidden` line (`FORBIDDEN`, `connect_proxy.rs`). A client reports that as an unsuccessful tunnel. `tunnel error: unexpected end of file` means the connection closed with no reply.
- `install_tools` calls `check_tool_hosts` before the unit starts, and `set_job_hosts` narrows to `tool_hosts`. A unit that started therefore ran with `api.github.com` and `static.rust-lang.org` allowed.
- Silent closes before the proxy answers: the forwarder cap (`MAX_FORWARDED` = 4, closed unread), the job socket cap (8), a job socket peer or cgroup rejection, a failed `connect()` trust check.
- Most likely cause (hypothesis): the forwarder cap. rustup opens one download per component (`rustc`, `cargo`, `rust-std`), mise installs `cargo-nextest` in parallel and pools connections, and every tunnel holds a forwarder slot. The fifth connection is closed unread in about 0.2 ms, and its retries fail the same way while the three big tarballs hold the slots. A cgroup rejection would also have failed the earlier rustup download, which the `~/cargo/bin/rustup` path suggests succeeded. Unverified.
- Box log `PermissionDenied` (13:20:14) and update `download failed` (13:20:33): not related by code. The first is a server answer to a gRPC batch, the second is fleetd's own download. Neither passes the job socket. Hypothesis: they are separate, not proved.

## Host table

Needed for `rust` 1.99.0 and `cargo-nextest` 0.9.150. "Allowed now" lists the repo layers: `tool_hosts` (fleetd ceiling check and install narrowing) and `deploy/box/config.toml` (box `egress_allow`).

| Host | Who needs it | Allowed now | Refused |
|---|---|---|---|
| `api.github.com` | mise aqua backend (release asset API, version lookup) | tool_hosts, box config | none in repo |
| `github.com` | aqua release download | tool_hosts, box config | none in repo |
| `objects.githubusercontent.com` | asset redirect | tool_hosts, box config | none in repo |
| `release-assets.githubusercontent.com` | asset redirect | tool_hosts, box config | none in repo |
| `mise-versions.jdx.dev` | mise version list | tool_hosts, box config | none in repo |
| `static.rust-lang.org` | rustup manifest, components, `rustup-init` | tool_hosts, box config | none in repo |
| `sh.rustup.rs` | mise rustup bootstrap | tool_hosts, box config | none in repo |
| `index.crates.io`, `static.crates.io`, `crates.io` | agent cargo builds, not the install | tool_hosts (rust), box config | none in repo |

Refusal by the first-connection path is by the caps above, not by host. A cluster NetworkPolicy outside this repo is not excluded for later runs, but the draft in `deploy/boxes/ciliumnetworkpolicy.yaml` allows public addresses, and a blocked dial would give a `403`, not an end of file.

No repo layer needed a host change. `the_rust_and_nextest_install_needs_exactly_these_hosts` pins the exact set (no wildcard).

## Changes

- `crates/fleetd/src/agent_exec.rs`: New `MAX_INSTALL_FORWARDED` (16) and `ForwardLimits::install()`; the agent `MAX_FORWARDED` stays 4. New `Forwarder::start_on_reporting`, `EgressEvent`, `EgressReport`. The install forwarder reads the `CONNECT` line, then reports once per host: proxy answered non-200, or connection closed before an answer; once for the connection cap. Output goes to the unit stderr (journal), fixed text plus the lowercase host. The agent forwarder is unchanged.
- `crates/fleetd/src/connect_proxy.rs`: `max_tunnels_per_job` 4 to 16.
- `crates/fleetd/src/jobsock.rs`: `MAX_CONNECTIONS` 8 to 24.
- Docs: ADR-0124 amendment, ADR-0031 and ADR-0049 cap text, `docs/decisions.md` entry.

Log lines the next run shows:
- `fleetd tool-install-exec: egress proxy refused host <host>`
- `fleetd tool-install-exec: egress connection closed before the proxy replied for host <host>`
- `fleetd tool-install-exec: egress forwarder at its connection cap`

## Tests

- `a_refused_host_is_reported_once_with_the_host_only` (refusal, with a `Proxy-Authorization` header that must not appear).
- `an_established_tunnel_is_not_reported` (happy path).
- `the_rust_and_nextest_install_needs_exactly_these_hosts` (host set).
- Existing: `the_box_preset_covers_the_install_hosts_of_the_rust_tools`, `the_cargo_hosts_pass_and_an_outsider_is_refused`.
- Results: `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings` clean. `cargo nextest run -p fleetd`: 2564 passed, 4 failed, 3 skipped. The new tests pass. The failures are environmental: two `bg_command` tests and `runner::a_setsid_descendant_holding_stdout...` die with `kill: NotFound` on this host (no change touches them), and `runner::timing` needs `DATABASE_URL`. Not run: the doc tests, `mise run css:check`, the fleet-server tests.

## Cluster-side change

None needed from this analysis. If the next run still logs `refused host` for a listed host, check any cluster policy that sits in front of the box pods for those hosts on port 443.

## Unverified

- That the forwarder cap is the cause. The next live run names it: a `connection cap` line confirms it, a `closed before the proxy replied` line with no cap line points at the job socket peer check.
- A sigstore or other host that mise attestation checks may call.
- Whether 16 tunnels hold the rust install.

## Review round 1 (fixes)

1. The reporting forwarder buffers the head (cap 8 KiB, idle timeout per read) until a line end, so a split `CONNECT` names the whole host. Test: `a_connect_written_in_two_parts_names_the_whole_host`.
2. `Watch` reports `Dropped` from `Drop` while armed, so a client close, an idle timeout, a failed job socket connect or a short reply before the proxy answers is reported. Test: `a_client_that_closes_before_the_reply_is_reported_dropped`.
3. Dedupe keys on (kind, host). `AtCap` is a once-flag outside the 64-pair budget. One `further hosts suppressed` line when the budget is spent.
4. The reply is judged after 12 bytes; `HTTP/1.0 200` passes.
5. Agent forwarder cap back to 4; only the install forwarder gets 16. Per-box worst case noted in ADR-0031, 0049 and 0124.
6. The buffered head counts toward `max_bytes`.

Round 1 tests: `cargo nextest run -p fleetd` filtered to agent_exec, jobsock, connect_proxy, tool_hosts, install and tool_install_exec: all pass. The spawn test `the_install_child_reaches_the_egress_proxy_through_the_forwarder` sent a bare `ping` with no line end; it now sends a real `CONNECT` line, because the reporting forwarder waits for the line end. fmt and clippy `-D warnings` clean.
