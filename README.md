# Fleet

Fleet shows what every agent box is doing and whether anything died. It has three parts:

- `fleetd`: a per-box daemon. It listens on loopback for agent hooks and reports to the server.
- `fleet-server`: the hosted service that stores box state.
- `fleet`: the command line client.

Status: pre-alpha. `fleetd` accepts Claude Code hooks on loopback and local events on a unix socket, normalizes and redacts them, and queues them in SQLite. A forwarder module (batched send, ack through the reply) is built and tested, but the daemon does not start it, so queued events do not leave the Box. 

While `FLEET_SERVER_URL` is set it sends a heartbeat to the server every 30 s with `FLEET_TOKEN`. While both are set it also polls `ClaimJob` every 5 s and runs `max_jobs` jobs at once, one by default (ADR-0109): `claude -p` in a git worktree, then it pushes `swarm/<job_id>` and opens the pull request with `gh`, streaming the transcript through `ReportJob`. 

`fleet` lists boxes and jobs, submits, shows (with the job telemetry summary, and `status --tools` lists its tool calls), watches, follows the logs of and cancels jobs. `fleet timing` shows where the time of a job went and `fleet stats` aggregates the fleet. `fleet profile` manages Profiles on the server (`create`, which reads JSON or, with `--toml`, TOML, the only input that may set `tools`; `list`, `show`, `share`, `unshare`, `prompt`) and in a local profile store (ADR-0075): `capture`, `local`, `diff`, `rm`, `use`, `current`, `restore`, `recover`, `gc`, `push` and `pull`, with `push --all`, `pull --all` and `pull --from-batch <BATCH>` with `--job` or `--profile`. The store root is `--store`, else `FLEET_PROFILE_STORE`. `fleet profile use --with-layer [<BOX>]` composes the pulled Platform layer, and the pulled Box layer of BOX when named, into `CLAUDE.md`; it is off by default. `fleet layer show` and `fleet layer pull` read the Platform layer (`platform`) or one of your Box layers (`box <name>`), with `--version`, and `pull` takes `--as` and `--store`. `fleet submit --repo` takes an `https://` URL or the short form `owner/name`, which always means `https://github.com/owner/name`; a refused short form reports that URL, and another host needs the full `https://` URL. `fleet submit --profile <name>` runs the Job under that Profile. `fleet submit --no-platform-layer` runs a Job without the Platform layer and prints a warning, and `fleet batch submit --with-box-layer` applies each claiming Box's Box layer. `fleet admin inline list` and `fleet admin inline show <owner> <profile> [--kind <kind> [--name <name>]]` let an admin review inline Profile content (ADR-0078). Exit codes: 2 for usage or configuration, 3 for a Job with no timing report, 4 for a local conflict (Drift, an unowned file, a held store lock, an existing name, the active ref or a Baseline), 5 for refused content (a secret, a cap, a symlink, a hostile path or a failed verification), 1 for anything else. `fleet credential` lists, stores, deletes and verifies credentials (the secret comes from stdin), `fleet repo add`, `list` and `remove` manage the repositories you work on (`add` checks each one with the forge, `list` shows the host in punycode form and whether the repository is runnable), `fleet host add`, `list` and `remove` manage the git hosts, with `approve-private`, `revoke-private` and `requests` for the private-address approval flow (`add` refuses a host that resolves to a private address until an admin approves the addresses `requests` lists). `remove`, `approve-private`, `revoke-private` and `requests` are admin only and print a fixed notice to anyone else. The shared `FLEET_CLIENT_TOKEN` acts as the bootstrap user, which is never an admin, so the admin host commands need a per-user API token created in the web UI. `fleet work` manages Work projects, items, dependencies, claims, attempt verdicts, notes and Defers on the server, and `fleet user cap` is the admin command for the capabilities. The CLI takes its token from `FLEET_CLIENT_TOKEN`, else the OS keychain (service `fleet`, account the canonical server origin), else the first line of `$XDG_CONFIG_HOME/fleet/token` (default `~/.config/fleet/token`); it skips the keychain on a Linux host with no session bus. `fleet auth status` prints `token_source` (`env`, `keychain` or `file`), warns on stderr when the environment variable overrides a stored login, prints `token_expires` (`never` for a token without expiry), and says `not signed in, run `fleet auth login`` when it finds no token. `fleet auth login` signs in through the browser (loopback by default, device sign-in on a remote or headless machine or with `--device`) and stores the token in the keychain, else a 0600 file, after revoking the token it replaces. With `fleet auth login --no-keychain` login writes the file only and makes no keychain call. `FLEET_NO_KEYCHAIN` (`1`, `true` or `yes` opt out; empty, `0`, `false` or `no` do not; any other value is an error) makes every other command skip the keychain on reads. `fleet auth logout` revokes the stored tokens and deletes them from both stores, and under the opt-out ignores an unreachable keychain. 

