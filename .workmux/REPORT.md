# Report: `fleet exec --command`

Status: built, verified locally (fmt, clippy, fleet-cli tests without DATABASE_URL). Not run against a live box.

## Flag design
- `-c, --command <CMD>`: runs one line in the existing shell session. The CLI sends `<CMD>\nexit\n` as the typed-ahead input (bare `exit` keeps the last status) and exits with the shell's status.
- `--timeout <SECS>`: needs `--command`, default 60, range 1 to 600.
- Needs no terminal, never starts the picker. Several targets without `--box` or a job id refuse with fixed text. `--box <name>` selects that box's home even when Jobs run in it.
- Command must be non-empty, at most 16 KiB, no NUL (fixed texts).
- `--as-admin`, `--raw-output`, the filter and the audit row are unchanged. No proto or server change.
- Terminal reset sequence is not written in command mode.

## Bounds
- Wall clock: `tokio::time::timeout` around the relay loop; ends the session, exit 1, fixed text.
- Output: `SHELL_FRAME_MAX` per frame (existing), 1 MiB total after the filter; the cut part is written, then exit 1 with fixed text on stderr.

## Tests (`crates/fleet-cli/src/exec.rs`)
- happy path: output streamed, command and `exit` sent, exit status 3 returned.
- timeout refusal, output cap refusal, several-targets refusal (and `--box` picks the home).

## Docs
ADR-0096 amended (status line, one bullet), `docs/adr/README.md` row, `docs/decisions.md` entry, `docs/rust-probe-runbook.md`.

## Call for a box named `sbx-f2aa54`
```nu
fleet exec --box sbx-f2aa54 -c 'claude auth status' --timeout 30
fleet exec --box sbx-f2aa54 -c 'ls ~/.claude-logins'
```
Add `--as-admin` for another user's box. In this repo, `mise run fleet exec --box sbx-f2aa54 -c '...'`.

## Not verified
- Live box: the output includes the PTY echo of the command, the prompt and the `exit` line. Whether the box shell prints anything else (a banner, a motd) is unknown.
- Command and `exit` go out after the shell's first output or after 5 s of silence (existing typed-ahead rule).
- A bare `exit` keeping the status holds for bash and POSIX shells; not tried on the box shell.
- Windows: `fleet exec` stays unix only.

## Review round 2 (all seven findings fixed)
1. Exit codes: `CliError::TimedOut` 124, `OutputCapped` 125, `ShellKilled` 126 (no status); `ShellExit(n)` is the command's status. In `--help`. Test through `exit_code()`.
2. Command line: `stty -echo; printf '%s%s' FLEET START; eval "$(printf %s <b64> | base64 -d)" </dev/null; s=$?; exit $s; exit $s`. Checked locally with bash and dash against quotes, heredoc and a non-zero status. Control bytes other than tab and newline refused; max 2400 bytes, line under 3500 (tested).
3. Timeout and cap drop the stream. The proto has no close frame; the server ends a dropped stream as `ClientClosed` (`service/shell.rs`). Tests assert the stub server saw the stream end. The clock starts at the open call and the relay gets the remainder.
4. `--as-admin -c` needs `--box` or a job id (runtime usage error: clap cannot express either-or). `--box` conflicts with a job id. `--box` with no home entry refuses with "box not found or not ready".
5. Echo before the start marker is dropped. `--help` says stderr is merged and lines end in CRLF.
6. Reset written when stdout is a terminal. Cap cuts on a char and escape boundary. Output filter is an allowlist.
7. Tests added for each listed case; the command tests use a stub that replies after it receives the command line, with no sleep offsets. `--help` warns about secrets.

Not verified: a live box (start marker, `base64` and `stty` present on the box image, PTY line length). The open-call clock has no test.
