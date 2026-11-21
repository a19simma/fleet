# Decisions

Product and scope decisions, one row each, newest last. Architecture decisions live in `docs/adr/`; a row here links the ADR that carries the design. A row is never edited: a later row supersedes it and names the row it replaces.

`By` is `user` for the maintainer's call, `agent` for an agent taking a recommendation under the standing rule (row 26). The user overrules an `agent` row by adding a new row.

| # | Date | Decision | By | Record |
|---|---|---|---|---|
| 1 | 2026-11-20 | Each feature carries a stage (alpha, beta, ga, deprecated); each user journey carries a critical flag | user | `docs/features.md` |
| 2 | 2026-11-20 | Journey docs are named and grouped by area under `docs/journeys/<group>/<name>.md`, never numbered | user | `docs/journeys/` |
| 3 | 2026-11-20 | Managed boxes start at alpha; the setup-and-run-job journey is critical | user | `docs/features.md` |
| 4 | 2026-11-20 | Probes and SLOs run only for beta or ga features; alpha has none | user | `docs/features.md` |
| 5 | 2026-11-20 | At most 5 Claude logins per user (`MAX_LOGINS_PER_USER`) | user | ADR-0087, ADR-0091 |
| 6 | 2026-11-20 | Legal route B: unmodified `claude`, the user signs in inside their own box, fleet never stores Claude tokens server-side | user | ADR-0087 |
| 7 | 2026-11-20 | Ask Anthropic sales for written approval only once fleet reaches real commercial use | user | ADR-0087 |
| 8 | 2026-11-20 | Tag `v0.6.0` on hold | user | |
| 9 | 2026-11-20 | Setup tokens deferred | user | |
| 10 | 2026-11-20 | No `fleet login claude`; logins are added through the `fleet box setup` wizard | user | ADR-0094 |
| 11 | 2026-11-20 | `fleet exec` with an fzf-like fuzzy picker | user | ADR-0096 |
| 12 | 2026-11-20 | Self-service `fleet box add` for any signed-in user | user | ADR-0093 |
| 13 | 2026-11-20 | Add a `fleet auth login` browser sign-in in Phase 2 | user | ADR-0097 |
| 14 | 2026-11-20 | A shell opened in a Job runs as that Job's account and ends when the Job ends | user | ADR-0096 |
| 15 | 2026-11-20 | Many Jobs may share one login; revisit only if heavy use shows refresh clashes | user | ADR-0095 |
| 16 | 2026-11-20 | No scale-to-zero for idle boxes in Phase 2 | agent | |
| 17 | 2026-11-20 | A user cannot delete their own box in Phase 2; delete stays admin-only | agent | ADR-0093 |
| 18 | 2026-11-20 | No login removal in Phase 2 | agent | ADR-0094 |
| 19 | 2026-11-20 | A user with no box or no logins submits exactly as before; the only login refusal is several logins with none chosen | agent | ADR-0095 |
| 20 | 2026-11-20 | A Login Job never draws a credential from the server-side pool | agent | ADR-0095 |
| 21 | 2026-11-21 | Jobs share the owner's login directory itself, limited to the owner's Jobs; per-Job credential copies are ruled out because refresh tokens rotate | user | ADR-0094, ADR-0095 |
| 22 | 2026-11-21 | `fleet auth login` uses a loopback redirect, with device code as the fallback; token in the OS keychain, else a 0600 file | user | ADR-0097 |
| 23 | 2026-11-21 | `fleet exec` filters terminal escape sequences for every user; `--raw-output` opts out | user | ADR-0096 |
| 24 | 2026-11-21 | Allow `Apache-2.0 WITH LLVM-exception` in `deny.toml` | user | `deny.toml` |
| 25 | 2026-11-21 | Raise the workspace `rust-version` to what the locked dependencies need | user | `Cargo.toml` |
| 26 | 2026-11-21 | Agents take the recommended option on routine choices and record it here as `agent`; they ask only on cost, data loss, a weaker security boundary or an outward-facing action | user | |
| 27 | 2026-11-21 | Real enrolment refusals get a distinct status; fleetd stops only on it and retries other Unauthenticated replies | user | ADR-0089 |
| 28 | 2026-11-21 | A job that names no login goes to the user's least-used ready login | agent | |
| 29 | 2026-11-21 | Idle logins get a scheduled in-box `claude auth status` check, no prompts sent | agent | |
| 30 | 2026-11-21 | The box home volume key holder is option A from `docs/research/claude-tos-login/plan.md` | agent | `docs/research/claude-tos-login/plan.md` |
