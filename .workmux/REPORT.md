# Report: login-job-auth, review round 4

Branch `login-job-auth`, base main 9054530e (release 0.6.35). Round 0 is commit 54a254a8. This report replaces the round 0 version. ADR: `docs/adr/0133-login-refresh-outside-the-job-sandbox.md`.

## Root cause (unchanged, from code reading)

- A Login Job runs `claude` with `CLAUDE_CONFIG_DIR` set to the login directory itself. No copy exists, so hypothesis A (a job copy rotates the refresh token) is false.
- The job unit has `PrivateNetwork=yes`. The job proxy allows `api.anthropic.com` only. The OAuth refresh host is blocked, so no job can renew an expired access token. That is the 401 `OAuth access token has expired`.
- A refresh by the box user writes `.credentials.json` at 0600. The Job account in `fleet-login` cannot read it, which gives `Not logged in` after 75 to 115 ms.
- Hypothesis B (0.6.35 broke job home creation) is not the cause. The chmod lines come from the unit's `ExecStopPost` on a home the job user owns, and the first job's 401 shows the login was read. Not reproduced on a live box.
- Hypothesis C held: 0123 relied on `claude auth status` to refresh, and no source says it does. Its `loginExpiresAt` rule could not tell a refresh from none.
- Evidence is code and logs only. No live box access in this session (no age identity for fnox, macOS-only `fleet` binary).

## Review round 4: what changed

| # | Finding | Fix | Test |
|---|---|---|---|
| 1 | Medium: `prune_kept` removed other logins' kept tokens | Kept dirs are `fleet-kept-<login>-<random>`; a keep prunes only the same login's | `another_logins_kept_dir_survives_a_keep`, `only_the_newest_kept_dir_stays_and_it_holds_only_the_credentials` |
| 2 | Medium: any sticky dir counted as sealed | The mode must equal 3770, else `fchmod` and a second `fstat` that must equal 3770, else `transient` | `a_sticky_or_group_only_login_dir_is_repaired_to_3770` (1777, 1770, 3777) |
| 3 | Low: startup sweep ran on an unchecked root | `sweep_private` sweeps only a private root | `the_startup_sweep_skips_a_root_that_is_not_private` |

`a_failed_copy_back_keeps_the_rotated_token_in_the_scratch_root` now makes the dir read-only from inside the fake `claude`, since the child repairs a read-only mode before the run.

