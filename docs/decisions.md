# Decision log

A running log of the questions raised while building fleet and how each was answered. Newest last. Each entry records who asked, what was asked and why it came up, the options on the table, the answer, and who gave it. Architecture lives in `docs/adr/`; an entry links the ADR that carries the design when one exists.

Entries are appended, never edited. A later entry that changes an answer says which entry it replaces.

`By: user` is the maintainer's answer. `By: agent` is an agent taking its own recommendation under the standing rule of 2026-11-21; the user overrules one by answering again in a new entry.

## 2026-11-20: feature lifecycle

**Asked by:** orchestrator, while planning managed boxes.
**Question:** how do we say how settled a feature is and whether production watches it?
**Answer:** each feature carries a stage (alpha, beta, ga, deprecated); each user journey carries a separate critical flag. Journey docs are named for what the user achieves and grouped by area under `docs/journeys/<group>/<name>.md`, never numbered. Managed boxes start at alpha, and the setup-and-run-job journey is critical.
**By:** user. **Record:** `docs/features.md`.

**Question:** a critical journey normally gets a synthetic probe and an SLO. Does an alpha feature need one?
**Answer:** no. Probes and SLOs run only once a feature is beta or ga.
**By:** user. **Record:** `docs/features.md`.

## 2026-11-20: legal route and logins

**Question:** how may fleet run Claude for users without breaking Anthropic's terms?
**Options:** (A) a shared server-side pool of Claude tokens; (B) each user signs into unmodified `claude` inside their own box, and fleet never stores Claude tokens server-side.
**Answer:** B. Ask Anthropic sales for written approval only once fleet reaches real commercial use. Setup tokens (`claude setup-token`) are deferred.
**By:** user. **Record:** ADR-0087.

**Question:** how many Claude logins may one user hold?
**Answer:** at most 5 (`MAX_LOGINS_PER_USER`).
**By:** user. **Record:** ADR-0087, ADR-0091.

**Question:** is `v0.6.0` tagged now?
**Answer:** on hold.
**By:** user.

## 2026-11-20: phase 2 scope

**Question:** how does a user add a login?
**Options:** a separate `fleet login claude` command, or a step in the `fleet box setup` wizard.
**Answer:** the wizard only; no `fleet login claude`.
**By:** user. **Record:** ADR-0094.

**Question:** how does `fleet exec` pick a target?
**Answer:** an fzf-like fuzzy picker.
**By:** user. **Record:** ADR-0096.

**Question:** who may create a box?
**Answer:** any signed-in user, self-service through `fleet box add`.
**By:** user. **Record:** ADR-0093.

**Question:** does phase 2 include a browser sign-in for the fleet CLI?
**Answer:** yes, `fleet auth login`.
**By:** user. **Record:** ADR-0097.

**Question:** what account does a shell opened in a job run as, and how long does it live?
**Answer:** the job's own account; it ends when the job ends.
**By:** user. **Record:** ADR-0096.

**Question:** may several jobs share one login?
**Answer:** yes. Revisit only if heavy use shows refresh clashes.
**By:** user. **Record:** ADR-0095.

**Routine choices taken by the lane:**
- No scale-to-zero for idle boxes in phase 2. **By:** agent.
- A user cannot delete their own box in phase 2; delete stays admin-only. **By:** agent. **Record:** ADR-0093.
- No login removal in phase 2. **By:** agent. **Record:** ADR-0094.
- A user with no box or no logins submits exactly as before. The only login refusal is several logins with none chosen. An earlier draft refused zero logins and broke API-key submits. **By:** agent. **Record:** ADR-0095.
- A login job never draws a credential from the server-side pool. **By:** agent. **Record:** ADR-0095.

## 2026-11-21: phase 2 review round

**Question:** how do jobs reach the owner's Claude login? It came up because `claude` refreshes its token and writes it back, and refresh tokens rotate, so a copy goes stale.
**Options:** (A) share the owner's login directory itself, limited to the owner's jobs; (B) copy credentials into each job.
**Answer:** A. Per-job copies are ruled out.
**By:** user. **Record:** ADR-0094, ADR-0095.

**Question:** how does `fleet auth login` receive the token, and where is it kept?
**Options:** (A) device code; (B) loopback redirect.
**Answer:** B, with A as the fallback. The token goes in the OS keychain, else a 0600 file.
**By:** user. **Record:** ADR-0097.

**Question:** should `fleet exec` filter terminal escape sequences for every user, or only for others' jobs?
**Answer:** every user; `--raw-output` opts out.
**By:** user. **Record:** ADR-0096.

**Question:** `cargo deny` fails on `ar_archive_writer`. Allow its license?
**Answer:** yes, allow `Apache-2.0 WITH LLVM-exception` in `deny.toml`.
**By:** user.

**Question:** the workspace `rust-version` (1.88) is older than the locked dependencies need. Raise it?
**Answer:** yes, to what the dependencies need.
**By:** user.

**Question:** fleetd stops on any Unauthenticated enrolment reply. Should real refusals be told apart?
**Answer:** yes. Real refusals get a distinct status; fleetd stops only on it and retries other Unauthenticated replies.
**By:** user. **Record:** ADR-0089.

**Question:** how many questions should agents bring to the user?
**Answer:** agents take the recommended option on routine choices and log it here as `agent`. They ask only on cost, data loss, a weaker security boundary or an outward-facing action.
**By:** user.

**Routine choices taken by the orchestrator:**
- A job that names no login goes to the user's least-used ready login. **By:** agent.
- Idle logins get a scheduled in-box `claude auth status` check, with no prompts sent. **By:** agent.
- The box home volume key holder is option A from `docs/research/claude-tos-login/plan.md`. **By:** agent.

## 2026-11-21: lane usage limit

**Question:** the box-setup lane hit the account usage limit mid-build (reset on 2026-11-24). Wait, auto-resume at reset, or get more usage?
**Answer:** get more usage and continue now. Once fleet runs its own development, lanes can spread across several Claude accounts through fleet's logins, so one account's limit stops blocking a lane.
**By:** user.
