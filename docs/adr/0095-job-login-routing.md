# Job login routing

Status: Proposed 2026-11-20. Built and wired in submit, claim and the fleetd runner; a login Job runs only on a box whose fleetd has `FLEETD_LOGINS_DIR`, which no image sets yet (ADR-0094). Blocked on a systemd box while `deploy/fleetd-systemd.service` sets `ProtectHome=yes` and the logins root is under `/home` (`deploy/boxes/README.md`). Built: the `jobs.claude_login` column, submit validation, the claim filter, the fleetd runner env, `fleet submit --login` and `--no-login`, and the box and login lines of `fleet status`. Not built: login inheritance for CI fix Jobs, batch submit and the web submit form. Builds on ADR-0069, ADR-0087, ADR-0089 and ADR-0094. Amends ADR-0044 (the Claude runner sets no token variable for a login Job).

## Context

A Claude login lives in one User's Managed Box (ADR-0094). A Job that uses it must run in that box, as that User, with the matching config directory. The earlier text of ADR-0087 had the runner link the login file into a per-job directory under a lock. The owner decided on 2026-11-20 that many Jobs per login run at once, with no one-per-login gate.

## Decision

- **The Job names its login.** `SubmitJob` gains `claude_login`, a nullable `jobs.claude_login text`. A Job with it set is a **Login Job**.
- **Chosen at submit or defaulted.** `fleet submit --login <name>` names it. Without the flag the CLI uses the User's only ready login. It refuses when the User has several ready logins and none is chosen, and when logins exist and none is ready, with a fixed hint that names `--no-login`. A User with no login, or a server that answers `UNIMPLEMENTED` to the login list, submits with no login, exactly as before logins existed, and needs no flag. Any other failure of the login list (no box, a token that cannot list logins, an unavailable server) refuses until the User passes `--no-login`, the explicit opt-out for a User who wants a stored credential. `--login` is refused with an agent other than Claude. After a submit that named a login, the CLI compares it with the login the Job carries. On a mismatch it prints the Job id, the cancel command and a fixed warning, and exits non-zero. The CLI resolves the default only for a Claude Job. The server validates the name once at submit: the login exists, is the submitter's and is `ready`. Unknown and `auth_failed` logins are refused with fixed texts.
- **Only the owner's Managed Box claims it.** The claim filter admits a Login Job only to a box whose token is bound to the Job's owner and whose name class is `sbx-<n>` (ADR-0089). A Static Box and another User's box skip it and the Job stays queued.
- **The runner sets the directory and no token.** fleetd sets `CLAUDE_CONFIG_DIR=~/.claude-logins/<name>` for the Job's agent and sets no token variable. The Job uid has group read on the login directory (ADR-0087). fleetd sets the group and mode 0750 on the directory only when `job_gid` is set, and leaves the directory unchanged otherwise. It opens the directory relative to the logins root with `O_NOFOLLOW` and `O_DIRECTORY` and changes group and mode through that descriptor, so a symlink at the login name refuses the Job with `login directory is not available` and never changes the link target. The status sweep opens each name the same way before it runs `claude auth status`. When the last Job holding the directory ends, fleetd sets the mode back to 0700. It opens no file inside (ADR-0094), so a `.credentials.json` of mode 0600 stays unreadable to a Job uid that differs from the owner.
- Open, not part of the design: who owns the logins directory, and how a Job uid reads a `.credentials.json` of mode 0600. When fleetd is not the owner, `fchown` fails with `EPERM` and the Job fails with `login directory is not available`. The maintainer decides both. Running `claude auth status` as fleetd inside a directory the box user writes is a code-execution path for that user. Running it as the directory owner in a transient unit is the proposed direction, undecided. A per-Job read-only copy of the credential is ruled out. Orchestrator research, not checked against the issues here: Claude Code refreshes the token itself and writes it back to `.credentials.json`, refresh tokens appear to rotate, and a refreshing copy would invalidate the refresh token in the original and in every other copy (anthropics/claude-code issues 56339, 108871, 91009). Claude Code's own race fixes assume every process shares one file. The two options left are sharing the login directory itself with the Job account, and a box-local setup token. The maintainer decides. Nothing here is built until then.
- **Many Jobs per login.** Concurrent Login Jobs on one login share the directory. There is no one-per-login gate and no lock. Limit state stays per login (ADR-0087).
- **Concurrent refresh is a spike.** The concurrent-refresh spike runs two `claude -p` processes on one directory across 2.5 access-token lifetimes on the pinned version. It blocks no task. Revisit only if heavy use shows refresh clashes. The fallback is a per-login lock file in fleetd, recorded here when built.
- **Status.** `fleet status` shows the box and the login of a Job.
- **No pool credential.** A Login Job draws no agent credential from the pool selection of ADR-0086. `GetJobCredentials` releases only the forge credential for it and writes no `job_credential_pick` row.

## Alternatives rejected

- One Job per login at a time. The owner decided against the gate: it queues a User's Jobs behind each other for a risk that is unverified.
- A lock file in fleetd now. It serialises Jobs for a clash nobody has seen. It stays the fallback.
- A per-job copy of the login directory. It copies a secret into every Job directory and breaks coherent refresh.
- A token variable from a stored token. That is the path ADR-0087 deprecates.

## Consequences

- A Login Job waits while its owner's box is not `ready`. It never runs on a Static Box.
- Two Jobs may refresh one login at the same moment. If Claude Code does not coordinate this, a Job can fail with an auth error and the login can go `auth_failed` until the User signs in again. The concurrent-refresh spike measures it.
- The Job table, the claim query and the submit validation change in one migration and one claim-path test set. A security-boundary test shows a Static Box and another User's box never claim a Login Job.