Not verified in round 4: the refusal path of item 2 (an owner outside the dir's group, where the kernel clears setgid) needs a second group and is untested.

## Review round 3: what changed

| # | Finding | Fix | Test |
|---|---|---|---|
| 1 | High: every run passed `--if-stale` | Forced runs omit it, pre-start runs keep it. The cap and the 60 s window bound a spoofed 401. | `a_forced_run_asks_for_a_request_and_a_pre_start_run_only_when_stale` |
| 2 | Medium: existing dirs stay 2770 | The child `fstat`s the login dir: box-owned without the sticky bit gets `fchmod` 3770, foreign-owned is `transient`. The wizard runs `chmod 3770`. | `a_2770_login_dir_is_migrated_to_3770_and_a_loose_scratch_root_is_refused`, wizard string test |
| 3 | Medium: wizard `g+rwX` on files | Directories `g+rwX`, files `g+rX` | `run_sign_in` file mode assertion |
| 4 | Medium: copy-back dropped a rotated token | A changed file keeps the scratch unless it is a verified new sign-in (different refresh token, later mtime) | `a_touched_credentials_file_keeps_the_rotated_token_in_the_scratch_root` |
| 5 | Medium: forced `transient` uncached | Forced `transient` and `dead` answer for 60 s while the credentials mtime is unchanged | `a_forced_transient_is_memoized_by_mtime_and_never_uses_the_cap` |
| 6 | Medium: detached kill hit the next unit | Normal end awaits kill and stop; a dropped call keeps the unit in a pending set until the stop ends; a call for it answers `transient` | `a_call_during_a_pending_stop_never_starts_or_kills_a_unit` |
| 7 | Medium: `fleet-kept-*` never removed | Newest only, only `.credentials.json`, 7 day sweep | `only_the_newest_kept_dir_stays_and_it_holds_only_the_credentials`, the sweep test |
| 8 | Low: scratch root | Opened with `O_NOFOLLOW`, owner and no group or other bit required, no temp-dir fallback (jobs dir instead) | the migration test |
| 9 | Low: start sweep removed everything | `SWEEP_AGE` | none |
| 10 | Low: near-expiry result not memoized | A result near expiry answers pre-start calls for 60 s | `a_token_near_its_expiry_is_memoized_briefly_and_never_for_the_long_memo` |

The run deadline is 120 s, so the 60 s child timeout plus the unit stop fit inside it.

## Review round 2: what changed

| # | Finding | Fix | Test |
|---|---|---|---|
| 1 | High: a rotated token dropped on timeout, signal or oversize | `run_claude` always returns what it left; the copy-back runs whenever the scratch credentials differ from the copy-in and parse as a login, unless the verdict is `dead` | `login_refresh::a_rotated_token_survives_a_timeout_and_oversized_output` |
| 2 | High: forced cap answered `dead` | Only forced runs that ended `refreshed` count. Past the cap a forced call gets `transient`. A transient run and the runner's retry never use it | `refresher::only_successful_forced_refreshes_count_and_the_cap_answers_transient`, `transient_forced_refreshes_and_their_retries_never_use_the_cap` |
| 3 | Medium: predictable temp name | 64 random bits from `getrandom`, 8 tries on a name clash. A failed publish keeps the scratch dir as `fleet-kept-*` in the private root and logs a distinct line | `a_planted_temp_name_cannot_block_the_copy_back`, `a_failed_copy_back_keeps_the_rotated_token_in_the_scratch_root` |
| 4 | Medium: sticky bit | Login dirs are 3770 in the wizard, `install.sh`, `test-install.sh` and the docs. A missing `.credentials.json` is `transient` | `fleet-cli` `sign_in` tests (`& 0o3770`), `a_missing_credentials_file_is_transient_and_never_dead` |
| 5 | Medium: blocking `UnitGuard::drop` | Drop hands the `systemctl` calls to a detached thread, each bounded to 10 s. The task runs under a 100 s deadline and `outcome_of` waits 5 s longer, so a wedged run frees the slot | `a_hanging_systemctl_never_blocks_a_dropped_run`, `a_run_past_the_deadline_is_dropped_and_frees_the_slot` |
| 6 | Medium: copy-back race | The child compares inode and mtime of `.credentials.json` through the dir fd with what it read; a change skips the copy-back and logs | `a_login_replaced_during_the_refresh_is_not_overwritten` |
| 7 | Low: spoofed 401 | A forced refresh runs the child with `--if-stale`, so it costs no request while the token has more than 10 minutes left | `a_forced_refresh_runs_the_child_with_if_stale_so_a_spoofed_401_costs_no_request` |
| 8 | Low: local runner | Scratch under `login-refresh` in `STATE_DIRECTORY`, a sweep of old `fleet-refresh-*` dirs at fleetd start and at each child start. `PR_SET_PDEATHSIG` is not set (needs `unsafe`), the doc claim is narrowed | `the_sweep_removes_old_live_scratch_dirs_and_keeps_the_rest` |
| 9 | Low: memo vs margin | The child prints `refreshed <expiresAt>`; the slot stores it and stops answering from the memo within 10 minutes of expiry | `a_memo_ends_when_the_reported_token_nears_its_expiry`, `a_report_round_trips_through_its_line`, `a_refresh_reports_the_expiry_of_the_token_it_leaves` |
| 10 | Low: unit hardening | Added `ProtectProc=invisible`, `PrivateDevices=yes`, `RestrictNamespaces=yes`, `UMask=0077` and a `StateDirectory`. `SystemCallFilter` left out: nothing shows `claude` runs under it | `the_unit_binds_one_login_dir_and_carries_the_hardening` |

## Review round 1: what changed (commit 979f210a)

| # | Finding | Fix | Where |
|---|---|---|---|
| 1 | SEC-001 High: `claude -p` over a job-writable dir | New `fleetd login-refresh` child: scratch dir 0700, only `.credentials.json` copied in (`O_NOFOLLOW`, regular, owned, capped), env cleared, `HOME` and `CLAUDE_CONFIG_DIR` = scratch, `--tools ""`, `--disallowedTools "mcp__*"`, `--strict-mcp-config` with an empty config, `--settings '{"disableAllHooks":true}'`. Unit binds the one login dir, adds `PrivateTmp`, `RestrictAddressFamilies`, `ProtectKernelTunables`, `ProtectKernelModules`, `LockPersonality`, `MemoryMax=512M`, `TasksMax=64`. No `oauth-token` pickup (SEC-008). | `login_refresh.rs`, `refresher.rs` |
| 2 | SEC-002 Medium, symlink TOCTOU | No `find`, no `chmod` in a shell. Rust `openat` `O_NOFOLLOW`, `fstat`, `fchmod`. Copy back by `O_EXCL` temp file and `renameat`. | `login_refresh.rs` |
| 3 | SEC-003 Medium: 0640 | `.credentials.json` 0640, only the refresh writes it. Shared gid and the per-login group alternative are in the ADR, not built. | ADR-0133 |
| 4 | SEC-004 Medium: backoff, singleflight | Slot per login: 60 s failure backoff (pre-start calls; `dead` also for forced calls), join the run in flight, answer a caller whose ask predates the result, 30 s forced coalesce, 3 forced refreshes per login per 10 min. | `refresher.rs` |
| 5 | SEC-005 Low | Pre-start `dead` fails the job with `ERR_LOGIN_EXPIRED`, no launch. `transient` launches. Both warnings name the login. | `runner.rs` |
| 6 | SEC-006 Low, item 10 | Child reads `claudeAiOauth.expiresAt` (never printed), skips while 10 min remain. Parent voids its 5 min memo when the file mtime changes. | `login_refresh.rs`, `refresher.rs` |
| 7 | High bug: cancel drops the call | The refresh is a spawned task owned by the slot. Callers await a watch channel. `collect` kills the process group on drop. A unit guard runs `systemctl kill` and `stop` when the call is dropped early. | `refresher.rs`, `login.rs` |
| 8 | High bug: every failure `Dead` | `Refresh::Transient`. `dead` only for `api_error_status` 401, `invalid_grant`, or a known sign-in text. `after_auth` retries `transient` once, then fails with `ERR_REFRESH_UNAVAILABLE` (`login refresh unavailable, retry`). | `auth_signal.rs`, `runner.rs`, `login_refresh.rs` |
| 9 | Medium: kill skips the chmod | The mode fix runs after every outcome, a timeout kill included. | `login_refresh.rs` |
| 11 | Low: `answered` | `refreshed` needs exit 0, subtype `success`, `is_error` false, null `api_error_status`. | `login_refresh.rs` |

`login.rs` and `login_status.rs` match base except the `KillGroup` drop guard in `collect`. The `auth status` sweep, the sign-in wizard and `fleet exec` are unchanged.

## Files

- New in round 1: `crates/fleetd/src/login_refresh.rs` (child), `crates/fleetd/src/refresher.rs` (slot, runner, unit argv).
- Round 2 changed: both of those, `main.rs` (`--scratch-root`), `jobs.rs` (local scratch root and sweep), `Cargo.toml` of fleetd (rustix `rand`), `crates/fleet-cli/src/setup.rs` (3770), `deploy/box/install.sh`, `deploy/box/test-install.sh`, `deploy/README.md`.
- Docs: ADR-0133 (design points, Unverified items 11 to 14), ADR-0095 and ADR-0087 (directory mode), `docs/adr/README.md`, `docs/journeys/boxes/setup-and-run-job.md`, four entries appended to `docs/decisions.md`.

## Results

- `cargo fmt`: clean. `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- Tests: fleetd nextest with the box-job filter, 2612 passed after the first run; 4 known sandbox failures (2 `bg_command`, the `setsid` runner test, one `DATABASE_URL` timing test). The first run also failed the new deadline test on a wait race, fixed with a 5 s grace, rerun: 37 refresher, login_refresh and auth_refresh tests passed three times in a row. fleet-cli sign-in tests: 7 passed. Doc tests: none exist.
- Private-pattern scan: one hit, a fixture box name in `crates/fleet-proto/tests/it/envelope_convert.rs`, an untouched file.
- Not run: fleet-server tests (no Postgres), `mise run css:check`.

## Not verified

- Everything in round 1's list (OAuth host blocked by the proxy, `claude -p` renewing a token, the JSON on an auth failure, `expiresAt`, the one-dir bind, the box user running fleetd).
- The transient unit accepts `StateDirectory=` and makes it writable under `ProtectSystem=strict`.
- `claude` works under `ProtectProc=invisible`, `PrivateDevices=yes`, `RestrictNamespaces=yes` and `UMask=0077`.
- The sticky bit leaves the sign-in, the box user's refresh and a job's own writes working, and `chmod g+rwX` keeps the sticky bit.
- `a_failed_copy_back_keeps_the_rotated_token_in_the_scratch_root` returns early when run as root, since root ignores a 0500 directory.

## Round 3 not verified

- The wizard's `find ... \( -type d ... -o -type f ... \)` on the box shell, and `claude` as a Job with box-owned files readable by the group only.
- `install -d -m 3770` on an existing dir (an explicit `chmod` covers it), `fchmod` on a read-only directory fd, the migrated mode on a live box.
- That a forced run without `--if-stale` renews a login that the server revoked.
- Everything in the earlier lists.

## What the coordinator must do

1. Review and merge, release, deploy the new fleetd and box image to the dev instance.
2. Existing login dirs owned by the box user migrate to 3770 on the next refresh. A dir owned by anyone else makes the refresh `transient` until its owner is fixed. New sign-ins and `install.sh` boxes get 3770.
3. Run one trivial job per login (`fleet submit ... --login studet`, then `vp`). Check the unit started (`journalctl -u fleet-login-refresh@studet`), and look for `fleet-kept-*` under `/var/lib/fleet-login-refresh`.
4. `studet` and `vp` may need a fresh sign-in if a direct `claude` run consumed their refresh token. A `dead` result fails the job fast with `login expired and could not be refreshed`.
5. Check that the unit can run `/usr/local/bin/fleetd`. If not, point `FLEETD_BIN` at a readable path.
6. Decide whether to build the per-login group (ADR-0133, Shared group).
