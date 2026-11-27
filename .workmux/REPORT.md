# Report: live box restore failure

## Status
Diagnostics built; root cause not proven. No capability added.

## Root cause
Proven from the live log: the restore child exited 1 with `BackupError::Io` (fleetd maps only that to "backup file operation failed"). The kind was dropped because `Exec::restore` sent child stderr to null and the restore failure carried no place.

Derived, unproven candidates, in order of likelihood:
1. Install step. `install` renames each top-level `.claude*` entry into `old/`. Renaming a directory to another parent needs write permission on the directory itself. A top-level directory in the home that uid 2000 neither owns nor can group-write (any `.claude*` dir other than the 2775 `.claude-logins`) fails with `PermissionDenied`.
2. Unpack step. `chown_logins` runs `lchown` to the login gid on the unpacked tree; it works only while the unit holds `fleet-login` as a supplementary group.
3. EXDEV: staging sits inside the home, so it shares the filesystem unless `.claude-logins` is its own mount. Unverified.
Ruled out from code: staging outside `ReadWritePaths` (it is under the home), and the extractor creating files as uid 2000 in its own staging (always writable).

## Fix
Diagnostics only: `fleetd box-backup restore` prints `io_kind`, `where` and `step` on stderr; `Exec::restore` drains and parses it like collect and logs `io_kind`, `where`, `step`. I found no cause provable from code, so I changed no restore behaviour. Next live failure names the step; then fix it.

## Tests
- `a_failed_install_names_the_stage_and_the_entry_class` (box_backup.rs): install failure yields `step=install` and `where=logins`.
- `a_child_report_yields_only_the_class_and_the_count` extended with `step=`, including a hostile `step=/x`.
- fmt and `clippy -p fleetd --all-targets -D warnings` clean.

## Unverified
Everything about the live box. nextest result: see final message.
