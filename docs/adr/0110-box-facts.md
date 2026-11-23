# Box facts

Status: Proposed 2026-11-23. Built and wired for every enrolled box whose fleetd has a box token: `ReportBoxFacts`, `GetBoxFacts`, migration `0071_box_facts.sql`, the fleetd collector and `fleet box facts`. The probes are unverified on a real box. Builds on ADR-0090, ADR-0096 and ADR-0112.

## Context

Nothing reports what a box is. `kubectl exec` fails on the Kata VM, so the owner cannot see from outside whether a box holds cargo, mise, nextest and Postgres, which image it runs, or how much disk is left.

## Decision

- **One snapshot per box.** fleetd collects a fixed fact set when it starts and every 10 minutes after, and sends it with `ReportBoxFacts` on the box token, as login reports do. A box restart restarts fleetd, so the snapshot refreshes after a restart. The server keeps the latest snapshot in `box_facts` (owner, box name, `jsonb` facts, server time) and replaces it on every report. A failed report is retried after 30 seconds. There is no history. The taken time is the server clock at the report, not the box clock.
- **The fact list.** fleetd version and build, the image reference (`FLEET_BOXES_IMAGE`, which the server now sets in the pod env), OS (`PRETTY_NAME`), kernel, CPU count, memory total, free bytes under the jobs directory and the home of the job account, `job_slots` (1 until the concurrency lane lands), the login directory names, and 13 tools: cargo, rustc, rustup, mise, cargo-nextest, node, npm, git, docker, claude, pueue, psql and postgres. A tool reports `present` with its path and the first line of its version output, `missing`, `timed_out` or `failed`.
- **Probes.** Each tool runs as one `sh -c` script with the tool name and flags as positional arguments (`command -v` then `exec`), so no value is interpolated into a shell string. The environment holds `PATH` and `HOME` only. `PATH` is `<home>/.cargo/bin:<home>/.local/bin:/usr/local/bin:/usr/bin:/bin`. Under the systemd launcher each probe is a transient unit as the job account (`job_user`, else the login user) with `ProtectSystem=strict`, `ProtectHome=read-only`, `PrivateNetwork=yes`, `NoNewPrivileges=yes`, no capabilities and `RuntimeMaxSec`. Without systemd the probe is a child of fleetd with the same environment. Each probe unit has a unique name. A probe times out after 5 seconds and fleetd reads at most 4 KiB of its output. Exit code 127 means missing.
- **Limits.** Every text field is at most 256 bytes with no control character, a snapshot lists at most 32 tools and 64 login names, and its encoded size is at most 16 KiB. The limits are constants in `fleet_core::box_facts`. The server validates the snapshot once in `ReportBoxFacts` and refuses a violation with one fixed message that names no field and echoes no value. fleetd cuts its own text to the same limits, so a conforming box never trips them. Login names pass `LoginName`.
- **Never reported.** Environment values, secrets, login contents, file lists and any host name. The box name comes from the token, not the report.
- **Who reads.** `GetBoxFacts` takes a per-user token. A user reads a box they own. An admin reads any box that has a snapshot when the request names it. A snapshot of a box that is gone, failed to start or lost is never read, and an admin naming a box that two owners hold live gets `INVALID_ARGUMENT`. An empty name means the caller's only live box with a snapshot: two or more return `INVALID_ARGUMENT`, none returns `NOT_FOUND`. A box of another user and an unknown box both return `NOT_FOUND` with the same text, so the answer does not reveal which boxes exist. `ReportBoxFacts` needs the box token of the box's owner, and the server checks the owner holds a live managed box or an enrolled own box of that name.
- **CLI.** `fleet box facts [<name>]` prints `fact`, `value` and `taken` (UTC) rows, one per fact and one per tool. `--json` prints one object. The web UI is not built.

## Alternatives rejected

- A history table. The question is what the box is now, and a snapshot answers it with one row.
- Typed columns. The fact set grows with the tool list, and a migration for each tool is the wrong cost for a display value.
- Reading the tools from fleetd's own environment. fleetd runs as its own user with its own `PATH`, so it would report tools a job cannot reach.
- Box clock for the taken time. A box with a wrong clock would show a wrong age.

## Not built

- A web page for the facts.
- A trigger to refresh on demand. The period is 10 minutes.
- `max_jobs` from the concurrency lane. `job_slots` reads 1 until it lands.
- Facts for a box that is off. The last snapshot stays and its taken time shows the age.

## Consequences

- Inferred, not part of the design: the `PATH` of the probe is an approximation of a job's, because a job's `PATH` also holds the tool cache directories of its resolved tools (`agent_exec.rs`). A tool installed only through the cache shows `missing`.
- Inferred, not part of the design: `psql` and `postgres` may sit outside `/usr/bin` on Debian (`/usr/lib/postgresql/<n>/bin`) and show `missing` while installed.
- Unverified: the systemd probe unit, `claude --version` and `mise --version` under `ProtectHome=read-only`, and `docker --version` without a daemon were not run on a real box.
