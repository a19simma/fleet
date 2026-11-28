# Report: setup sign-in UX

Status: done. fleet-cli tests pass (880 passed, 292 DATABASE_URL tests filtered); fmt and clippy clean.

## Root cause
1. Second link: `signin_link::render` printed a hyperlink row and then the plain URL again, after claude's own URL. Fix: render only the hyperlink row.
2. Stuck shell: the typed command ended after `find ... chmod`, so the interactive shell stayed open. Fix: keep the login status in `s`, run the chmod, then `[ "$s" -eq 0 ] && exit`. A failed login leaves the shell open.

## Changed files
- crates/fleet-cli/src/signin_link.rs, exec.rs (render and its tests)
- crates/fleet-cli/src/setup.rs (command, doc, tests: real `sh` with fake claude, exit 0 closes, exit 1 stays)
- docs/adr/0087-...md, docs/decisions.md

## Not verified
A live box sign-in with the real `claude auth login`. DATABASE_URL tests.

## Part 2: faster smoke validation

### Measured
No live timing. A live `fleet box setup` creates server state and the lane may not touch the cluster. Before numbers are the user's last runs only (smoke 6 to 10 s); the `timing:` lines were not given to me. Please paste them.

### Where the smoke time goes (from code, not measured)
| Step | Source | Cost |
|---|---|---|
| Login ready after sign-in | fleetd fast sweep, `LOGIN_WATCH_PERIOD` 10 s; the 30-min sweep is not waited on | up to 10 s, plus CLI poll 2 s. Already registers the login on the fast path |
| Submit to claim | fleetd idle claim poll, `POLL_INTERVAL` 5 s with 40% jitter (3 to 7 s), or a server `next_in_s` up to 300 s | avg ~2.5 s of the 6 to 10 s; the largest avoidable part |
| CLI sees Running and end | `Limits.poll` 2 s | avg ~1 s per transition |
| Agent start, model call | job unit, `claude -p` | not separable without a live job |

### Changed (commit 2)
- Smoke Job read every 500 ms (`Limits.job_poll`) instead of 2 s. Saves about 1 s on average. Box and login waits keep 2 s.

### Not built, needs a decision
1. Direct login check on the box (`claude -p` one token, run by fleetd, no queued Job). Removes claim wait, agent start and Job bookkeeping. Needs a new RPC, a fleetd handler and an ADR. It runs claude as the box user outside the job sandbox, a weaker boundary than ADR-0087/0095 jobs; allowed by the pre-alpha stage. Recommend building it after real timings confirm queue wait dominates.
2. Wake the claim poll on submit (server hint or long poll). Cheaper than 1, removes ~2.5 s, changes the claim wire contract.
3. Lowering `POLL_INTERVAL` is cheap but raises server load for every idle box; not done.

## Part 3: review fixes
- The typed line now saves `c=$?` after the `find ... chmod` and exits only when `s` and `c` are both 0. Test: a failing `chmod` on the PATH keeps the shell open.
- A transient read error in the smoke follow retries at `limits.poll` (2 s); `job_poll` stays on the success path.
- New test drives `smoke_step` with `poll` 60 s and `job_poll` 10 ms under paused time: a clean run finishes under 1 s, a run with one failed read takes at least 60 s. Reverting either sleep fails it.
- The sign-in tests use a fake `claude` that creates `$CLAUDE_CONFIG_DIR/.credentials.json` under `umask 077`, then assert the directory keeps mode 2770 and the file gains group read and write.
- Unverified: the exit code of the real `claude auth login` on a cancelled login. If it exits 0 on cancel, the shell closes and `setup` goes on to the status wait, which then times out with the fixed not-ready message.
