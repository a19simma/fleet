# Local profile store and checkout

Status: Proposed 2026-11-15. Built in the `fleet` CLI: the store, every `fleet profile` verb below, Drift with `--capture-drift` and `--discard-drift`, Baseline, the journaled switch and the path guard. Not built: the warning in `use` when a `claude` process is visible. Builds on 0034, 0035, 0052, 0063 and ADR-0078 (Catalog removal). Pairs with 0076 (Projection), 0077 (trust on apply) and 0079 (shared pull).

## Context

A user tunes Claude Code on a laptop, wants to keep several versions of that setup, share one through the Fleet server, and switch between them. The server already stores Profiles as immutable canonical JSON keyed by Profile hash (ADR-0035). Nothing on the user's machine holds Profile versions or applies one to the Claude Code user config dir.

## Decision

- **Local profile store.** The `fleet` CLI keeps a per-machine, content-addressed store of Profile versions. Each object is the canonical Profile bytes under its Profile hash, the same bytes and hash the server uses, so a pulled version and a pushed one compare byte-equal offline. The object is keyed by the Profile hash alone: no item digests and no effective hash. Every Profile carries its content inline since ADR-0078 (Catalog removal), and the laptop never stores Platform or Box layers (ADR-0080). Objects are read-only and verified against their hash on every read.
- **Store root.** `$XDG_DATA_HOME/fleet/profiles`, else `~/.local/share/fleet/profiles`. `--store <dir>` and `FLEET_PROFILE_STORE` override it; the flag beats the environment variable. The root is made absolute once at config resolution. The store never lives under `~/.config/fleet`, which holds the API token.
- **Layout.** `lock` (advisory, single writer), `objects/<hash>.json`, `refs.json`, and per Target `targets/<target-id>/` with `active`, `manifest.json`, `journal.json` (present only during a switch) and `aside/<txn-id>/`. `<target-id>` is the sha256 of the absolute, canonicalised Target path.
- **Local ref.** A name pointing at one Profile hash with its origin: `local`, or the server URL, owner, Profile name and version it came from. A ref pulled from a Batch also records the Batch and Job ids.
- **Target and Active profile.** A Target is a config root the store applies into. Version 1 has one: the Claude Code user config dir, `$CLAUDE_CONFIG_DIR` else `~/.claude`. Each Target has one Active profile, recorded in a pointer file replaced by write-to-temp and rename.
- **Apply by copy.** `fleet profile use` copies owned files into the Target and merges owned keys into `settings.json` (ADR-0076 says which), then records an Applied manifest: every file and settings key written, with the sha256 of the bytes written.
- **Drift.** A Target file or owned settings key whose current hash differs from the Applied manifest. `use` refuses on Drift with exit 4. `--capture-drift <name>` captures the live state as a new Local ref first, then switches. `--discard-drift` overwrites it.
- **Baseline.** Before the first `use` on a Target, the CLI captures the paths the new Profile will write as the Local ref `baseline`. `fleet profile restore` applies it.
- **Unowned files.** Only manifest entries are moved or deleted. For a path the Profile wants and the manifest does not own: absent, write it; present and identical, adopt it; present and different, exit 4 unless Baseline holds it. One exception: a Profile skill overwrites an unowned local skill dir of the same name, and the Baseline taken before the first `use` keeps the old copy restorable.
- **Journaled switch.** Take the lock, run recovery if a journal exists, verify and validate the object, compute the plan and the Drift check (`--dry-run` stops here), stage new files in `<T>/.fleet-stage-<txn>/`, write the journal with fsync, rename each owned path aside then rename the staged path in, merge `settings.json` by writing a temp file beside its resolved path and renaming, write the manifest and the pointer, mark the journal committed, then remove aside, stage and journal. Recovery rolls back before `committed` and rolls forward after it. `fleet profile recover` runs it on demand, and every write verb runs it first.
- **Commands.** Under the existing `fleet profile` noun: `capture`, `local`, `push`, `pull`, `use`, `current`, `diff`, `rm`, `restore`, `recover` and `gc`. `pull` runs the shared pull of ADR-0079. `push --all` sends every Local ref except Baselines and refs with pull or Batch provenance, changed or not, and lists each skipped ref as `baseline` or `pulled`. `pull --all` fetches the latest version of every readable Profile. `rm` refuses the Active ref and Baseline without `--force`. `gc` removes objects no ref names, under the store lock. Local-only verbs open no connection. Every write verb takes `--dry-run`.
- **Exit codes.** 4 is a local conflict: Drift, unowned file collision, store lock held, journal needs recovery. 5 is refused content: secret found, cap exceeded, hostile path, hash mismatch, validation failure. Each cause prints its own fixed message and never echoes file content or a server-supplied path.
- **Paths.** Every Profile path is checked before any write: no `..`, absolute, backslash, empty or dot component, leading dot, ADR-0063 reject characters, byte-cap overrun, case-fold or NFC collision, or Windows reserved name, on every OS. Symlinks inside the Target and the store are refused. The one exception is a top-level `settings.json` symlink, resolved once and written at the resolved path, and only when that path is inside `$HOME`.
- **Platforms.** macOS and Linux ship first. The design avoids symlinks and replaces directories by rename-aside then rename-in, so it carries to Windows unchanged.

## Consequences

- Editing an applied file no longer edits the Profile. The edit shows as Drift until captured or discarded.
- Permission entries Claude Code adds on approval are user-owned and survive every switch (ADR-0076).
- A running Claude Code session can read a half-switched Target. `use` warns when a `claude` process is visible. Inferred, not part of the design: no lock exists between Fleet and Claude Code.
- Objects stay until `gc`, so removing a ref frees no disk on its own.

## Alternatives rejected

- **Symlink the whole Target dir.** `~/.claude` also holds credentials, sessions, history, projects and plugins. Swapping the dir moves all of them.
- **Symlink each owned file.** Claude Code replaces a symlinked settings file on save, symlinked skill folders are not discovered reliably, Windows symlinks need Developer Mode or extra privilege, and an edit through a symlink mutates an immutable store object.
- **Switch `CLAUDE_CONFIG_DIR` per shell.** Each profile dir would need its own login, MCP servers and history. Kept as a possible opt-in isolated mode later.
- **Auto-capture Drift on every switch.** Fills the store with noise versions.
- **Overwrite Drift.** Loses work.