`fleet-server` serves `FleetIngest`, `FleetQuery`, `FleetWorker` (including `GetJobLayers`, `ReportTiming` and `ReportShellLog`), `FleetJobs` (including `GetJobTiming`, `StreamShellLog` and `GetJobPins`), `FleetProfiles` (including `ListInlineContent`), `FleetLayers`, `FleetJudge`, `FleetBatches`, `FleetCredentials`, `FleetRepos` and `FleetHosts` over gRPC on Postgres, with two scoped bearer tokens and per-user API tokens. The `FleetCapabilityAdmin` service, `SetPlatformLayer` and `ListInlineContent` accept only the API token of an admin user, and the other `FleetLayers` RPCs accept only a per-user API token. ADR-0078 removed the Catalog services and pages. A web UI on the same port shows jobs with their layer pins, job timing, profiles with the Platform layer toggle, the Platform layer, your Box layer editor and the capability toggle, and has the Credentials, Tokens and Repositories pages. `GET /healthz` answers on the health listener. See `crates/fleet-server/README.md`. 

`FLEET_DATABASE_URL` and `FLEET_TOKEN` are required. `FLEET_CLIENT_TOKEN` is optional (an empty value counts as unset): without it the static client token is off, and the client-scope services accept only per-user API tokens. `FLEET_MAX_CI_RETRIES` (0 to 5, default 0) caps the automatic CI retry chain and 0 turns it off. `FLEET_MODEL_ALLOWLIST` is an optional comma-separated list of exact model ids a Profile may name, and the matching fleetd key is `model_allowlist`. `FLEET_LISTEN` defaults to `127.0.0.1:7070` and `FLEET_HEALTH_LISTEN` to `0.0.0.0:7072`. The server warns at startup when either address is not loopback.

## Install

Releases up to v0.5.0 are on GitHub. From v0.5.1 releases publish only on Forgejo (ADR-0083), and the `github:` entries below do not reach them; ADR-0083 picks no replacement mise source. Boxes install through `deploy/box/install.sh` (deploy/README.md). A GitHub release holds two tools in separate archives (`fleetd-<target>.tar.gz` and `fleet-cli-<target>.tar.gz`), so a single `github:` entry cannot pick both. Declare each one in `mise.toml` with an `asset_pattern`:

```toml
[tool_alias]
fleetd = "github:a19simma/fleet"
fleet = "github:a19simma/fleet"

[tools.fleetd]
version = "0.1.0"
asset_pattern = "fleetd-x86_64-unknown-linux-musl.tar.gz"

[tools.fleet]
version = "0.1.0"
asset_pattern = "fleet-cli-x86_64-unknown-linux-musl.tar.gz"
```

The `fleet-cli` archive installs the `fleet` binary. Use the `aarch64-unknown-linux-musl` names on ARM. A wildcard pattern such as `fleetd-*` ignores the platform, so name the target.

To build from source instead, see below.

## Build from source

Needs Rust 1.99 or newer.

```sh
cargo build --release --workspace
```

Binaries land in `target/release/`.

## Test

The `fleet-server` store tests need a Postgres superuser URL in `DATABASE_URL`. `#[sqlx::test]` creates one database per test from it, and a test fails when the variable is missing. `compose.test.yaml` starts a matching `postgres:17`:

```sh
docker compose -f compose.test.yaml up -d --wait
export DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres
cargo test --workspace
docker compose -f compose.test.yaml down
```

Each test opens up to five pooled connections plus one setup connection, and a Postgres default `max_connections` of 100 runs out at about 16 parallel tests, which fails with `sorry, too many clients already` or a 30 s `PoolTimedOut`. `.cargo/config.toml` caps `RUST_TEST_THREADS` at 8 for `cargo test`. `.config/nextest.toml` sets the same 8 threads and puts the Postgres and child-spawning tests in groups that cap their parallelism. nextest is pinned in `mise.toml` and is required for the in-container `linux_uid` run (`cargo nextest run -p fleetd --test linux_uid --run-ignored only`). CI runs `cargo nextest run --workspace --no-fail-fast` then `cargo test --workspace --doc`, and also the css, update-key, linux-it, infra and scan jobs. Passing `--test-threads` or running the test binaries directly bypasses that cap, so start Postgres with `-c max_connections=300` when you do. Only one process per test binary may use a Postgres at a time, because `sqlx::test` derives database names from the test path.

