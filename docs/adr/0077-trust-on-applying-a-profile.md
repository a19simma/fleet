# Trust on applying a downloaded Profile

Status: Proposed 2026-11-15. Built: `fleet profile pull` verifies before it stores, and `fleet profile use` refuses with exit 5 a foreign Profile, `allow` rules, skill and subagent frontmatter grants and imports outside the Target unless `--trust` is passed. Builds on 0034, 0035, 0052, 0063, 0075 and 0076.

## Context

On a Box, fleetd applies a Profile under the Floor and with the Box's credentials. On a user's machine, `fleet profile use` applies a Profile without the Floor and with the user's own credentials. ADR-0052 lets a user read another user's shared Profile, so one shared Profile with `allow: ["Bash"]` could grant that rule on every machine that applies it.

## Decision

- **Integrity before store.** `pull` recomputes the canonical bytes and the hash, refuses unless they equal the received bytes and the reply hash, and for `--from-batch` the Job pin. It re-validates with the shared validator, as fleetd does (ADR-0035). Only then does it write the object.
- **Foreign Profiles need `--trust`.** A Profile whose owner is not the caller applies only with `fleet profile use --trust`. Without it `use` exits 5 with a fixed message.
- **`deny` always applies.** It only tightens.
- **`allow` applies only with `--trust`.** This holds for the caller's own Profiles too.
- **Frontmatter grants count as `allow`.** `allowed-tools`, `permissionMode` and `hooks` in the YAML frontmatter of any skill file or subagent file grant what an `allow` rule grants. Without `--trust`, `use` refuses each with exit 5 and leaves the Target unchanged. The frontmatter is read with a YAML parser that resolves aliases and tags, joined with a line scan; frontmatter that does not parse is refused the same way.
- **Imports in `claude_md`.** An `@` import line pointing outside the Target is flagged in the diff and applied only with `--trust`, since the agent reads the imported file.
- **Show before apply.** `use` on a foreign Profile prints the full diff first, text sanitised with `fleet_core::text`.

## Consequences

- A Profile that won a Batch because of an `allow` rule needs `--trust` to behave the same on a laptop.
- The ADR-0052 publish gap stays: a non-owner sees every version, drafts included.

## Alternatives rejected

- **Apply the Floor deny set locally.** The Floor exists because fleetd publishes branches and brokers fetches, which a laptop does not do.
- **Refuse foreign Profiles outright.** Sharing is the point of ADR-0052.
- **Never apply `allow` locally.** A Profile would act differently on the laptop than in its Batch.
- **No gate.** One shared Profile could grant `Bash` on every machine that applies it.
