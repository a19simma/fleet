# Local end-to-end test runbook

Facts for running real end-to-end tests of fleet from the maintainer's Mac. Every line below was observed on 2026-11-07 unless marked as an assumption.

## Setup on this machine

- The CLI is `fleet`, installed at `~/.local/bin/fleet`.
- The live server is `https://fleet.simonmalm.com`.
- `FLEET_SERVER_URL` is not set in the shell. Pass `--server https://fleet.simonmalm.com` on every command, or export the variable for the session.
- The CLI finds its own credentials. Authentication succeeded with `fleet list` and `fleet jobs` and no extra flags. Never read, print or copy the token or any CLI config file while testing.
- One box is registered, state `LIVE`.
- Jobs run as kind `agent` on that box, on branches named `swarm/<job-id>`.

## Repos

- `a19simma/ana` and `a19simma/radiant` are the repos the maintainer added to their user for testing. This comes from the maintainer, and the CLI cannot confirm it.
- `a19simma/ana` has job history. `a19simma/radiant` had none on 2026-11-07 and one on 2026-11-08 (see Run record), so it is the safer first target.
- `fleet submit --repo` takes a string, and the server accepts or refuses it at submit time. The server requires an `https://` URL, for example `https://github.com/a19simma/radiant`. On 2026-11-08 the form `a19simma/radiant` was refused with `InvalidArgument: invalid job request`, and the URL form was accepted. The CLI now expands `owner/name` to `https://github.com/owner/name` before it sends, so that form is accepted for GitHub repositories. The source has a `fleet repo` command (`add`, `list`, `remove`); whether the installed `fleet` binary has it is unchecked. A job history entry `a19simma/ana.git` exists and looks like the same repo under a second spelling. The submit form that produced it is unknown.

## Commands

| Goal | Command |
| --- | --- |
| Check the box is live | `fleet --server <url> list` |
| List recent jobs (50 by default) | `fleet --server <url> jobs` |
| Submit without opening a pull request | `fleet --server <url> submit --repo <https-url> --base <ref> --no-pr "<prompt>"` |
| Make a repeated submit return the same job | add `--idempotency-key <key>` |
| Show one job | `fleet --server <url> status <id>` |
| Follow a job, exit 0 only on success | `fleet --server <url> watch <id>` |
| Print the transcript | `fleet --server <url> logs <id>` |
| Follow the transcript, exits nonzero unless the job succeeded | `fleet --server <url> logs --follow <id>` |
| Cancel a job | `fleet --server <url> cancel <id>` |

## A safe first test

1. Run `fleet list` and confirm the box is `LIVE` with a recent last-seen time.
2. Submit a small read-only prompt against `https://github.com/a19simma/radiant` with `--no-pr` and a unique `--idempotency-key`.
3. Run `fleet watch <id>`. Exit code 0 means the job succeeded.
4. Run `fleet logs <id>` and read the transcript.
5. If the job hangs, run `fleet cancel <id>`.

## What this tests

- A test run on the deployed server exercises the version that server runs, which was 0.3.3 in `infra/` on 2026-11-07 and 0.3.8 on 2026-11-08. Deploy the release you want to test first, then submit.
- A GitHub App job commits as the App only when the user holds `forge:github_app` and the repo is on the server allowlist (`FLEET_GITHUB_APP_REPOS`). The CLI cannot show either. See `docs/github-app-runbook.md`.

## Profile and layer round trip

Run these against the dev box's server. `<url>` is the server, `<box>` a Box name from `fleet list`. Use two scratch stores so the round trip never touches the real one: pass `--store <dir>` or set `FLEET_PROFILE_STORE`; `--store` wins. Use a scratch `--target` for `capture`, `use` and `restore` unless the maintainer asked to switch `~/.claude`.

1. Capture, push and pull on a second store.
   - `fleet profile capture e2e-a --target <scratch-target> --store <store-a>` prints dropped items. `--dry-run` prints them and the hash and stores nothing.
   - `fleet --server <url> profile push e2e-a --store <store-a>`. `--as <server-name>` renames on the server; `--dry-run` prints the canonical JSON and sends nothing.
   - `fleet --server <url> profile pull e2e-a --store <store-b>`. `e2e-a@<version>` pins a version; `--as <local-name>` renames locally. `pull` never applies the profile or any layer.
2. Apply, inspect and restore.
   - `fleet profile use e2e-a --target <scratch-target> --store <store-b> --dry-run` prints the plan and writes nothing. Run it again without `--dry-run` to apply. A profile from another origin, or one with allow rules, needs `--trust`. On drift, pass `--capture-drift <name>` or `--discard-drift`.
   - `fleet profile current --target <scratch-target> --store <store-b>` prints the active profile, hash, origin, provenance and drifted paths.
   - `fleet profile restore --target <scratch-target> --store <store-b>` applies the baseline captured before the first `use`. It takes `--dry-run` and `--trust` too.
