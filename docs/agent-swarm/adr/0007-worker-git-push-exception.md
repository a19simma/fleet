# Worker git push exception

The global rule in `opencode/AGENTS.md` says never push. A Job must push its Result branch, since results leave the Box only through git remotes.

## Decision

The Git bullet in `opencode/AGENTS.md` says never push except when the environment has `SWARM_BOX=1`. In that case a worker may push its own branch, and the branch name starts with `swarm/`.

- **Setting the variable.** `box.env` sets `SWARM_BOX=1`. The job wrapper must export it too. The wrapper, `fleet-job`, is deferred to Phase 1.
- **Guidance, not enforcement.** The `CLAUDE.md` rule steers the model. It stops nothing.
- **The guard.** A GitHub ruleset on the swarm repos blocks pushes to the default branch. Its bypass list holds no admin and no agent identity.

## What the user must create

- The ruleset on each swarm repo, targeting the default branch, with the bypass list empty.

## Unverified

- Whether rulesets work on the user's GitHub plan for these repos.
- Whether a PAT owned by a repo admin bypasses the ruleset.

Phase 0 tests both with a push to the default branch from a Box. Until then the guard is unproven.

## Consequences

- A worker that ignores the rule can push a `swarm/` branch and, if the ruleset fails, the default branch.
- Precondition: every swarm repo needs the ruleset before a Box gets a PAT for it. Ruleset availability on a personal (a19simma) repo plan and whether an admin-owned PAT bypasses it are unverified, check in Phase 0.

## Considered and rejected

- **Keep never-push and pull results by hand.** Breaks the model that results leave the Box through git remotes.
- **Rely on the CLAUDE.md rule alone.** Guidance gives no guarantee.
