# Projection between Claude Code user config and Profile

Status: Proposed 2026-11-15. Built: `fleet profile capture` and `fleet profile use` call the Projection in `fleet_core::profile::projection`, and fleetd applies each Job bundle through the same plan builder. Builds on 0034, 0048, 0054, 0063, 0075 and ADR-0078 (Catalog removal). Pairs with ADR-0079 (shared pull) and ADR-0080 (layers).

## Context

ADR-0075 stores Profiles locally and applies them to a Target. Something has to map Claude Code's user config files to Profile fields and back, and decide what never crosses. `settings.json` holds hooks, MCP servers, env and an API key helper next to the keys a Profile carries.

## Decision

- **Projection.** A pure module in `fleet-core` with two functions. Capture reads a file tree snapshot of a Target into a Profile plus a report of dropped items. Apply plan turns a Profile into a list of owned file writes and one keyed settings merge.
- **Target kinds.** The Projection is the one apply plan builder of ADR-0079 and serves both Target kinds through a `TargetKind`. The `User` kind is the Claude Code user config dir, applied by `fleet profile use`. The `JobBundle` kind is fleetd's per-Job `CLAUDE_CONFIG_DIR` and shares the same path guard, `fleet_core::profile::local_path`.
- **Allowlist.** Only these mappings exist:

| Profile field | Target path | Owned unit |
|---|---|---|
| `claude_md` | `<T>/CLAUDE.md` | whole file |
| `skills[n]` | `<T>/skills/<name>/<path>` | whole skill dir, per skill name |
| `subagents[n]` | `<T>/agents/<name>.md` | whole file, per subagent name |
| `context_files` | `<T>/fleet-ctx/<path>` plus a block of `@fleet-ctx/<path>` lines at the end of `CLAUDE.md` between fixed marker lines | dir and block |
| `model`, `settings.model` | `settings.json` key `model` | key |
| `allow`, `deny`, `settings.permissions` | `settings.json` `permissions.allow` and `permissions.deny` | each entry |
| `settings.attribution` | `settings.json` key `attribution` | key |

- **Dropped on capture.** `hooks`, `mcpServers`, `env`, `apiKeyHelper` and every other settings key are dropped and reported, one line each. `~/.claude.json` and `.credentials.json` are never read. Dot files, binary files and symlinks in skill dirs are refused or dropped and reported.
- **Apply touches owned units only.** Unowned files and settings keys stay as they are. Permission entries are owned per entry: apply takes the set union with the user's entries, so approvals Claude Code records survive switches and never count as Drift.
- **Fields with no local meaning.** `prompt_prefix`, `prompt_template`, `max_turns`, `max_budget_usd`, `env_flags`, `tools` and `authored_prompt` are stored and shown by `fleet profile current`, never applied. Capture never emits `tools` (ADR-0048, ADR-0054).
- **Skill collisions.** A Profile skill overwrites an unowned local skill dir of the same name. The Baseline from ADR-0075 keeps the old copy.
- **Profile layer only.** Apply writes the Profile and nothing else. The Platform and Box layers (ADR-0080) apply on the laptop only behind `fleet profile use --with-layer [<box>]`, default off. Capture never reads a layer back into a Profile.
- **Subagents.** The `subagents` field is part of the v4 Profile hash domain. Capture reads each `<T>/agents/<name>.md` as one subagent, under the same path, cap and secret checks as skills.
- **Secrets.** Capture runs `Profile::validate` and a CLI scan with the `fleet_core::redact` patterns over every captured text. A hit refuses the capture with exit 5 naming the file and field, never the value. Nothing is redacted, since a redacted file differs from what the user tested. Both checks are best-effort lints (ADR-0034).
- **Managed block.** A `claude_md` that contains a marker line is refused, so a Profile cannot forge block boundaries. Apply parses `CLAUDE.md` into the text before the block, the block and the text after it, and renders the three back byte for byte. Removing the block joins the text around it with one newline. A switch from a Profile that owns only the block to one that owns the whole file, while user text sits outside the block, is refused as a conflict unless the Baseline captures that text first.
- **`AGENTS.md`.** For runners other than claude, the plan writes `AGENTS.md` with the context text inline and no import lines (ADR-0080). The instruction cap applies to `AGENTS.md` only for a Target kind that writes it.

## Consequences

- A captured Profile carries no MCP servers, hooks, env or API key helper, so a user who relies on them keeps them outside the Profile.
- Capture then apply then capture yields the same Profile for every allowlisted field.
- Batch-only fields round-trip through the store unchanged and have no effect on the laptop.

## Alternatives rejected

- **Copy `settings.json` whole.** Ships hooks, MCP env tokens and the API key helper.
- **Redact secrets on capture.** The stored Profile would silently differ from what the user ran.
- **Own `permissions.allow` as one key.** Each switch would erase the user's approvals.
