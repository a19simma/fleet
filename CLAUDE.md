# Fleet

Rust workspace: `fleetd` (box daemon), `fleet-server` (gRPC on Postgres), `fleet` CLI, shared `fleet-core` and `fleet-proto`. Design lives in `docs/plan.md` and `docs/adr/`. Read the ADRs that touch your change before editing.

## Verify

Run the project verify before every commit: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run --workspace --no-fail-fast`, `cargo test --workspace --doc`, `mise run css:check`, `sh infra/test-check-poll-loops.sh`, `sh infra/test-check-doc-links.sh` and the private-pattern scan below. Server tests need `DATABASE_URL` pointing at Postgres 17 (`#[sqlx::test]`).

### Verify in a fleet job box

A box has no Postgres and no docker for the agent. Run `sh infra/test-check-poll-loops.sh`, `sh infra/test-check-doc-links.sh`, `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, the nextest command below and the private-pattern scan, then commit. Skip `cargo test --workspace --doc` only if it runs past the job's time budget.

```sh
cargo nextest run --workspace --no-fail-fast -E 'not (package(fleet-server) or (binary_id(fleet-cli::it) and test(/^(ask|parity_[a-z_]+|batch|catalog|profile)::/)) or (binary_id(fleetd::spawn) and test(/^journey_box_setup::/)))'
```

The scan is the `git grep` in the `private pattern scan` step of `.github/workflows/ci.yml`; copy it from there, since the pattern must not appear in a tracked file. It must print nothing. The filter drops every test that reads `DATABASE_URL`: all of `fleet-server`, the `fleet-cli` modules `ask`, `parity_*`, `batch`, `catalog` and `profile`, and the `fleetd` `journey_box_setup` journey. Add a new Postgres-backed test module to the filter in the same commit. The GitHub mirror CI (`.github/workflows/ci.yml`) runs the full verify against Postgres after the push; the Forgejo `ci.yml` runs only the infra scripts and the UI checks, so a box job leaves the Postgres tests unrun until the mirror runs.

## Mechanical checks

- `infra/check-poll-loops.py` fails on a Rust `loop` or `while`, or a shell `while` or `until`, that sleeps or ticks with no deadline, attempt cap, timeout or stop signal in its own body. A loop bounded only by its caller goes in `infra/poll-loops.allow` with a reason (path, loop header, reason, tab separated). A stale entry fails the check. Add a deadline, do not widen the allow list, for a loop in new code.
- `infra/check-doc-links.py` fails on a link target repeated in one Markdown list or table and on a repeated ADR number in `docs/adr/README.md` or in the `docs/adr/` file names.

## Secrets in tasks

A mise task that needs a secret runs its command through `fnox exec --`, as `mise run fleet` does. `mise exec` alone exports no fnox secrets here, and the `_.fnox-env` plugin is archived upstream. Keep secret values out of `mise.toml`; only names live in `fnox.toml` in plaintext.

## Environments

The Fleet server behind `FLEET_SERVER_URL` (in `fnox.toml`) is the development instance, not production. An agent may deploy to it, grant flags on it with `fleet-server admin` and release builds to it without asking. The maintainer says when a production instance exists and when a real release happens; until then nothing here is production. An agent acts on the dev instance as the `claude` service user, an admin with its own API token. It never uses the maintainer's passkey or session.

## Dev environment

- `https://fleet.simonmalm.com` is the development server (`FLEET_SERVER_URL` in `fnox.toml`), not production.
- The dev box takes ssh as `agent@<dev box>`. Its hostname has a digit suffix, which the private-pattern scan rejects, so ask the maintainer or read `fleet list`.
- Client tokens: the CLI reads `FLEET_CLIENT_TOKEN` (user `simon`) and `mise run fleet:agent` maps `FLEET_AGENT_TOKEN` (service user `claude`) onto it. `FLEET_TOKEN` is the box-scope token `fleetd` reads; the CLI ignores it.
- Credentials reach a command only through `fnox exec --` or a mise task (`mise run fleet`, `fleet:agent`, `fleet:whoami`). Never print or read the secret values.
- `mise run fleet:whoami` prints user, token kind and server version for both identities (`fleet auth status`, WhoAmI RPC). Build `target/debug/fleet` first.

## Forge

- Remotes: `origin` is Forgejo (`git@git.simonmalm.com:simon/fleet.git`, ssh); `github` is a GitHub mirror. Tags and releases go to `origin`.
- Run status and logs: `fj -H git.simonmalm.com actions tasks -r simon/fleet`.
- Forgejo workflows live in `.forgejo/workflows/` and run on `docker` (amd64). Native arm64 runners carry `docker-arm` and `ubuntu-arm` (pi-worker nodes, at most 2 pods); the arm64 legs of `image.yml` use `docker-arm`.
- `mise run ui:css:check` builds `ui/` and fails when a Svelte template class is missing from the built CSS. CI runs it on both forges.

## Git

This file overrides the global "never push, create no tags" rule for this repo. An agent may push the default branch (`main`) to `origin` and create and push release tags (`vX.Y.Z`, matching `release.yml` and `image.yml`) without asking. The default branch only takes fast-forward merges of verified work. A tag points at a commit that passed the full verify.

