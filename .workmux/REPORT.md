# Report: restore fails at step=staging (milestone 1: provisioning proven, fix in progress)

## Home owner and mode on a managed Kata box
- The home is a PVC mounted at `/home/box`: `crates/fleet-server/src/boxes/spec.rs:369-375` (volume `home` from `home_pvc_name()`), `spec.rs:395` (`mount(VOLUME_HOME, config.home_mount_path(), false)`), `crates/fleet-server/src/boxes/config.rs:268` (`/home/box`).
- The pod spec sets no `fsGroup`, no pod or container `runAsUser`, no init container: container `security_context` is only `privileged: true` (`spec.rs:382-385`), `PodSpec` is otherwise default (`spec.rs:405-436`).
- Nothing in the image chowns the mount: `deploy/sandbox/image/box-enroll.sh` and `docker-data.sh` never touch `/home/box`. `useradd --create-home` (`deploy/sandbox/image/Dockerfile:77`) makes `/home/box` box:box 0755 in the image layer, which the PVC mount shadows.
- Only `.claude-logins` is set up inside the volume, by tmpfiles: `d /home/user/.claude-logins 2775 root fleet-login` (`deploy/tmpfiles.d/fleet.conf:3`, rewritten to `/home/box` at `Dockerfile:78`).
- Inferred, unverified: a fresh PV filesystem root is root:root 0755, so uid 2000 cannot create entries in the home. The new `dir_uid`/`dir_gid`/`dir_mode` log fields prove it on the next live failure.

## Fix
- Restore stages inside `.claude-logins` when it exists, else in the home (`crates/fleetd/src/box_backup.rs`).
- `.claude-logins` merges child by child (`archive.rs` `Set::logins`), so it needs only that directory writable. Other top-level entries install only when `accessat(W_OK|X_OK, EACCESS)` on the home passes; else skipped by class (`logins`, `claude_dir`, `claude_json`, `other`).
- Classes travel: child stderr `skipped_place=` -> `Exec::restore` `Restored` -> worker -> `ReportBoxBackupResultRequest.skipped` -> broker -> `BoxBackupInfo.skipped` in the `RestoreBoxBackup` reply -> `fleet box restore` prints `left out, the box home is not writable: ...`. Proto fields are additive.
- Failure report adds `dir_uid=`, `dir_gid=`, `dir_mode=` (octal), parsed strictly (digits only, bounded length) in `exec.rs` and logged by fleetd.
- A staging dir directly under `.claude-logins` is excluded from collect and refused on extract.
- No capability added. Decisions appended to `docs/decisions.md`; ADR-0131 updated.

## Tests (nextest, via test agent)
fleetd `box_backup`: 41 pass. fleet-server broker lib: 3 pass. fleet-cli backup/restore: 15 pass. Clippy `-p fleetd --all-targets -D warnings` clean, fmt clean, private scan prints nothing.
New: unwritable home installs logins and skips the rest; writable home skips nothing; staging failure carries uid/gid/mode; stale login staging removed; strict dir/skipped parse; worker reports classes; broker reply carries classes; CLI prints classes; child integration test for an unwritable home.

## Unverified
- Real owner/mode of the live home (inferred root:root 0755). The next failure's `dir_*` fields show it.
- Postgres tests in fleet-server (RPC tests updated for the new field, not run here); workspace clippy beyond fleetd; fleet-core had no matching tests.
- Tests that need a non-root user skip under root.
- Red-first was not run separately; tests were written against the new API.
- With a root-owned home, `.claude.json` and `.claude` stay unrestored: the live box still lacks those until the home mode is fixed in provisioning.
