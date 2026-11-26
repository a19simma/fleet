# Box storage

Status: Proposed 2026-11-20, nothing built. Amends ADR-0087 (Storage). Builds on ADR-0088. Amended by ADR-0111 (2026-11-22) and ADR-0126 (2026-11-24).

## Context

A box needs a persistent home and a block device for `/var/lib/docker`, since overlay2 fails on virtio-fs. The sandbox node has one 200 GB disk. The user decided against a second disk and against a CSI driver for now.

## Decision

- Everything stays on the node's existing 200 GB disk. Persistent volumes are loop-device local PVs with `volumeMode: Block`, as `deploy/sandbox/block-pv.sh` makes today. There is no second disk, no LVM and no LUKS-capable class.
- The home directory persists per User. It is a 2 GB ReadWriteOncePod PVC that survives a pause (ADR-0111) and is deleted after 30 idle days. It holds the User's files and the Claude logins under `~/.claude-logins/<name>/`, one `CLAUDE_CONFIG_DIR` per login.
- Workdirs and Docker data are scratch of 15 GB per box. Scratch is one persistent claim per box, shared by that box's pods and Jobs (ADR-0126), kept 24 hours after the pod goes and then deleted by the server (ADR-0111). The Docker image cache counts as scratch.
- Budget: 11 homes of 2 GB and 11 scratch claims of 15 GB, 165 GB of scratch (ADR-0111, ADR-0124). The ResourceQuota is sized for 11 pods, 24 PVCs and 190Gi of scratch class storage (ADR-0108).
- Phase 1 pre-creates the loop PVs for the 10 slots. Pre-created PVs fix the count and give no capacity awareness. A disk or a dynamic provisioner is future work.
- Kata block-backed `emptyDir` ignores size limits and `subPath` is unsupported, so the design uses neither. Inferred, not part of the design: the 15 GB scratch limit is enforced by the size of the block device that backs it.
- The operator holds all data. No volume encryption is added.

## Consequences

- A User's Docker builds start cold after a box start more than 24 hours after the pod went away.
- Losing the node disk loses every home. The server holds no copy.
- An idle home is deleted after 30 days and its box row becomes `gone` (ADR-0111).

## Amendment 2026-11-22 (ADR-0111)

Scratch is one persistent claim per box kept 24 hours after the pod goes, the home is deleted after 30 idle days and the budget is 11 homes and 11 scratch claims, 165 GB of scratch at 15 GB per claim (ADR-0124; 88 GB at the 8 GB of the first draft). The loop-device PVs of this ADR are superseded by ADR-0108.

## Login config resource use

Each number carries a tag: measured (taken on a dev machine with `claude` 2.1.289 and an empty config dir, no login), cited (inline link) or inferred. Inferred numbers are not part of the design.

### Disk of one login directory