3. Layers.
   - `fleet --server <url> layer show platform` and `fleet --server <url> layer show box <box>`. `--version <n>` picks a version; the newest is the default.
   - `fleet --server <url> layer pull platform --store <store-b>` and `fleet --server <url> layer pull box <box> --store <store-b>`. `--as <local-name>` renames; the default name is `platform` or the Box name.
   - `fleet profile use e2e-a --target <scratch-target> --store <store-b> --with-layer` composes the pulled Platform layer into `CLAUDE.md`. `--with-layer <box>` adds that Box layer. Without the flag no layer applies.
4. Layer opt-outs on submit.
   - `fleet --server <url> submit --repo <https-url> --base <ref> --no-pr --no-platform-layer "<prompt>"` runs the job without the Platform layer and prints a warning.
   - `fleet --server <url> batch submit --repo <https-url> --base <40-char-sha> ... --with-box-layer` applies each claiming Box's Box layer to the jobs. It is off by default. `--base` takes a full commit id of 40 lowercase hex characters; a branch name or a short sha exits 2.
5. Pull a pinned Profile from a Batch.
   - `fleet --server <url> profile pull --from-batch <batch-id> --job <job-id> --store <store-b>`, or `--profile <name>` in place of `--job`. `--from-batch` needs one of them and conflicts with `--all`.
6. Exit codes. Check each with `echo $env.LAST_EXIT_CODE` in nushell.
   - 4: a local conflict: a held store lock, an existing local name, the active ref or a Baseline. Provoke it by pulling `e2e-a` into `<store-b>` a second time without `--as`.
   - 5: refused content: a secret, a cap, a symlink, a hostile path or a failed verification. Provoke it by capturing a scratch target whose `settings.json` holds a fake token-shaped value, then pushing it.
   - 2: usage and configuration errors. `CliError::Usage` example: `profile pull --from-batch <batch-id> --profile <name>` when the Batch Jobs pin different versions of that Profile. clap also exits 2 on a bad command line, for example `--from-batch` without `--job` or `--profile`.

Inferred, not part of the design: the provoking inputs in step 6. The codes come from `CliError::exit_code` in `crates/fleet-cli/src/lib.rs`.

## Rules for the agent running these tests

- Do not read credential, token or env files.
- Never run `create-user`, `reset-passkeys`, `grant-admin` or `revoke-admin` against the live database or config. They are `fleet-server` admin commands (see `docs/adr/0056-admin-is-a-user-flag.md`), not `fleet` subcommands.
- Submit only when the maintainer has asked for a test, and always pass `--no-pr` unless a pull request is the point of the test.
- Record the job id of every job you submit.

## Run record

- 2026-11-08, server and box on 0.3.8: `fleet submit --repo https://github.com/a19simma/radiant --base main --no-pr --idempotency-key e2e-0.3.8-20261108-1` returned job `01M6YBHJ2JV7PW3R3XD7YVDXHJ`. It ended `SUCCEEDED` in 2 turns. `fleet status` named the branch `swarm/01M6YBHJ2JV7PW3R3XD7YVDXHJ`, but the job made no commits, so none was pushed. The transcript ended with `fleet: no_changes` and no pull request. The pull request path was not exercised. The repo holds only `.gitignore`, `LICENSE`, `README.md` and `SPEC.md`.
- 2026-11-16, server on 0.5.0, the dev box on a fleetd release older than 0.5.0 (the CLI does not show the box version):
  - `cargo build -p fleet-cli` succeeded. `fleet list` showed 10 boxes `LIVE`.
  - Profile round trip with `--store` and `Target` in a fresh scratch directory: `capture`, `push --as e2e-<ts>`, `pull`, `use --trust`, `current` and `restore` each exited 0, and the hash stayed the same. Profile `e2e-<ts>` v1, owned by the `claude` service user, remains on the dev server as residue.
  - `fleet layer show platform` reported no layer set on the dev server.
  - Job `01M7HXRB7HCKBGS3WCWY7BZV81` failed: the `claude` user has no GitHub credential. The GitHub repo test moves to follow-up e6g.
  - Jobs `01M7HXV01324G80ZZMA2WNY1TE` and `01M7JD23S4EJMREE13AX58EA5W` failed in about 1 s with the agent not executable, permission denied. The job unit runs as `fleet-job` with `ProtectHome=yes`, and `config.toml` lacked `claude_bin`. Commit `e274c572` fixed this on the hosts and in `install.sh`.
  - Job `01M7JDCFHT9F3CH9Q14M1ZJF4D` on a Forgejo repo succeeded: exit 0, 2 turns, claude 2.1.308, no changes.
  - Job `01M7JG4FNE1B2JK4DWNWR7ZNV2` on a GitHub repo owned by the maintainer, submitted as the `claude` user with `--no-pr`, succeeded: exit 0, 2 turns, claude 2.1.308, model `claude-sonnet-5-5`, no changes and no pull request. This closes follow-up e6g.
  - Deferred to e6b: a box on 0.5.0, and the composed `CLAUDE.md` applied in the job logs.
  - Gap: job logs and `fleet status` do not name the box that claimed the job.
