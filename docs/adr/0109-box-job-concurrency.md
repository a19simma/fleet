# Box job concurrency

Status: Proposed 2026-11-23. Built and wired in fleetd: `max_jobs` and the poller slots. The hosted box runs one Job at a time. Amends 0020 and 0095 and `docs/plan.md`.

## Context

ADR-0020 fixed concurrency at one Job per box. The owner asked for several Jobs on one Claude login at once, then chose to scale by more boxes per user instead. The coordinator cut the per-job resource slice, the per-job config directory and disk admission from this change (decisions.md, 2026-11-23). What remains is a switch a self-hosted box can use.

## Decision

- **Hosted limit is 1.** A hosted box runs one Job at a time. The box image sets no `max_jobs`, so the default of 1 applies. A user who wants more parallel Jobs gets more boxes.
- **`max_jobs`.** A `config.toml` key, 1 to 8, default 1, for self-hosted boxes. The poller holds a `JoinSet` of running Jobs and claims while fewer than `max_jobs` run, one task per Job. With the default it behaves as before: the next claim waits for the runner to return. A failed or panicked runner grows the backoff and the next claim waits for it.
- **Shutdown and cancel.** On shutdown the poller signals every running runner and waits `SHUTDOWN_GRACE` in all, then aborts the rest. A claim returned after stop starts with shutdown already signalled and ends the loop. A lost lease or a cancel stays inside the runner of that Job.
- **Replaces ADR-0095 "Many Jobs per login" for hosted boxes.** ADR-0095 allowed concurrent Login Jobs on one login directory. On a hosted box one Job runs at a time, so one login never has two Jobs there. A self-hosted box with `max_jobs` above 1 keeps the ADR-0095 behaviour: Login Jobs share the login directory and the concurrent-refresh spike stays open.

## Not built

- **Resource slice.** No `fleet-jobs.slice`, memory cap or `CARGO_BUILD_JOBS`. Jobs share the box memory and CPU, bounded only by the per-unit `MemoryMax=2300M` and `TasksMax=512`.
- **Per-job config directory for token logins.** Login Jobs keep `CLAUDE_CONFIG_DIR` at the login directory.
- **Disk admission.** No free-space check before a claim.
- **Slot users.** Not built.

## Consequences

- Inferred, not part of the design: with `max_jobs` above 1 the Jobs share the uid `fleet-job`, and `ProtectProc=invisible` hides only other uids. One Job can read another Job's `/proc/<pid>/environ`, which holds that Job's credentials. Raise `max_jobs` only on a box where every Job is the same user and trust level.
- Unverified: parallel Jobs on a self-hosted box have not run.