- A fresh `CLAUDE_CONFIG_DIR` before login holds `.claude.json` and `backups/`. Measured: 427 bytes apparent, 16 KiB on disk. The size after login is unverified: no source states it. The credentials file `.credentials.json` is a small JSON file; its size is unverified.
- Transcripts dominate. Official docs list `projects/<project>/<session>.jsonl`, `subagents/`, `tool-results/`, `file-history/` (capped at the 100 most recent checkpoints), `debug/` (written only while debug logging is on), `shell-snapshots/` (removed on clean exit), `backups/` (five newest kept) and `sessions/` (removed on exit). [official docs, claude-directory](https://code.claude.com/docs/en/claude-directory#application-data). `todos/`, `statsig/` and `logs/` are legacy and no longer written.
- Growth per session has no official figure. User reports, cited: about 3.7 MB per session (1.7 GB over about 460 sessions, the ratio is the researcher's arithmetic) and about 0.3 MB per transcript file (298 MB in 1,010 files) in [issue 24486](https://github.com/anthropics/claude-code/issues/24486); one project at 1,114 MB and `debug/` at 734 MB in [issue 24207](https://github.com/anthropics/claude-code/issues/24207); 604 MB of orphaned subagent transcripts in [issue 58154](https://github.com/anthropics/claude-code/issues/58154). These are anecdotes, not a bound.
- Retention. Quote: "The default is 30 days and the minimum is 1; setting `0` fails with a validation error." [official docs](https://code.claude.com/docs/en/claude-directory#cleaned-up-automatically) The setting is `cleanupPeriodDays` in `$CLAUDE_CONFIG_DIR/settings.json`. The sweep is skipped for `claude -p --bare`. Orphaned subagent directories were reported as never swept (issue 58154, a user comment). The sweep has reported failures in both directions (issues 24486 and 90586 for no deletion, user reports).
- Never swept: `history.jsonl`, `stats-cache.json`, `remote-settings.json` and `projects/<project>/memory/`. [official docs](https://code.claude.com/docs/en/claude-directory#kept-until-you-delete-them) `history.jsonl` was 6 MB in one report (issue 24207).
- Docs name three ways to write less: the env var `CLAUDE_CODE_SKIP_PROMPT_HISTORY`, `claude -p --no-session-persistence` and `claude purge <path> --yes`. [official docs](https://code.claude.com/docs/en/claude-directory#plaintext-storage)

### Memory and CPU of running processes

- Official floor: "Hardware: 4 GB+ RAM, x64 or ARM64 processor". [official docs, setup](https://code.claude.com/docs/en/setup) The docs give no per-process figure.
- One idle `claude`: about 181 MB fresh, 266 to 320 MB with plugins, hooks and MCP, 658 MB after a multi-hour session. Cited, one user's measurement, [issue 98420](https://github.com/anthropics/claude-code/issues/98420). Healthy sessions sat at 250 to 320 MB ([issue 111042](https://github.com/anthropics/claude-code/issues/111042)). Ten idle macOS sessions took 5,604 MB RSS, about 560 MB each ([issue 88524](https://github.com/anthropics/claude-code/issues/88524)).
- Failure modes, cited: a long foreground Bash call grew five sessions to 8 to 9 GB each ([issue 111042](https://github.com/anthropics/claude-code/issues/111042)); the embedded `grep` shim reached 14.5 and 21.3 GB ([issue 84960](https://github.com/anthropics/claude-code/issues/84960)); six parallel subagents with per-agent MCP servers reached about 43.5 GB total ([issue 70523](https://github.com/anthropics/claude-code/issues/70523)). Quote: "the **kernel** killed processes because _physical RAM_ was exhausted by process count/aggregate RSS, not heap growth in one process." None is confirmed fixed in every version.
- CPU: idle sessions burning 34 to 130% of one core each, versions 2.1.12 to 2.1.311, open ([issue 19393](https://github.com/anthropics/claude-code/issues/19393)). The changelog lists idle-CPU improvements in 2.1.326 and 2.1.328 ([changelog](https://code.claude.com/docs/en/changelog)). No clean CPU figure for an agentic run exists in any source found.
- Unverified: any official RSS or CPU figure, any report of N instances on a 4 GB and 2 vCPU machine, RSS of the pinned `claude` in this image (no measure was taken), and the issues 87238, 82188, 28763, 41765, 48748, 63196 and 35804, which were read as search summaries only. No Anthropic maintainer statement on footprint was found.

### What N concurrent jobs mean in the 4 GB box

Note 2026-11-26: the box is now a 10 GB guest (pod 4 CPU and 8Gi, ADR-0088) and the agent unit has `MemoryMax=6G`. The figures below were worked out for the earlier 4 GB guest and stay as written.

- Inferred, not part of the design: memory scales as N times 0.3 to 0.56 GB for the `claude` processes (cited range above), plus tool children and MCP servers, plus the guest's own load (guest kernel, systemd, `fleetd`, `dockerd`, the egress proxy, Docker builds in scratch), which is unmeasured. With 1 GB reserved for that load, 3 GB leaves room for 10 idle sessions at 0.3 GB and 5 at 0.56 GB, before any tool child. A job that runs `docker build` or a test suite adds its own children.
- Inferred, not part of the design: 2 vCPU carries one busy job at full speed; two sessions hit by the idle-CPU bug of issue 19393 saturate both cores.
- Inferred, not part of the design: a per-box cap on concurrent Jobs is implied, with a value in the low single digits, and the memory limit of the guest (ADR-0087, memory enforcement inside a guest) decides whether one runaway kills the others. This ADR sets neither.

### Five logins and the 2 GB home

- Logins add no fixed cost. Five empty config directories take 5 times 427 bytes (measured, unauthenticated). Cost comes from sessions, and all five directories share one 2 GB (2,048 MB) home with the User's own files.
- Inferred, not part of the design: at the cited 3.7 MB per session, the home holds at most about 553 sessions (2,048 / 3.7) with nothing else on it, about 110 per login across five. At the cited 0.3 MB it holds about 6,800. With the 30 day default sweep, 553 retained sessions allow about 18 sessions per day across all logins; M jobs per login per day, summed over five logins, must stay below that at the high figure.
- Inferred, not part of the design: transcripts, `debug/` and `file-history/` dominate, and a single large project can exceed the whole home (1,114 MB in issue 24207). A per-job config directory on the home, as the plan's SBX-5 describes for the login file link, multiplies the directory count by the Job count and writes the transcripts there; whether per-job directories sit on the home or on scratch is not fixed. Transcripts on scratch are lost when the pod goes.
- Inferred, not part of the design: a retention setting shorter than 30 days, written to each login's `settings.json`, and `--no-session-persistence` for Jobs bound the growth. Neither is decided here.
