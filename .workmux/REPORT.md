# Report: `fleet box logins remove` deletes the login files on the boxes

Status: built and committed. Not run on a live box or against Postgres.

## Design

`RemoveLogin(name, dry_run)` now orchestrates the removal on the server (ADR-0112 amendment 2026-11-28).

1. Read the login row. No row for the caller: fixed `NOT_FOUND`.
2. Find the holding boxes: the box in `credentials.login_box` plus every managed box with a `login_fanout_target` row. Managed boxes in `gone` or `failed_start` hold nothing and are skipped.
3. Refuse with `FAILED_PRECONDITION` when a Job of the login is `QUEUED` or `RUNNING`. Nothing is touched.
4. `dry_run` returns the box names and stops.
5. Otherwise open one server-initiated `LoginRemove` shell session per `ready` managed box (sequential, 30 s each). Own Boxes, boxes not `ready`, busy boxes, failed sessions and an off Box shell count as `kept`.
6. When `kept` is empty, one transaction deletes the `login_fanout` rows (targets cascade) and the `credentials` row, the delete repeating the active-job check. Otherwise the row, fan-out state and cached status stay and the reply lists `kept`.

## Removal path

New shell target `ShellLoginRemove` (proto field 6). The server opens it through the relay hub, session slot and `shell_session` audit row that the fan-out broker uses (ADR-0121). A client `ShellOpen` of that target is refused (`SHELL_OPEN_INVALID`). fleetd resolves it to `ShellEntry::RemoveLogin` and runs the fixed `REMOVE_SCRIPT` as the box user, so ownership follows the sweep rule: the directory must belong to the box user.

The script: refuses an empty name, a leading dot and a slash; refuses a login directory that is a symlink; treats a missing directory as success; refuses a directory not owned by the box user (`find -prune -user`); runs `rm -rf --` (unlinks inner symlinks, never follows them); exits 1 if the directory is still there.

## Refusals

| Refusal | Where | Result |
|---|---|---|
| Name not a plain login name | `LoginName` at CLI and server; script re-checks (`/`, leading dot, empty) | CLI usage error; `INVALID_ARGUMENT`; script exit 1 |
| Active Job | server, before any box and again in the row delete | `FAILED_PRECONDITION`, fixed text, nothing removed |
| Symlink out of the directory | script | inner link unlinked, target intact; symlinked login directory refused |
| No confirmation | CLI | lists the boxes (dry run), refuses, sends no delete |
| Unreachable box | server | row kept, boxes listed in `kept`, CLI exits with fixed text |
| Other user's login | server | same `NOT_FOUND` as unknown |

## Tests

| Test | Binary | Ran here |
|---|---|---|
| remove script deletes only that login, repeat run succeeds | fleetd spawn | yes, passed |
| remove script refuses bad names | fleetd spawn | yes, passed |
| remove script never follows symlinks (inner link, linked login dir) | fleetd spawn | yes, passed |
| remove target resolves for a valid name only; unit argv carries the fixed script | fleetd spawn | yes, passed |
| CLI `--yes` deletes on every box and names them | fleet-cli it | yes, passed |
| CLI without `--yes` lists boxes, deletes nothing | fleet-cli it | yes, passed |
| CLI reports kept boxes and fails | fleet-cli it | yes, passed |
| CLI active-job refusal text | fleet-cli it | yes, passed |
| server: delete on login box and each target, then row and fan-out rows; active job; unreachable box; dry run | fleet-server lib (`login_remove`, sqlx) | no, needs Postgres |
| server RPC: own row only, kept without shell, active job refused | fleet-server it (`login_rpc`, sqlx) | no, needs Postgres |

## Decided (see `docs/decisions.md`, 2026-11-28)

1. Server-initiated `LoginRemove` session, not a typed `rm -rf`, not a fleetd poll.
2. Unreachable box: keep the row and report.
3. Backups: untouched. They are one CMS-encrypted archive per box of all logins (ADR-0131); the server cannot cut one login out and purging deletes other logins' backups. No `--keep-backup` flag, since nothing is deleted by default. The command prints a pointer to `fleet box backup list`.
4. Confirmation uses the `box backup purge` idiom (`--yes`, no prompt).

## Not verified

- No live box: the `LoginRemove` session end to end (relay, fleetd launcher, script under systemd) has not run. The script ran under `/bin/sh` on this host only.
- No Postgres: the server SQL and its tests have not run.
- A Job can start between the active check and the row delete. The row delete re-checks and refuses, but the directories are already gone by then.
- An Own Box login can only be removed by deleting the directory on that machine; the next sweep then removes the row.
- With the Box shell off, any login bound to a managed box stays (`kept`).
- Inferred, not part of the design: `find -prune -user` and `rm -rf --` behave the same on the box image's userland as on this host.

## Verify run here

- `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- fleet-cli `box_logins` 10 passed; fleetd spawn remove, fanout unit and target tests 11 passed; fleetd lib 1044 passed, 3 failed and unrelated: two `bg_command` tests (a `kill` binary missing in this sandbox), one sqlx test needing `DATABASE_URL`.
- fleet-server lib: 534 passed, 105 failed on `DATABASE_URL`, including my new `login_remove` tests. Not run: `cargo test --doc`, `mise run css:check`.
- Private-pattern scan prints one hit that predates this branch: `crates/fleet-proto/tests/it/envelope_convert.rs:9` (`box-7`).
