# Report: restore fails at step=staging (turn 2 fixes in; verification below)

## Home owner and mode on a managed Kata box
- The home is a PVC mounted at `/home/box`: `crates/fleet-server/src/boxes/spec.rs:369-375` (volume `home` from `home_pvc_name()`), `spec.rs:395` (`mount(VOLUME_HOME, config.home_mount_path(), false)`), `crates/fleet-server/src/boxes/config.rs:268` (`/home/box`).
- The pod spec sets no `fsGroup`, no pod or container `runAsUser`, no init container: container `security_context` is only `privileged: true` (`spec.rs:382-385`), `PodSpec` is otherwise default (`spec.rs:405-436`).
- Nothing in the image chowns the mount: `deploy/sandbox/image/box-enroll.sh` and `docker-data.sh` never touch `/home/box`. `useradd --create-home` (`deploy/sandbox/image/Dockerfile:77`) makes `/home/box` box:box 0755 in the image layer, which the PVC mount shadows.
- Only `.claude-logins` is set up inside the volume, by tmpfiles: `d /home/user/.claude-logins 2775 root fleet-login` (`deploy/tmpfiles.d/fleet.conf:3`, rewritten to `/home/box` at `Dockerfile:78`).
- Inferred, unverified: a fresh PV filesystem root is root:root 0755, so uid 2000 cannot create entries in the home. The new `dir_uid`/`dir_gid`/`dir_mode` log fields prove it on the next live failure.

## Fix (turn 2: review findings)
- Staging location (`box_backup.rs` `restore_placed`): in the home when the child can write it (old behaviour, wholesale `.claude-logins` replace, no EXDEV). In `.claude-logins` only when the home is unwritable and `.claude-logins` is a real directory; then logins merge child by child.
- SEC-001: `Staging` (`archive.rs`) creates the root 0700 and records dev and ino. `adopt` opens it `O_NOFOLLOW|O_DIRECTORY` and requires owner == euid and mode 0700; the set dirs (new, old, ids, discard, added, logins/*) get the same check. A stale staging that fails is skipped by `remove_stale_staging`, never rolled back or removed. Rollback moves by identity only.
- SEC-002: cheaper fix. `verify()` re-checks dev, ino, owner and mode 0700 before each install and rollback batch. Residual race: the check and the rename resolve the path separately. Recorded in ADR-0131. Installing through the staging fd was not done: it means rewriting every rename as `renameat`.
- Bug High: a login child that cannot be moved aside (EACCES or EPERM, foreign owner or sticky bit) is skipped and reported as `logins`; the restore goes on.
- Bug Medium: rollback also moves entries that had no old counterpart (an `added/<name>` marker is written before the rename) to discard by identity.
- Low: login readers already ignore `.fleet-restore-*` because the dot is outside the login name grammar; `excluded` also refuses the prefix directly under `.claude-logins`. The server takes at most 8 skipped values before dedup (proto comment says 8). The CLI prints `unknown` for an unspecified or unrecognised value. A symlinked `.claude-logins` is unsupported and treated as absent (ADR-0131).
- Decisions appended to `docs/decisions.md`; the "always merge" entry is corrected.

## Tests (nextest, via test agent)
fleetd `test(box_backup)`: 46 pass. fleet-cli `test(backup)`: 11 pass. fleet-server broker lib: 3 pass. Clippy `-p fleetd -p fleet-cli -p fleet-server --all-targets -D warnings` clean, fmt clean.
New in turn 2: planted stale staging not rolled back; foreign-owned login child skipped, restore succeeds; unwritable-home staging choice; added-child rollback; swapped staging root refused; CLI prints `unknown` for unspecified and unrecognised values.

## Unverified
- Real owner/mode of the live home (inferred root:root 0755). The next failure's `dir_*` fields show it.
- Postgres tests in fleet-server (RPC tests updated for the new field, not run here); workspace clippy beyond fleetd; fleet-core had no matching tests.
- Tests that need a non-root user skip under root.
- Red-first was not run separately; tests were written against the new API.
- With a root-owned home, `.claude.json` and `.claude` stay unrestored: the live box still lacks those until the home mode is fixed in provisioning.
