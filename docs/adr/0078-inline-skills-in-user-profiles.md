# Remove the Catalog: Profile content is inline only

Status: Proposed 2026-11-15. Built: inline `subagents`, the v4 hash domain, the Selection refusal on save, the conversion at server startup (`main.rs`) and `fleet-server admin catalog-convert --dry-run`, the removal of the Catalog RPCs, pages and `fleet profile item`, migrations 0051 to 0054, the one-shot conversion run row, `ListInlineContent` and `fleet admin inline list` and `show`. Not built: migration 0055, which drops `catalog_items`. Supersedes ADR-0053. Amends ADR-0034 (what a Profile holds) and ADR-0035 (hash domains). Builds on ADR-0052, ADR-0054, ADR-0063 and ADRs 0075, 0076 and 0077.

ADR-0053 moved skills, subagents, tools and context into an admin-curated Catalog and turned a Profile into a Selection over it. A user who captures a local Claude Code config (ADR-0076) holds skills and context files that no Catalog item carries, and a Profile pushed from a laptop (ADR-0075) has to mean the same thing on a Box. The user decided to remove the Catalog. Every Profile holds its content inline.

## Decision

### Profile content is inline

A Profile carries its own content in these fields, one per former Catalog kind:

| Catalog kind | Inline home |
|---|---|
| `skill` | `skills` (ADR-0034) |
| `context` | `context_files`, at ctx path `<name>.md` |
| `tool` | `tools`, only when the owner holds `profile:tools` (ADR-0054) |
| `subagent` | new Profile field `subagents`, entries of `{name, body}` |

Inline content passes the shared validator, the hostile-text set (ADR-0034, ADR-0063) and the strict path guard of ADR-0077.

### Hash domain v4

A Profile that carries `subagents` hashes under a new domain, `fleet-profile-v4\0`. The v1, v2 and v3 domains stay readable, so every stored hash and every Job pin stays valid. The server writes no new v3 row.

Built: a Profile hashes under v4 when it carries `subagents` or turns the Platform layer off (ADR-0080). Any other Profile keeps the v1 to v3 domain its content names.

### Save refuses a Selection

A Profile save with a non-empty Selection is refused with one fixed message. The message echoes no item id.

### Conversion of existing Profiles

The Selection is an opt-out list: every enabled Catalog item reaches every Profile, including v1 and v2 Profiles that never stored a Selection. Each existing Profile therefore gets one new Profile version that copies inline every enabled item it did not switch off, mapped by the kind table above. A Profile whose converted content equals its latest version gets no new version. Each Profile ends with one outcome: `converted`, `unchanged`, or `skipped` with the reason `name_clash`, `path_guard` or `invalid`.

- A `tool` item is copied only when the owner holds `profile:tools`. Otherwise the tool is dropped, the rest of the Profile converts, and the drop is counted in `tools_dropped`. The migration 0052 CHECK still lists the reason `tools_not_granted`, which no run writes.
- Conversion runs at server startup under a Postgres advisory lock. A marker row per Profile (migration 0052) records its outcome, and one `catalog_conversion_run` row ends the conversion: an applying run writes it, with zero Profiles too, and once it exists a later start converts nothing. A Profile saved with content after the run therefore keeps that content.
- A Catalog row that fails to decode is skipped and counted, and startup goes on.
- `fleet-server admin catalog-convert --dry-run` reports what conversion would write, skip and drop, and writes nothing.
- A converted Profile that fails the strict path guard, or whose copied item clashes with an existing inline name, is skipped and reported. It is never half-written: the Profile keeps its old latest version.

A Job submitted after the conversion from a skipped Profile runs without the Catalog items. The conversion report names each skipped Profile and the reason it was skipped. Inferred, not part of the design: the startup conversion logs counts only, the names come from `fleet-server admin catalog-convert --dry-run`, and nothing tells the Profile owner or a submitter at submit.

### Jobs and the legacy snapshot

The submit snapshot (ADR-0053) is deleted. A Job queued before conversion keeps its snapshot. Old Jobs keep `snapshot_catalog` for display. fleetd keeps applying a legacy snapshot only for Jobs submitted before the conversion; a Job submitted after it carries no snapshot items.

### Removal

The Catalog RPCs, the Catalog web pages, the `fleet profile item` CLI and the submit snapshot are deleted. `fleet profile prompt` stays. The inline-versus-Catalog precedence rule goes with them, as does the Catalog part of a `ResolveProfile` read. `fleet_core::catalog::resolve` stays while a stored Job carries a legacy snapshot: fleetd calls it to queue the Kimi dropped-subagent notes (`crates/fleetd/src/agent/notes.rs`).

Migrations are numbered up front:

| Migration | Content |
|---|---|
| 0051 | layer tables (ADRs 0080 and 0081) |
| 0052 | conversion marker |
| 0053 | `batch.with_box_layer` (ADR-0080) |
| 0054 | `batch.box_layer_ref_set` and `batch.box_layer_ref_hash`, the Box layer reference of a Batch (ADR-0080) |
| 0055 | drop `catalog_items` |

Migration 0054 took the number first planned for the drop, so the drop moved to 0055. Migration 0055 refuses to run while any skipped Profile is unresolved or any unfinished Job carries snapshot items. An operator resolves every skipped Profile before the drop: its owner saves a fixed version, or an admin records the skip as accepted.

### Skills sync with the Profile

`fleet profile push` and `pull` (ADR-0075) carry inline content with the rest of the Profile. On Apply to a Target, a Profile skill overwrites an unowned local skill of the same name. The Baseline, captured before the first Apply to a Target, keeps the old copy, and restoring it brings that copy back.

### Admin review covers all inline content

The Catalog was the admin review point for shared content. Its replacement is an admin-only RPC `ListInlineContent` that lists inline skills, context files, tools and subagents across user Profiles. The view is CLI-only. Any other caller gets `PERMISSION_DENIED`. Built: the listing covers those four kinds and not `claude_md`. A Profile whose stored blob fails to decode is flagged `unreadable` in the reply, and the listing goes on past it.

## Consequences

- Capture and push work for every user, offline, with no admin step.
- A Profile hash covers everything a Job runs from that Profile. Two machines that hold one hash hold the same content.
- Content is stored per Profile again. Blob storage is keyed by hash and insert-only (ADR-0035), so identical Profiles share one blob.
- An admin loses the switch that put one item into every Profile. Shared content now spreads by copying.
- Conversion changes the latest version of every Profile once. Old versions and their hashes stay readable, and Jobs pinned to them keep running.
- A local Apply can replace a hand-made skill of the same name. The Baseline is the recovery path.

## Considered and rejected

- **Keep the Catalog and add inline skills beside it**, with inline content taking precedence on a name clash. It keeps two sources for one skill name, and fleetd today refuses that clash (`ApplyError::Collision` in `crates/fleetd/src/profile_apply.rs`), so every Job path needs a precedence rule.
- **Freeze the Catalog** and keep resolving it for old Profiles. A Profile hash then still does not cover what runs, and pull on a laptop needs a resolve step.
- **Per-user Catalog items.** It needs a new table, ownership, visibility and RPCs for the result inline content gives.
- **Refusing Apply when a local unowned skill has the same name.** The user decided against it: the Profile is the source of truth and the Baseline keeps the old copy.
