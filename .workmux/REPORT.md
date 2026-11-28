# Report: box tool install unit fails with no visible reason

## Root cause (proven, with the image's mise)
`install_env` (commit 5378d063) set `MISE_GLOBAL_CONFIG_FILE=/dev/null` and `MISE_SYSTEM_CONFIG_FILE=/dev/null`.
I downloaded mise v2026.11.14 linux-arm64 (sha256 matches the Dockerfile pin) and ran it in a scratch dir with the exact
`install_env` keys: it exits 1 in under a second with `mise ERROR error parsing config file: /dev/null / unknown config file type: /dev/null`.
That matches the 2.6 s failure with a bare non-zero exit. Without the two variables mise reads the job `mise.toml` and lists `rust 1.99.0` and `cargo-nextest 0.9.150`.
Also found: with either variable set to an empty regular file, mise ignores `MISE_CONFIG_FILE` and lists no tools ("all tools are installed"), so an empty-file workaround is wrong.

## Fix
`install_env` no longer sets either variable (`crates/fleetd/src/agent_exec.rs`). Isolation stays: `MISE_CEILING_PATHS` and `MISE_TRUSTED_CONFIG_PATHS` limit trust to the job `mise.toml`; env_clear drops inherited vars. Decision entry appended to `docs/decisions.md`.

## Diagnostics (task 1)
- `systemd.rs`: on a non-zero unit exit the installer reads `journalctl -u <unit> -n 40 -o cat --no-pager -q` (absolute path, env cleared, 64 KiB read cap, 30 s timeout), strips control chars, keeps the last 2048 bytes (drops a cut first line), and returns it as an `InstallOutput` payload of the `io::Error` (kind stays `Other`). `with_journalctl` sets the path for tests.
- `runner/preflight.rs`: `PreflightError::Install(kind, Option<InstallOutput>)`; the warn line now has `unit_output` = fixed prefix `install unit output:\n` + text redacted by the runner's `Redactor`. No env values are read or logged.
- The job error stays the fixed `tool preflight failed` (see decision entry); the box log ships the fleetd line.

## Tests
- New: `a_failed_unit_carries_the_capped_tail_of_its_journal_and_a_good_one_reads_none` (tool_installer.rs: cap, tail, control-char strip, exact journalctl argv, happy path never calls journalctl); `unit_output_is_redacted_and_prefixed_only_for_an_install_failure` (preflight.rs).
- Changed: `the_install_env_keeps_only_what_mise_needs_and_pins_the_config_search` now asserts both vars are absent.
- fleetd it + spawn + lib: passed except 3 environment failures unrelated to this change (`bg_command` x2 and `spawn runner::a_setsid_descendant...` fail with ENOENT, a missing helper binary in this sandbox) and 2 tests needing DATABASE_URL. clippy workspace `-D warnings` and fmt clean.

## Not verified
- A full `mise install` through the egress proxy: the sandbox refuses outbound connections to mise-versions.jdx.dev / api.github.com, so I only proved mise gets past config parsing and reaches the network step. Tool hosts for rust and cargo-nextest are in the egress set (tools.rs).
- Whether `rust` and `cargo-nextest` then install into the layout `build_agent_path` expects (ADR-0124 says no live run confirmed it).
- The journalctl read on the live box (fleetd's access to the unit journal is assumed from the box-log reader; if empty, the log line simply has no `unit_output`).
- Local mise 2026.11.6 lacks the `cargo-nextest` short name; 2026.11.14 (the image) has it.
- pueue daemon was not running here, so the one network probe ran as a timeout-bounded background job.

## Follow-up: review-bugs findings on the diagnostics
1. Redaction order. `InstallOutput::render(&Redactor)` now redacts the whole raw read first, then cleans it to one line, then redacts again (removing a character can join the halves of a secret), then keeps the last 2048 bytes. Test `a_secret_straddling_the_cap_or_holding_a_tab_leaves_no_fragment` puts a secret across the cut and a secret with a tab.
2. Rolling tail. The journal read goes to EOF under the 30 s timeout and keeps the last 64 KiB (a cut first line is dropped). The installer test now writes 4000 lines with the error last.
3. Log injection. A line break becomes ` | `. Control characters (tab, CR, ESC) become spaces. U+200E/200F, 2028/2029, 202A-202E and 2066-2069 are dropped. fleetd logs with the default `tracing_subscriber::fmt()` text formatter (main.rs), which prints a Display field unescaped, so the clean-up is needed. The fixed prefix no longer ends in a newline. Test `line_breaks_become_separators_and_bidi_and_line_separators_are_dropped`.
4. `InstallOutput` has a hand-written `Debug` (length only) and a fixed-text `Display` (`install unit output`, required by `std::error::Error`; it prints no content). `text()` returns the raw text and `render` is the only way to a loggable string.
5. A non-absolute journalctl path is never run (the error carries no output; test `a_relative_journalctl_path_is_never_run`). After the read the child gets `start_kill` and a `wait` under the timeout.

Verified: clippy workspace `-D warnings` clean, fmt clean, 76 fleetd tests in the touched files pass. Still unverified: the live-box journal read.

## Follow-up 2: live finding, install unit cannot read `mise.toml` (0.6.30)
Ownership as built (with `job_group = "fleet-work"` from the image config):
- `/run/fleet`: 0750 `fleetd:fleet-work` (tmpfiles.d). Job dir `/run/fleet/<id>`: 0750, group `fleet-work` (`set_permissions` + `chown`, explicit, so umask does not matter).
- Install unit: `User=fleet-job Group=fleet-work`, so it is in the job group.
- `mise.toml`: created with `openat(.., 0640)`, then `fchown` to the job group. `openat` applies the process umask, and `fleetd.service` sets `UMask=0077`, so the file was 0600 (`-rw-------`) and the group could not read it. The earlier mode test ran under the test umask 022 and hid this.

Fix (`tools.rs` `write_mise_toml`): `fchmod` on the created fd to the intended mode (0640 with a job gid, 0644 without) before the write. The file stays owned by fleetd, created `O_EXCL|O_NOFOLLOW` under an `O_DIRECTORY|O_NOFOLLOW` dir handle, and is not writable by the job group or others; the install user gets read on exactly that file.
Test: `mise_toml_belongs_to_the_job_group_with_mode_0640` now sets umask 077 first. Verified red on the old code (`-rw-------` vs `-rw-r-----`), green with the fix.

Unit warning: `RuntimeMaxSec=` has no effect with `Type=oneshot`. Changed `fleet-tool-install@.service` to `TimeoutStartSec=15min` (one line). Updated the two stale spawn tests (`install_unit_keeps_the_agent_hardening_that_fits`, `env_unit_differs_from_the_tool_install_unit_only_where_allowed`), the `with_run_deadline` doc and `deploy/README.md`. Not changed: `deploy/fleet-env@.service` has the same `RuntimeMaxSec=20min` under `Type=oneshot` (same warning, same one-line fix); I left it since the task named the install unit. The same umask issue may apply to other files fleetd writes for the job; I checked `tool-env` (0600 by design, read by systemd as root) only.

Verified: clippy workspace clean, fmt clean, 64 related fleetd tests pass. Unverified: the live read after the fix.

