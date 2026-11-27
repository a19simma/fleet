# Report: box backup PermissionDenied, round 2

## Root cause
Not proven from the box; derived from the code. Unverified until the next log shows `where`.

- Collect runs as uid 2000 (`box`) with group fleet-login and an empty capability set (`exec.rs` `unit_args`).
- On the sandbox image every login actor is uid 2000: `FLEETD_LOGIN_USER=box`, status user defaults to it, the sign-in shell runs as it. Those files are readable.
- Files written by any other uid are not. Claude writes `.credentials.json` with mode 0600 under the writer's uid regardless of umask (the shell scripts set umask 007/077, which does not help a mode Claude sets itself). Agent jobs run as `fleet-job` with `SupplementaryGroups=fleet-login` and write the login dir (`fleet-agent@.service`), so a token refresh leaves a 0600 `fleet-job:fleet-login` credential. The box uid is in fleet-login but 0600 grants the group nothing.
- A credential denial is not skippable (`archive.rs` `skippable`), so the collect exits 1 with `io_kind=PermissionDenied`, matching the log.

## Fix
The collect unit gets `AmbientCapabilities=CAP_DAC_READ_SEARCH` and a bounding set of that one capability. Restore keeps an empty set and the extractor stays uid 2000 with no capability.

Hardening after the security review (SEC-001), all in this release:
1. `archive.rs` collect walks by fd: the home is opened as a directory fd, each child is `openat(dirfd, name, O_RDONLY|O_NOFOLLOW|O_NONBLOCK|O_NOCTTY|O_CLOEXEC)`, entries are listed with `rustix::fs::Dir` on that fd, and type, size and mode come from `fstat` on the opened fd. An entry whose `st_dev` differs from the home's is skipped. A symlink (ELOOP) or socket (ENXIO) is skipped.
2. The collect unit runs with `TemporaryFileSystem=/:ro`, `BindReadOnlyPaths` for the home, the fleetd binary, `/usr`, `/lib`, `/lib64`, `/bin` and `/etc/ld.so.cache` (all but the home optional with `-`), `ProtectProc=invisible` and `PrivateDevices=yes`. The home is read-only for collect (no `ReadWritePaths`).
3. `SystemCallFilter=~open_by_handle_at name_to_handle_at` on the collect unit.

Failure place: the collect child prints `where=<class>` (`logins`, `claude_dir`, `claude_json`, `other`) and fleetd logs it as the field `where`. The class comes from a fixed enum; the parser accepts only those four words.

## Tests
- `archive::tests::a_denied_collect_names_the_class_of_the_entry_and_never_its_name`
- `archive::tests::a_directory_swapped_for_a_symlink_mid_walk_leaks_nothing` and `a_missing_or_symlinked_entry_opens_as_none_and_a_swap_is_never_followed`: the swap is simulated by holding a directory fd, replacing its child with a symlink to outside data, and walking from the fd. It is not a true concurrent race.
- `exec::tests::only_the_collect_unit_keeps_the_read_capability`: collect carries the capability, confinement and filter; restore carries none and keeps `ReadWritePaths`
- `exec::tests::a_child_report_yields_only_the_class_and_the_count` extended for `where`
- fmt and `cargo clippy -p fleetd --all-targets -- -D warnings`: clean. Nextest `test(box_backup)`: 34 passed, 0 failed.

## Unverified
- The pod's bounding set may drop `CAP_DAC_READ_SEARCH`, which makes the capability a no-op. The live run is the first proof.
- The confined collect child starting on the box (bind list, `/lib` symlinks under usrmerge, `ProtectProc=invisible`, the syscall filter) is untested outside unit-argument checks. A start failure shows as `collect child did not start` or a non-zero exit with no `where`.
- That a foreign-owned 0600 credential is the live cause. If `where` names `claude_dir` or `other`, the cause is elsewhere (for example a root-owned PV entry), and the capability only hides it for readable-by-root cases.
- That `systemd-run --property=AmbientCapabilities` with `--uid` grants the capability on the box's systemd version and container runtime (the pod may drop `CAP_DAC_READ_SEARCH` from its bounding set).
- Mode and owner of real files on box sbx-f2aa54 were not inspected.

## Decided
- Capability over changing file modes: Claude sets 0600 itself, so login-creation modes cannot fix it.
- Logged in `docs/decisions.md` (By: agent).
