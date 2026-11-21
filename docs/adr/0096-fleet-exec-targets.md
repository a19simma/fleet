# `fleet exec` targets

Status: Proposed 2026-11-20. Built, gated off: the fleetd shell service (`crates/fleetd/src/shell.rs`, started in managed mode), including the end of a Job-target shell when the Job ends. The server relay and `ListShellTargets` (`crates/fleet-server/src/service/shell.rs`, behind `FLEET_BOX_SHELL`) are built. The CLI (`crates/fleet-cli/src/exec.rs`) with a `nucleo-picker` fuzzy picker and a numbered-list fallback is built and runs through `fleet exec`; the server flag `FLEET_BOX_SHELL` stays off by default and the egress floor probe (ADR-0092) has not run, so the command is built, gated off. Builds on ADR-0031, ADR-0090 and ADR-0095. Amends ADR-0090 (the Job-target shell uid).

## Context

The Box shell of ADR-0090 opens a PTY in the User's box. A User also wants a shell inside a running Job, at the Job's workdir, to look at what an agent is doing. The Job workdir is owned by the Job uid (ADR-0031). The first text of ADR-0090 ran every shell as `user` with a uid different from the Job uid, which cannot write the Job's files. The owner decided on 2026-11-20 (Q4) that a shell opened in a Job runs as that Job's uid.

## Decision

- **Command.** `fleet exec` opens a shell. It lists targets with `ListShellTargets`: the User's own box and that box's running Jobs, each with id, repo, login and age. An admin gets every box.
- **Box target.** Opens the Box shell in the User's home, as the `user` uid.
- **Job target.** Opens the Box shell in the Job's workdir, as the Job's uid (ADR-0031). Inferred, not part of the design: the shell runs in the Job's unit slice with the home directory not mounted writable.
- **Choosing.** One target, or an explicit `fleet exec <job-id>`, skips the picker. With several targets and a terminal on standard input, a picker returns the chosen target. The picker is a `nucleo-picker` fuzzy finder drawn on standard error. A numbered list replaces it when standard input or standard error is not a terminal, when `TERM` is unset, empty or `dumb`, and when the fuzzy picker fails to run. Ctrl-C in the fuzzy picker chooses nothing. Non-terminal standard input with several targets refuses with a fixed message. The picker sits behind a trait and the selection logic is a pure function.
- **Terminal.** The raw-mode terminal is restored on every exit path, including panic and SIGINT. The fuzzy picker restores its own raw mode and alternate screen when it returns and on panic, before the shell session enters raw mode.
- **Refusals.** No box, Job not running, and Job of another User each get a fixed text with no client value. The Job id the User typed is never echoed.
- **Check ownership.** The server owns the running-state and ownership checks at open. It runs the check and the `shell_session` audit-row insert in one transaction. The check reads the caller's user row and the Job row `FOR SHARE` inside that transaction, and the transaction commits after the insert, so the Job cannot leave `RUNNING` between the check and the insert: a state change on the Job row waits for the commit. It accepts a Job-target open only for a `RUNNING` Job of the box owner on that box. An unknown Job id, a Job that is not running, and a Job of another User all return the same fixed `NOT_FOUND` text, so ids cannot be probed. fleetd does not check that the Job is running or who owns it: it opens whatever Job directory the server names.
- **Job end.** fleetd owns ending the shell when the Job ends. The server checks at open. fleetd polls the Job's `fleet-agent@<id>.service` unit every 2 seconds through the `JobLiveness` seam and ends the session with reason `EXITED` and no exit code when the unit is no longer live. A failed `systemctl` call counts as live. Coverage is split. The transaction lock guards only the span from the check to the audit-row commit. A Job that ends after the commit is covered only by the fleetd watcher, which notices within one 2-second poll, so a shell can outlive its Job by up to that poll plus the time to end the session.
- **Admin.** An admin opens another User's box or Job only with `--as-admin` and the audit row records the override (ADR-0090).
- **Picker crate.** `nucleo-picker` 0.12.2, behind the `Picker` trait, unix only. It is licensed `MIT OR Apache-2.0` and depends on the MPL-2.0 crates `ncp-engine` and `ncp-matcher`, which `deny.toml` allows. It declares no MSRV; `cargo +1.88.0 check -p fleet-cli` passes, so the workspace `rust-version` of 1.88 holds. It draws on standard error and puts the terminal back through its own drop guard. The numbered list is the fallback, chosen by a pure function of three facts: terminal on standard input, terminal on standard error, usable `TERM`. `skim` 5.9.0 stays the alternative. Windows behaviour is unverified; `fleet exec` is unix only.
- All caps, the idle limit, the one-session-per-box rule and the audit of ADR-0090 apply to both targets.

## Alternatives rejected

- Run the Job-target shell as `user` and grant `user` access to the workdir by group. It adds a second owner to every Job directory and weakens the uid split of ADR-0031. The owner chose the Job uid.
- Run both targets as the Job uid. The box target has no Job and its home belongs to `user`.
- Separate commands for box and Job shells. The picker unifies them and the explicit job id covers scripts.
- `kubectl exec`. It fails under systemd as PID 1 and needs `pods/exec` in the server Role (ADR-0090).

## Consequences

- A Job-target shell can run arbitrary commands as the Job uid and can read the login directory by group (ADR-0087). Only the Job's owner or an audited admin opens it.
- The shell ends when the Job ends. fleetd owns this and builds it.
- `ListShellTargets` shows Job repo and login to the owner, passed through `Scrub` on the CLI.
