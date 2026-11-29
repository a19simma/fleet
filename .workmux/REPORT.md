# Report: login-job-auth, review round 1

Branch `login-job-auth`, base main 9054530e (release 0.6.35). Round 0 is commit 54a254a8. This report replaces the round 0 version. ADR: `docs/adr/0133-login-refresh-outside-the-job-sandbox.md`.

## Root cause (unchanged, from code reading)

- A Login Job runs `claude` with `CLAUDE_CONFIG_DIR` set to the login directory itself. No copy exists, so hypothesis A (a job copy rotates the refresh token) is false.
- The job unit has `PrivateNetwork=yes`. The job proxy allows `api.anthropic.com` only. The OAuth refresh host is blocked, so no job can renew an expired access token. That is the 401 `OAuth access token has expired`.
- A refresh by the box user writes `.credentials.json` at 0600. The Job account in `fleet-login` cannot read it, which gives `Not logged in` after 75 to 115 ms.
- Hypothesis B (0.6.35 broke job home creation) is not the cause. The chmod lines come from the unit's `ExecStopPost` on a home the job user owns, and the first job's 401 shows the login was read. Not reproduced on a live box.
- Hypothesis C held: 0123 relied on `claude auth status` to refresh, and no source says it does. Its `loginExpiresAt` rule could not tell a refresh from none.
- Evidence is code and logs only. No live box access in this session (no age identity for fnox, macOS-only `fleet` binary).

## Review round 1: what changed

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

- New: `crates/fleetd/src/login_refresh.rs` (child), `crates/fleetd/src/refresher.rs` (slot, runner, unit argv).
- Changed: `auth_signal.rs` (`Transient`, `ERR_REFRESH_UNAVAILABLE`, `StatusRefresh` removed), `login.rs`, `runner.rs`, `runner/auth_refresh_tests.rs`, `jobs.rs` (wiring), `main.rs` (`login-refresh` subcommand), `lib.rs`.
- Docs: ADR-0133 rewritten, ADR-0123 and `docs/adr/README.md` updated, four entries appended to `docs/decisions.md` (they supersede three round 0 entries and say so).

## Tests (one per fix)

| Fix | Test |
|---|---|
| 1, happy path | `login_refresh::a_refresh_runs_in_an_isolated_scratch_dir_and_copies_back_group_readable` (planted `settings.json` and `.claude.json` never reach claude, flags present, mode 0640) |
| 1, unit | `refresher::the_unit_binds_one_login_dir_and_carries_the_hardening` |
| 2 | `login_refresh::a_symlinked_credentials_file_is_refused_and_claude_never_runs` |
| 4 | `concurrent_starts_share_one_child`, `a_dead_login_is_answered_from_the_cache_for_every_caller`, `a_transient_failure_backs_off_pre_start_calls_but_not_a_forced_one`, `a_forced_refresh_right_after_another_coalesces_with_it`, `forced_refreshes_of_one_login_are_capped_per_window` |
| 5 | `runner::auth_refresh_tests::a_login_the_auth_server_rejects_fails_the_job_before_the_launch`, `a_transient_failure_before_the_start_still_launches` |
| 6 | `login_refresh::an_access_token_with_time_left_skips_the_request_only_when_asked`, `refresher::a_changed_credentials_file_voids_the_memo` |
| 7 | `refresher::a_cancelled_caller_leaves_the_run_going_for_the_next_one`, `a_dropped_run_stops_the_unit_and_kills_the_group` |
| 8 | `login_refresh::the_result_table_separates_dead_from_transient`, `a_401_is_dead_and_a_server_error_is_transient_and_neither_copies_back`, `refresher::a_child_that_fails_or_prints_nothing_known_is_transient`, `a_transient_refresh_after_a_401_is_tried_twice_and_fails_with_its_own_text` |
| 9 | `login_refresh::a_timeout_kills_the_group_and_still_fixes_the_mode` |

## Results

- `cargo fmt`: clean. `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo nextest run -p fleetd` (without `journey_box_setup`): 2606 run, 2602 passed, 4 failed, 3 skipped. The 56 tests matching login_refresh, refresher, auth_signal, auth_refresh, login_status and `login::` all passed.
- The 4 failures are the sandbox traps in `crates/fleetd/CLAUDE.md`, not this change: `bg_command` x2 and the `setsid` runner test need a `kill` binary, and `runner::timing::tests::a_producer_report_...` needs `DATABASE_URL`. Not re-run on base.
- Not run: `cargo test --workspace --doc`, `mise run css:check`, fleet-server tests (no Postgres in the box).
- Private-pattern scan: one hit, `box_name: "box-7"` in `crates/fleet-proto/tests/it/envelope_convert.rs`, an untouched file. Nothing from this diff.

## Not verified

The ADR lists ten items. The ones that decide whether the fix works on a live box:

- The job proxy blocks the OAuth host (from code and logs only).
- `claude -p` renews an expired token, and its JSON on an auth failure (401, exit code, `invalid_grant` text).
- `claudeAiOauth.expiresAt` as the field name. A wrong name makes each call stale and costs one request.
- `--setting-sources ""` is not passed (undocumented). `{"mcpServers":{}}` and `disableAllHooks` as accepted values.
- The box user can run `/usr/local/bin/fleetd`, and the one-dir bind under `ProtectHome=tmpfs` mounts.

## What the coordinator must do

1. Review and merge, release, deploy the new fleetd and box image to the dev instance.
2. Run one trivial job per login (`fleet submit ... --login studet`, then `vp`). Check the unit started (`journalctl -u fleet-login-refresh@studet`) and the job read the file.
3. `studet` and `vp` may need a fresh sign-in if a direct `claude` run consumed their refresh token. A `dead` result fails the job fast with `login expired and could not be refreshed`. This session did not attempt a sign-in.
4. Check item 9 above (the unit can run fleetd). If it cannot, point `FLEETD_BIN` at a readable path.
5. Decide whether to build the per-login group (ADR-0133, Shared group).