An agent in a fleet job never pushes, not even its job branch: commit on the job branch and `fleetd` pushes it.

Everything else in the global git rule still holds: never force-push, never rewrite `main` history, never push any other branch to `origin`, never delete a tag, and run `git branch --show-current` before any commit.

## Common review failures

These sent earlier work back for a retry. Check each before you commit.

1. **Commit message.** One semantic commit, `type(scope): subject`, subject at most 72 characters (count it), lowercase, imperative, no trailing period. No `Co-Authored-By`, no session or tool links, no attribution of any kind. A retry squashes into one commit.
2. **Timing tests.** Use tokio paused time (`test-util` is a dev-dependency). Paused time does not work around sqlx: the pool's own timers and acquire timeout (30 s) fire whenever the runtime idles on blocking IO, so virtual time races ahead and a test sees `PoolTimedOut` or jumps of minutes. For a loop that touches the Store, use real time with a wait of 5 s and a not-yet check at 500 ms. The same holds for client timeouts and keepalive over real sockets in a paused test: the clock jumps while a reply is in flight and the timer fires. Call `run_with(.., false, ..)` in such tests. In a timeout test, call `tokio::time::pause()` only after the server has seen the connection.
3. **Raw client input in errors.** Never echo a client-supplied value (box name, token, path) into a `Status` message, `Rejection.reason`, or a log line at a level clients can read. Use a fixed message.
4. **Inferred claims written as fact.** In ADRs and docs, label anything not in the design as "Inferred, not part of the design:". No hedges (`should`, `probably`, `enough`), no em dashes, no "not X but Y".
5. **Duplicate validation.** Validate each input once, at the boundary, and carry the validated type. A second check in a service handler gets flagged.
6. **Drift in comments and docs.** When behaviour changes, rewrite the rustdoc that described the old behaviour, ADR status lines, and `docs/adr/README.md` rows in the same commit. On any claim or status change, grep `docs/`, `docs/plan.md`, READMEs and crate docs for the feature name and the old wording and fix every hit in one pass: scattered status lines cost A11 and A18 up to five gate rounds. An ADR says a feature is built only when a runtime path calls it; library-only code stays "built, not wired".
7. **Lints.** CI clippy is newer than most local toolchains: no `unwrap` or `expect` in tests without `#[expect(lint, reason = "...")]`, keep the first doc paragraph short, and every new test file starts with a `//!` crate doc (`missing_docs` is `warn` in the workspace lints, so `-D warnings` fails without it), and avoid `pub` items in private modules (`unreachable_pub` and `redundant_pub_crate` conflict: use `#[expect]`). A fake in a private trait's test impl that never awaits trips `unused_async_trait_impl`: return `std::future::ready(..)` from a plain `fn`. CI clippy (1.99) also flags `assert!(x.is_empty())` (`assert_is_empty`): write `assert_eq!(x.len(), 0)`; and a by-value arg of an all-`Copy` struct (`needless_pass_by_value`): derive `Copy`. New code in the box setup work tripped `type_complexity` and `too_many_lines`: extract a named type alias or a helper fn, never an `allow`. `cargo check --tests` passing does not mean the tests pass clippy: run `cargo clippy --workspace --all-targets -- -D warnings` before the commit.

## Fleet identities

- Development work runs as the fleet user `simon` with `FLEET_CLIENT_TOKEN`. Testing runs as the `claude` service user with `FLEET_AGENT_TOKEN`.
- Read both only through `mise exec -- fnox exec -- ...` or a mise task, never print them.
- Run `fleet auth status` (or `mise run fleet:whoami` for both) to check which identity is active.

## Style

- Tracked files must not contain private hostnames, tailnet addresses and domains, home-directory paths, or box names with a digit suffix. CI greps for them and fails. Run the private-pattern grep over the diff before committing, and write "the dev box" in docs, never a box name (PF-5 failed verify on a box name in an ADR note).

## Keep this file current

When you hit a problem that cost you a retry, or a gate or CI failure you did not expect, add a short note in the nearest `CLAUDE.md`: the repo root for repo-wide traps, `crates/<name>/CLAUDE.md` for a crate-specific one. Write the symptom, the cause, and the fix in two or three lines. Add to an existing item instead of duplicating it. Remove a note once the code makes it impossible to hit.

## Static sandbox box

- **Box token and job owner.** A box token is bound to the user who issued it; the box claims only that user's jobs. A job from another user stays QUEUED. Issue the token as the user who submits.
- **Missing `jobs_dir`.** Without `jobs_dir = "/var/lib/fleet/jobs"` in `/etc/fleetd/config.toml`, fleetd works in the 0700 state dir and `agent-exec` fails with `permission denied`. `install.sh` does not write it, the sandbox image does.
- **Names that trip the private scan.** The scan pattern for box names with a digit suffix also matches a node name that ends in `box`, a hyphen and a digit. Select the node by label, not hostname, and build the box name from a variable.