The `docker compose` plugin may be missing. This `docker run` starts the same database, published on loopback only:

```sh
docker run -d --rm --name fleet-test-pg -e POSTGRES_PASSWORD=postgres -p 127.0.0.1:5432:5432 --tmpfs /var/lib/postgresql/data postgres:17
docker exec fleet-test-pg pg_isready
docker rm -fv fleet-test-pg
```

## Run

```sh
FLEETD_PORT=7071 FLEETD_DB=./fleetd.db FLEETD_SOCKET=./fleetd.sock target/release/fleetd
curl http://127.0.0.1:7071/healthz
curl -X POST http://127.0.0.1:7071/hook/Stop -d '{"session_id":"s-1","last_assistant_message":"ok"}'
target/release/fleetd dump
```

`fleet-server` serves plaintext h2c gRPC and does no TLS itself. Run it behind a TLS-terminating Gateway or ingress. fleetd and the `fleet` CLI both accept an `https://` server URL, with the same crypto provider (rustls with ring) and the bundled webpki roots, so the token is sent encrypted to the gateway. The gateway-to-pod hop depends on the cluster: it is plaintext h2c unless a `BackendTLSPolicy` or a service mesh encrypts it. A certificate the roots do not vouch for fails the call, and `http://` URLs still work. It binds loopback by default and logs a warning at start when `FLEET_LISTEN` is any non-loopback address. The container image sets `FLEET_LISTEN=0.0.0.0:7070` so it stays reachable. `FLEET_TOKEN` (box token: `FleetIngest`, `FleetWorker`) and `FLEET_CLIENT_TOKEN` (client token: `FleetQuery`, `FleetJobs`, `FleetJudge`, `FleetProfiles`, `FleetBatches`, `FleetCredentials`, `FleetRepos`, `FleetHosts`, `FleetLayers`) must each be at least 32 characters with no surrounding whitespace, and, when the client token is set, the two must differ from each other. `FLEET_CLIENT_TOKEN` is optional. A valid token on a service outside its scope, or on an unknown path, gets `PERMISSION_DENIED`; a missing or unknown token gets `UNAUTHENTICATED`. One box token is shared by every box, so a leaked box token can ingest events and claim Jobs as any box, but cannot read the fleet or submit Jobs. Per-Box tokens are built (ADR-0069): a per-Box token claims only its owner's Jobs under one Box name. `FleetLayers` and `GetJobPins` refuse the static client token and need a per-user API token.

Telemetry retention: `fleet-server` deletes job events 90 days and job summaries 365 days after the job finished (`finished_at`, else `created_at`), and only for jobs in `SUCCEEDED`, `FAILED`, `CANCELLED` or `LOST`. `QUEUED` and `RUNNING` jobs are never pruned. Job rows and transcripts are kept. `GetJob` still returns a pruned job without its summary, and `ReadJobEvents` returns an empty page. `FLEET_EVENTS_RETENTION_DAYS` (default 90) and `FLEET_SUMMARIES_RETENTION_DAYS` (default 365) accept 1 to 3650, and the summaries value must not be below the events value. `FLEET_RETENTION_INTERVAL_SECS` (default 3600, minimum 60) sets the pause between sweeps. Each sweep deletes in statements of 5000 rows, at most 20 statements per table, so a backlog drains over several sweeps. An invalid value stops startup with an error that names the variable. The log shows counts only.

fleetd binds 127.0.0.1 only and listens on the unix socket for `POST /event`. With `agent_launcher = "systemd"` on a host network namespace it also runs a per-job OTLP receiver for Claude jobs and reports the job timing to the server (`crates/fleetd/CLAUDE.md`). All seven managed hooks are command hooks that run `fleetd hook <Event>`. Each one sends `X-Fleet-Job` from `FLEET_JOB_ID` when set. Settings, the systemd unit and the Claude Code hook config are in `deploy/README.md`.

## Licence

Apache-2.0. See `LICENSE`.
