# Decision log

A running log of the questions raised while building fleet and how each was answered. Newest last. Each entry records who asked, what was asked and why it came up, the options on the table, the answer, and who gave it. Architecture lives in `docs/adr/`; an entry links the ADR that carries the design when one exists.

Entries are appended, never edited. A later entry that changes an answer says which entry it replaces.

`By: user` is the maintainer's answer. `By: agent` is an agent taking its own recommendation under the standing rule of 2026-11-21; the user overrules one by answering again in a new entry.

## 2026-11-20: feature lifecycle

**Asked by:** orchestrator, while planning managed boxes.
**Question:** how do we say how settled a feature is and whether production watches it?
**Answer:** each feature carries a stage (alpha, beta, ga, deprecated); each user journey carries a separate critical flag. Journey docs are named for what the user achieves and grouped by area under `docs/journeys/<group>/<name>.md`, never numbered. Managed boxes start at alpha, and the setup-and-run-job journey is critical.
**By:** user. **Record:** `docs/features.md`.

**Question:** a critical journey normally gets a synthetic probe and an SLO. Does an alpha feature need one?
**Answer:** no. Probes and SLOs run only once a feature is beta or ga.
**By:** user. **Record:** `docs/features.md`.

## 2026-11-20: legal route and logins

**Question:** how may fleet run Claude for users without breaking Anthropic's terms?
**Options:** (A) a shared server-side pool of Claude tokens; (B) each user signs into unmodified `claude` inside their own box, and fleet never stores Claude tokens server-side.
**Answer:** B. Ask Anthropic sales for written approval only once fleet reaches real commercial use. Setup tokens (`claude setup-token`) were deferred; a token that stays in the user's box is allowed from 2026-11-23 (ADR-0115).
**By:** user. **Record:** ADR-0087.

**Question:** how many Claude logins may one user hold?
**Answer:** at most 5 (`MAX_LOGINS_PER_USER`).
**By:** user. **Record:** ADR-0087, ADR-0091.

**Question:** is `v0.6.0` tagged now?
**Answer:** on hold.
**By:** user.

## 2026-11-20: phase 2 scope

**Question:** how does a user add a login?
**Options:** a separate `fleet login claude` command, or a step in the `fleet box setup` wizard.
**Answer:** the wizard only; no `fleet login claude`.
**By:** user. **Record:** ADR-0094.

**Question:** how does `fleet exec` pick a target?
**Answer:** an fzf-like fuzzy picker.
**By:** user. **Record:** ADR-0096.

**Question:** who may create a box?
**Answer:** any signed-in user, self-service through `fleet box add`.
**By:** user. **Record:** ADR-0093.

**Question:** does phase 2 include a browser sign-in for the fleet CLI?
**Answer:** yes, `fleet auth login`.
**By:** user. **Record:** ADR-0097.

**Question:** what account does a shell opened in a job run as, and how long does it live?
**Answer:** the job's own account; it ends when the job ends.
**By:** user. **Record:** ADR-0096.

**Question:** may several jobs share one login?
**Answer:** yes. Revisit only if heavy use shows refresh clashes.
**By:** user. **Record:** ADR-0095.

**Routine choices taken by the lane:**
- No scale-to-zero for idle boxes in phase 2. **By:** agent.
- A user cannot delete their own box in phase 2; delete stays admin-only. **By:** agent. **Record:** ADR-0093.
- No login removal in phase 2. **By:** agent. **Record:** ADR-0094.
- A user with no box or no logins submits exactly as before. The only login refusal is several logins with none chosen. An earlier draft refused zero logins and broke API-key submits. **By:** agent. **Record:** ADR-0095.
- A login job never draws a credential from the server-side pool. **By:** agent. **Record:** ADR-0095.

## 2026-11-21: phase 2 review round

**Question:** how do jobs reach the owner's Claude login? It came up because `claude` refreshes its token and writes it back, and refresh tokens rotate, so a copy goes stale.
**Options:** (A) share the owner's login directory itself, limited to the owner's jobs; (B) copy credentials into each job.
**Answer:** A. Per-job copies are ruled out.
**By:** user. **Record:** ADR-0094, ADR-0095.

**Question:** how does `fleet auth login` receive the token, and where is it kept?
**Options:** (A) device code; (B) loopback redirect.
**Answer:** B, with A as the fallback. The token goes in the OS keychain, else a 0600 file.
**By:** user. **Record:** ADR-0097.

**Question:** should `fleet exec` filter terminal escape sequences for every user, or only for others' jobs?
**Answer:** every user; `--raw-output` opts out.
**By:** user. **Record:** ADR-0096.

**Question:** `cargo deny` fails on `ar_archive_writer`. Allow its license?
**Answer:** yes, allow `Apache-2.0 WITH LLVM-exception` in `deny.toml`.
**By:** user.

**Question:** the workspace `rust-version` (1.88) is older than the locked dependencies need. Raise it?
**Answer:** yes, to what the dependencies need.
**By:** user.

**Question:** fleetd stops on any Unauthenticated enrolment reply. Should real refusals be told apart?
**Answer:** yes. Real refusals get a distinct status; fleetd stops only on it and retries other Unauthenticated replies.
**By:** user. **Record:** ADR-0089.

**Question:** how many questions should agents bring to the user?
**Answer:** agents take the recommended option on routine choices and log it here as `agent`. They ask only on cost, data loss, a weaker security boundary or an outward-facing action.
**By:** user.

**Routine choices taken by the orchestrator:**
- A job that names no login goes to the user's least-used ready login. **By:** agent.
- Idle logins get a scheduled in-box `claude auth status` check, with no prompts sent. **By:** agent.
- The box home volume key holder is option A from `docs/research/claude-tos-login/plan.md`. **By:** agent.

## 2026-11-21: lane usage limit

**Question:** the box-setup lane hit the account usage limit mid-build (reset on 2026-11-24). Wait, auto-resume at reset, or get more usage?
**Answer:** get more usage and continue now. Once fleet runs its own development, lanes can spread across several Claude accounts through fleet's logins, so one account's limit stops blocking a lane.
**By:** user.

## 2026-11-21: round 2 build choices

**Question:** which uid runs `claude auth status` for a login? It came up because a Job that refreshes the token may leave `.credentials.json` as the Job account's 0600 file, which the box user could not read. That rests on third-party reports only.
**Options:** (A) the box user, as the user ordered; (B) the Job account, which can read the file either way and still keeps the check out of fleetd.
**Answer:** A as the default, with the uid as one config value (`login_status_user`). ADR-0094 records the risk as unverified. A live-host `strace` of a forced refresh settles it; switch to B if the file turns out Job-owned.
**By:** agent. **Record:** ADR-0094.

**Question:** where do the unit files put the logins root, given the image has no box user yet?
**Answer:** `/home/user/.claude-logins`, overridable by a drop-in for an image that differs.
**By:** agent. **Record:** ADR-0095.

**Question:** one group per owner, or one static group per box?
**Options:** (A) one static `fleet-login` group per box; (B) a second unit template for Login Jobs so only they see the login.
**Answer:** A. A box has one owner and one Job account, and ADR-0087 already accepts that a compromised Job can read the login. B stays open for later.
**By:** agent. **Record:** ADR-0095.

**Question:** how long does a token from `fleet auth login` live? It came up because `api_tokens` has no expiry and a CLI token sits in a file on a laptop.
**Options:** (A) 90 days, no refresh; (B) no expiry; (C) a sliding window with a refresh secret.
**Answer:** A.
**By:** agent. **Record:** ADR-0097.

**Question:** how many live CLI tokens may one user hold?
**Options:** (A) refuse at 10 with a message to revoke one; (B) revoke the oldest silently.
**Answer:** A. B would log another machine out without telling the user.
**By:** agent. **Record:** ADR-0097.

**Question:** the sign-in RPCs must be callable without a credential, on the public listener. Allow that?
**Options:** (A) serve them there with per-IP limits and a cap that fails closed; (B) require a client token, which defeats the sign-in.
**Answer:** A. It adds a surface and weakens no existing boundary. A live check of the real client IP behind the ingress is required before beta.
**By:** agent. **Record:** ADR-0097.

**Question:** can `fleet auth logout` revoke the token on the server?
**Options:** (A) add `RevokeOwnCliToken`, where a token revokes only itself; (B) delete the local copy only.
**Answer:** A. A token that can revoke only itself adds no privilege.
**By:** agent. **Record:** ADR-0097.

**Question:** macOS Keychain may prompt on every run for an unsigned binary. Ship it?
**Answer:** yes, as designed. The repeat prompt is a known issue until the binary is signed, and one real Mac is checked before beta.
**By:** agent. **Record:** ADR-0097.

**Question:** how is a real enrolment refusal marked on the wire?
**Options:** (A) the binary `grpc-status-details-bin` field; (B) a metadata key.
**Answer:** B, `x-fleet-enrol-refusal`. The binary field must hold a `google.rpc.Status` proto, so raw text there breaks other clients. fleetd stops only on `Unauthenticated` with exactly one known value. A marked refusal during renewal exits at once with status 78. A boot that ends on its deadline with a bare `Unauthenticated` exits 1 so systemd restarts it.
**By:** agent. **Record:** ADR-0089.

**Question:** should `fleet box setup`'s home-shell helper (`open_home`) filter output, now that every user is filtered?
**Answer:** yes, with no raw opt-out.
**By:** agent. **Record:** ADR-0096.

**Question:** the 1.99 `clippy::duration_suboptimal_units` lint failed six constants and two test asserts in `fleet-core`. Allow it or rewrite?
**Answer:** rewrite them with `from_mins` and `from_hours`. The workspace rule is no `allow`.
**By:** agent.

## 2026-11-21: round 2 build choices, second batch

**Question:** the journey test cannot name the `fleet-login` group on its host, and fleetd resolves login access from the real `/etc/passwd`. How does the test make fleetd accept the login directory?
**Options:** (A) a test seam; (B) a faked passwd file.
**Answer:** A, as `LoginConfig.access`, a field never read from a file or the environment, so the shipped binary has no env-var seam.
**By:** agent. **Record:** ADR-0095.

**Question:** who owns the logins root in tmpfiles? It came up because the box image has no user yet, and a missing user fails `systemd-tmpfiles --create` and the image build.
**Options:** (A) `user:fleet-login`, as first planned; (B) `root:fleet-login`.
**Answer:** B, `d /home/user/.claude-logins 2775 root fleet-login -`. It also stops the box user from changing the mode of the root.
**By:** agent. **Record:** ADR-0095.

**Question:** does sysusers add the box user to `fleet-login`?
**Answer:** no. Only `m fleet-job fleet-login` is there, because sysusers would create an account the image may name differently. The box image adds the box user, and the deploy README says so.
**By:** agent. **Record:** ADR-0095.

**Question:** does the status unit carry `ReadWritePaths` for the logins root? Whether a bound path stays writable under `ProtectSystem=strict` is unverified.
**Answer:** yes, `ReadWritePaths=-<root>` on the status unit and the agent unit, as a guard.
**By:** agent. **Record:** ADR-0094.

**Question:** what happens when `login_status_user` resolves to uid 0 or fleetd's own uid?
**Answer:** fleetd disables login status checks at startup with a fixed warning, under the systemd launcher only.
**By:** agent. **Record:** ADR-0094.

**Question:** is the status runner a trait or an enum?
**Answer:** an enum with `Local` and `Systemd` variants, because an async trait needs `dyn` boxing.
**By:** agent. **Record:** ADR-0094.

**Question:** where does the `keyring` dependency live, and is `TokenStore` async?
**Answer:** `keyring = "=4.2.0"` sits in `[workspace.dependencies]`, gated to macOS and Linux in fleet-cli. `TokenStore` is a sync, object-safe trait. `resolve_token` and `save_token` wrap each call in `spawn_blocking` under a 5 s timeout.
**By:** agent. **Record:** ADR-0097.

**Question:** when the keychain takes a new token, should it delete an existing token file?
**Answer:** no. The keychain wins in the precedence, and logout deletes both. A save that falls back to the file clears the keychain entry so a stale entry cannot shadow it.
**By:** agent. **Record:** ADR-0097.

**Question:** a stopped builder ran a scripted mutation check across six checks. What is the rule?
**Answer:** no mutation testing during a task, as `testing.md` says. A hand deletion of one check to watch its negative test fail is allowed and restored before commit. The scripted run found that the `expired_requests` test guards nothing, so it is rewritten test-first.
**By:** user.

**Question:** how does the CLI learn the web origin for the browser URL?
**Answer:** `StartCliLoginReply.web_origin` (additive field), set from the server's configured web origin. A server without one answers `UNAVAILABLE` and stores nothing.
**By:** agent. **Record:** ADR-0097.

**Question:** the ADR says no socket before `StartCliLogin` and that a launcher failure falls back, yet the port is in the start request. Which wins?
**Answer:** the CLI binds first, calls start, then opens the browser. A launcher failure falls back to device sign-in with a second start.
**By:** agent. **Record:** ADR-0097.

**Question:** which tokens does `fleet auth logout` revoke?
**Answer:** every distinct token held in the keychain and the file, then it deletes both. An environment token is left alone.
**By:** agent. **Record:** ADR-0097.

**Question:** what does `token_expires` print for a token with no expiry?
**Answer:** `never`; JSON carries `expires_at` as an empty string.
**By:** agent. **Record:** ADR-0097.

**Question:** how do the CLI tests get a Postgres?
**Answer:** a `postgres:17` container on 127.0.0.1:5432, because `docker compose` is not on the sandbox box.
**By:** agent. **Record:** none.

**Question:** a failed browser launch leaves the started loopback request pending, and the device fallback starts a second one. Add a cancel RPC or a launcher probe?
**Answer:** no. The request expires on its own and the ADR states the cost of two starts. A cancel RPC is a new anonymous surface.
**By:** agent. **Record:** ADR-0097.

**Question:** which poll and accept errors end a sign-in?
**Answer:** a device poll tolerates four transient failures (`UNAVAILABLE`, `DEADLINE_EXCEEDED`, `UNKNOWN`, `INTERNAL`) in a row and ends on the fifth. The loopback listener retries connection-level accept errors up to 16 times. Any other error ends the sign-in with a fixed message.
**By:** agent. **Record:** ADR-0097.

**Question:** does `fleet auth logout` exit 0 when a local copy could not be removed?
**Answer:** no. It prints every line, then exits 1 with a fixed "logout incomplete" message. A failed server revoke alone still exits 0, because the local copies are gone and the output says so.
**By:** agent. **Record:** ADR-0097.

**Question:** does `fleet auth login` revoke the stored token it replaces?
**Answer:** yes, best effort, before it saves the new token, through the same revoke call as `logout`. A failed revoke does not block the sign-in. Without it, a second login leaves the old token live for 90 days and the tenth-token cap blocks the eleventh login.
**By:** agent. **Record:** ADR-0097.

## 2026-11-21: test-diet phase 1 environment

**Question:** pueue had no config and no daemon, and the docker compose plugin is missing. How does the lane run long jobs and get Postgres?
**Why it arose:** the handoff requires pueue jobs and `DATABASE_URL` for the server tests.
**Options:** (A) start a private `pueued` and run `postgres:17` with plain `docker run`; (B) stop and ask.
**Answer:** A. Both are local, throwaway and reversible. The private pueue cannot see the box-setup lane, so timings are labelled as measured under shared load.
**By:** agent.

**Question:** build parallelism for the test binaries.
**Why it arose:** a full-parallel build was killed by the linker (signal 9).
**Options:** (A) `CARGO_BUILD_JOBS=2`; (B) leave it and retry.
**Answer:** A. The build took 21 minutes; the test run itself took 176 seconds.
**By:** agent.

## 2026-11-21: test-diet phase 2 step 1 layout

**Question:** how to merge each crate's `tests/*.rs` into one binary without breaking the spawn and Postgres test groups?
**Why it arose:** nextest groups address tests by binary id, and the repo rule keeps child-spawning tests in their own binary.
**Options:** (A) one `it` binary per crate plus a separate `fleetd::spawn` binary for the child-spawning files, groups rewritten as filters; (B) one binary per crate with no separation.
**Answer:** A. `linux_uid` and `fleet-forge` `live` stay separate because mise runs them by name. Shared `fleetd` helpers are declared once in `tests/it/main.rs` (clippy `duplicate_mod`).
**By:** agent.


## 2026-11-21: test-diet phase 2 step 2, fleet-core cut

**Question:** two DELETE rows named a `fleet-proto` test file as cover, chosen from file names. Do they hold?
**Why it arose:** the red proof deletes the production check and expects the named test to fail.
**Options:** (A) delete the unit tests; (B) reclassify per row after the red proof.
**Answer:** B. `catalog_contract` fails when `CatalogKind::Skill` renames, so the `kind_wire_names` unit test is deleted. `credential_host` never calls `host_kind` or `needs_host`, so those rows became CONVERT and sit in the new `credential_kind` table test in `fleet-core/tests/it`.
**By:** agent.

**Question:** the envelope and `Source` JSON rows were marked covered by the fleetd ingest and forwarder tests. Do they hold?
**Why it arose:** removing `skip_serializing_if` from an optional field and breaking `Source::from_str` left every ingest, forwarder, peek, heartbeat and store test green.
**Options:** (A) delete anyway; (B) convert into a `fleet-core` feature test.
**Answer:** B. `envelope_wire` pins source names, the `box` key, optional field omission and an old record without the newer fields. The box rename, the `Source` serde rename and the `EventId` string form stay covered by the fleetd tests and their unit tests are deleted.
**By:** agent.

**Question:** keep `pool::tests::pool_constants_match_adr`, which the table deletes?
**Why it arose:** no test pins the numeric values of `MAX_CREDENTIAL_REQUEUES`, `MAX_EXHAUSTED_WAIT` or the pool `MAX_LABEL_BYTES`; server tests use the constants symbolically.
**Options:** (A) delete and lose the ADR value guard; (B) keep the one test.
**Answer:** B. It is a type-level pin of ADR values and costs one test. The four enum round-trip tests are deleted: a renamed wire name fails the `cred_limit_*` server tests on the database CHECK constraints.
**By:** agent.

**Question:** keep `transcript::tests::fallback_is_built_once_per_line`?
**Why it arose:** it guards a build-once optimisation behind a `cfg(test)` counter. Removing the optimisation changes no output, so no other test can go red.
**Options:** (A) delete and lose the guard; (B) keep as is.
**Answer:** B. A red proof is impossible, so the brief forbids the delete.
**By:** agent.

**Question:** delete `repo::tests::verdict_holds_its_fields`?
**Why it arose:** it checks the derives of a plain struct.
**Options:** (A) delete; (B) keep.
**Answer:** A. Dropping `Clone`, `PartialEq` and `Eq` from `RepoVerdict` fails the build of `fleet-server`, which uses them in production code.
**By:** agent.

**Question:** the proto envelope, timing summary and shell command round-trip units were marked covered by fleetd, server and CLI tests. Do they hold?
**Why it arose:** dropping optional fields from the wire conversion left those tests green, so the cover was not real.
**Options:** (A) delete anyway; (B) convert into `fleet-proto/tests/it`.
**Answer:** B. `envelope_convert` and `timing_convert` round-trip every optional field set and unset, through protobuf encoding, and pin the queued event shape. Nine units are deleted. The refusal, cap and hostile-text tables stay as unit tests.
**By:** agent.

**Question:** keep `cap_tests`, which compares proto caps with constants in `fleet-cli` and `fleet-server` sources?
**Why it arose:** the module reads other crates by `include_str!`, which only a sibling crate test can do without a cycle.
**Options:** (A) keep; (B) convert into `fleet-proto/tests/it` with the same reads; (C) delete.
**Answer:** B. `cap_contract` holds the four checks, and each fails when its constant moves. The unit module is deleted.
**By:** agent.

**Question:** delete `github::tests::status_error_table` and `http_errors_map_to_fixed_forge_errors` from `fleet-forge`?
**Why it arose:** the `fleet-forge/tests/it` status table lacked the 399, 422, 599, 100, 299 and 600 edges that the unit table pinned.
**Options:** (A) keep the unit table; (B) add the edges to the `it` table, then delete.
**Answer:** B. `verify_maps_status_and_transport_errors` carries the edges. Replacing `map_http` or `status_error` with a constant fails it.
**By:** agent.

**Question:** delete the six `fleet-server` `main.rs` unit tests marked covered by `catalog_convert`, `model_allowlist`, `update_relay`, `internal_client_identity` and `enrol_verifier`?
**Why it arose:** those feature tests call library code, while the units call the private wiring in `main.rs`.
**Options:** (A) delete; (B) keep the units.
**Answer:** B. With the conversion call, the model allowlist, the release host grant, the identity guards and the enrol verifier removed from `main.rs`, all 52 covering and startup tests stay green, so the cover is not real. The six units and the eight wiring units (enrol refusal, feed poller, source build failure, repo wiring, boxes off, on and reconciler) stay.
**By:** agent.

**Question:** convert the dry-run selection and `FLEET_REPO_HOSTS` warning units of `main.rs`?
**Why it arose:** they drive `parse` and `warn_repo_hosts_ignored` directly, though both are reachable through the binary.
**Options:** (A) keep; (B) run the real binary in `internal_startup`.
**Answer:** B. Two process tests replace three units. Widening `catalog-convert` to any flag, or dropping the warning call, fails them.
**By:** agent.

**Question:** delete `boxes::manager` `constants_and_reasons_are_valid` and `error_text_is_fixed_and_distinct`?
**Why it arose:** the table marked them covered by `managed_box_rpc`.
**Options:** (A) delete; (B) keep as invariants.
**Answer:** B. They pin constants and the distinct fixed texts of a type, which no RPC test compares. They stay in a small inline module; the 33 database tests move to `tests/it/managed_box_manager.rs`.
**By:** agent.

**Question:** delete `auth::tests::the_work_redactor_masks_a_box_token`?
**Why it arose:** the table marked it covered by `work_redaction_wiring`.
**Options:** (A) delete; (B) keep.
**Answer:** B. The wiring test never sends an `fbx_` box token, so removing `with_box_tokens()` would stay green.
**By:** agent.

**Question:** convert the three https JWKS units and delete the fake API server fidelity unit?
**Why it arose:** the three share one TLS fixture with the kept oversize-reply test.
**Options:** (A) move the fixture to `tests/it`; (B) keep all four fixture users and delete only the fidelity test.
**Answer:** B. Moving the fixture would copy it, since the oversize test stays a unit. The fidelity test checks a test helper and is deleted.
**By:** agent.

**Question:** add the ImportWork per-user token refusal to `tests/it/auth.rs` and delete five `auth` units?
**Why it arose:** `BearerAuth::check` is used only by unit tests; the served path is `resolve`.
**Options:** (A) keep; (B) test through the served router.
**Answer:** B. `import_work_needs_a_per_user_token_where_export_takes_the_client_token` and the `work` row of `scope_matrix` fail when the `IMPORT_WORK` requirement or the FleetWork client scope changes. Four units are deleted.
**By:** agent.

**Question:** convert the Forgejo add path, `cred::pinned` socket rows, `update_feed` poller rows and `cred::release` hop rows to feature tests?
**Why it arose:** the table marked them as units over fakes or local sockets.
**Options:** (A) keep; (B) feature tests in `tests/it/` with a red proof per check.
**Answer:** B. `repo_forgejo.rs`, `cred_pinned.rs` (local TLS forge) and `update_relay.rs` fail when each named check is removed. The covered units are deleted; hostile-input tables, address classes and the status refusal map stay.
**By:** agent.

**Question:** convert `cred::store_app_tests`, the `app_mint` HTTP rows, the service file relay and the CSP unit?
**Why it arose:** the table marked them as convertible.
**Options:** (A) keep; (B) convert.
**Answer:** A. No non-test constructor gives a plaintext app client, so a feature test needs a production seam. The service relay and CSP rows were not attempted.
**By:** agent.


**Question:** which fleetd part A rows are deleted, and which stay units?
**Why it arose:** the table marked about 180 units across 19 modules as delete or convert. Red proofs by hand mutation across the whole fleetd suite showed which checks a feature or spawn test already guards.
**Options:** (A) delete and convert every row; (B) delete only rows whose check made a named feature test fail, keep the rest.
**Answer:** B. Askpass username branch and env marker (`askpass_process`, `finish`), the kimi legacy-snapshot note text (`runners`), `telemetry_addr` and the spec telemetry port (`runner` agent_exec_telemetry, `systemd_launcher`), and four `floor` units (permission mode, tools stamp, tools denied reason, model) fail a feature test when the check is removed. Those ten units are deleted. Mutating the enrol_store expiry filter, the cred holder check and the connect_proxy byte counter failed nothing, so those rows stay.
**By:** agent.

**Question:** move the agent_exec forwarder, broker, fetch, connect_proxy and bin client units into `tests/`?
**Why it arose:** their types are public, but each moved test needs a rewritten helper block and its own red proof.
**Options:** (A) move now; (B) leave in place and record.
**Answer:** B. Moving them without a per-check red proof would delete untested cover. The `config`, `feed` and `fetch_service` rows use private modules and need a visibility change, which the brief forbids. They stay KEEP.
**By:** agent.

**Question:** which fleetd part B and C rows are deleted, and which stay units?
**Why it arose:** the table marked profile_apply, update and runner::token rows as covered by feature tests; jobs, jobsock, forge, hook, limit, workspace and runtime rows needed new feature tests.
**Options:** (A) delete and convert every row; (B) delete a unit only when a mutation of the production check failed it and also failed a covering feature test, keep the rest.
**Answer:** B. 43 profile_apply units (mapping and refusal rows, golden output rows), 3 update version-gate units and 13 runner::token units were deleted after 107 scripted mutations. Validator tables, boundary caps, floor-merge and prompt rows stay as table KEEP rows. The jobs wiring rows, jobsock listener, forge::http, hook peer-uid, limit, workspace and runtime rows stay: no mutation of their checks failed a feature test and a conversion needs a real second uid, private Stream internals or a credential-bound runner.
**By:** agent.

**Question:** which fleet-cli unit rows are deleted or converted, and which stay units?
**Why it arose:** the table marked about 27 token-scrub rows as lacking integration cover and several others as covered by feature tests.
**Options:** (A) delete and convert every row; (B) convert the scrub rows into table-driven feature tests, delete a unit only when a hand mutation of its check failed a feature test, keep the rest.
**Answer:** B. The scrub units in batch, list, stats, telemetry and profile moved into one table per command in `tests/it/scrub.rs`, each red-proved by replacing the scrub calls in its output file. The `add_ref` outcome units, the refuse-mode and secret-in-live-state apply units and the exit-code unit were deleted after a mutation failed an integration test. The readback-tamper unit stays because it uses the private `add_ref_with` seam. Mutating the config missing-token check, the request timeout, the drift model, attribution, allow and deny checks, the apply name-taken and clean-capture checks, the baseline secret, same and name-taken checks, and the sync profile caps failed no integration test, so those rows stay units.
**By:** agent.
## 2026-11-21: cli-polish lane

**Question:** why does the box shell not follow a terminal resize? It came up as a bug report.
**Answer:** the CLI and the server already forward the new size and fleetd sets it on the PTY, but the PTY slave is not the controlling terminal of the `systemd-run` child, so the kernel raises no `SIGWINCH` and `systemd-run` never re-reads the size. fleetd now signals the child with `SIGWINCH` after it sets the size. `setsid` plus `TIOCSCTTY` would need `unsafe`, which the workspace forbids.
**By:** agent. **Record:** none.

**Question:** which exit status does Ctrl-C give? Outside a shell the CLI installs no handler, so SIGINT already ends it with the shell status 130.
**Answer:** only `fleet exec` after the open mapped SIGINT to status 1. It now exits 130 through `CliError::Interrupted`. SIGTERM keeps status 1 with the fixed text `terminated`. Exit 143 for SIGTERM is deferred.
**By:** agent. **Record:** ADR-0096.

**Question:** what does `fleet submit --repo owner/name` mean, and which forms does submit accept?
**Options:** (A) expand to `https://github.com/owner/name` in the CLI; (B) add a server-side short form.
**Answer:** A. The server takes only an `https://` URL at submit (`https_url` in `jobs.rs`), and `host/owner/name` is refused there too. A reference with exactly one `/` and no `://` is short, and no full form has one slash. The CLI checks it with the GitHub grammar and refuses a bad one with the fixed `RepoInvalid` notice before any RPC. Every other form goes to the server unchanged. A non-GitHub host needs the full URL. A server refusal of a short form now prints the expanded URL and says to pass an `https://` URL for another host.
**By:** agent. **Record:** none.

## 2026-11-21: job sandbox hides /proc/meminfo

**Question:** how do jobs read `/proc/meminfo`? It came up because `ProcSubset=pid` in `fleet-agent@.service` removes every non-pid procfs entry.
**Options:** (A) probe `BindReadOnlyPaths=/proc/meminfo` beside `ProcSubset=pid` on a Box; (B) drop `ProcSubset=pid`; (C) leave it.
**Answer:** B. Drop `ProcSubset=pid` from `fleet-agent@.service` and the install smoke command. The setup and install units keep it. Fleet is closed pre-alpha, so the weaker layer is taken.
**By:** user via coordinator. **Record:** ADR-0099.

## 2026-11-21: default login and idle status check

**Question:** what do "ready" and "least-used" mean for a Job that names no login?
**Why now:** the orchestrator's routine choice (a Job with no named login takes the least-used ready login) needs a definition before code.
**Options:** fewest Jobs ever; fewest queued and running Jobs; most recent use only.
**Answer:** ready is state `ready` with an unset or future expiry. Least used is the fewest `QUEUED` and `RUNNING` Jobs, then the oldest latest Job (never used first), then the oldest row. Fewest-ever favours the newest login forever, and recency alone ignores load.
**By:** agent. **Record:** ADR-0100.

**Question:** where does the default resolve, and which submit paths use it?
**Why now:** an empty `claude_login` on `SubmitJob` already means `--no-login`, and a retry compares the stored login with the request.
**Options:** inside `SubmitJob`; in the CLI by ranking; the server computes it and returns it in `ListLogins`, and the web form calls the same function.
**Answer:** the last. The CLI and the web form default; the gRPC empty field, the smoke Job, batch, CI fix and judge Jobs do not. The table is in the ADR.
**By:** agent. **Record:** ADR-0100.

**Question:** does the CLI still refuse several ready logins?
**Answer:** no. The server picks. The CLI refuses only when logins exist and none is ready.
**By:** agent. **Record:** ADR-0100.

**Question:** how does the status sweep learn which logins have a running Job?
**Why now:** the reporter and the runner are separate tasks in fleetd.
**Options:** ask the server; scan processes; a shared counter.
**Answer:** a shared `BusyLogins` count. The runner holds a guard for the Job's agent run and the sweep skips held logins. It needs no network call and no process scan.
**By:** agent. **Record:** ADR-0100.

**Question:** what does the web form do when the user has logins and none is ready?
**Why now:** review-bugs asked for a refusal like the CLI's.
**Answer:** keep the ADR: the form submits with no login, as before. The CLI refusal stays the only gate.
**By:** agent. **Record:** ADR-0100.

**Question:** a double submit with one form key can default to a different login. What happens?
**Why now:** review-bugs and review-security both flagged a `KeyConflict` on browser resubmit.
**Answer:** the web submit reads the stored Job's login for the key first and reuses it. It calls the default only for a new key.
**By:** agent. **Record:** ADR-0100.

## 2026-11-22: asks and own boxes contract (Wave 0)

**Asked by:** the ask-contract lane, while writing the Wave 0 contract.

**Question:** which ADR numbers do the new ADRs take?
**Why now:** ADR-0099 and ADR-0100 are taken on main, so the plan's 0099 to 0104 shifted.
**Options:** renumber from 0101; take the free numbers elsewhere.
**Answer:** 0101 asks, 0102 job channel, 0103 images, 0104 phone and push, 0105 Own Boxes, 0106 enrolment exchange.
**By:** agent. **Record:** ADR-0101 to ADR-0106.

**Question:** does the 4 hour TTL cap apply to plans too?
**Why now:** the plan caps decisions at 4 hours and gives plans a 2 hour default with no cap.
**Options:** cap plans at 4 hours; cap plans higher.
**Answer:** one cap of 4 hours for both kinds. A longer wait pins a box slot.
**By:** agent. **Record:** ADR-0101.

**Question:** how does Reopen (U22) interact with the reroll cap?
**Why now:** Reopen revives an expired plan and could loop forever.
**Options:** free reopen; reopen counts as a reroll.
**Answer:** it counts as a reroll, works only while the Job is alive and rerolls remain, and applies to plans only.
**By:** agent. **Record:** ADR-0101.

**Question:** is the reroll cap 3 rerolls or 3 versions?
**Why now:** designer item U21.
**Answer:** 3 rerolls, so version 4 is the last.
**By:** agent. **Record:** ADR-0101.

**Question:** how do spec and outcome cross the wire?
**Why now:** a proto field per spec field puts two field lists in the tree.
**Options:** typed proto messages; canonical JSON strings validated once by `fleet_core::ask`.
**Answer:** JSON strings (`spec_json`, `outcome_json`).
**By:** agent. **Record:** ADR-0101.

**Question:** is renewal of an own-box token anonymous?
**Why now:** clone detection needs the replayed token to reach the handler, and the auth layer rejects an unknown token first.
**Options:** authenticated renewal; anonymous with the token in the body.
**Answer:** anonymous. ADR-0098's list grows from 3 to 5 paths.
**By:** agent. **Record:** ADR-0106.

**Question:** may a user mint a box token for an `own-` name?
**Why now:** widening `BoxName` to accept `own-` would let `issue_box_token` accept it.
**Answer:** no. `issue_box_token` refuses `own-` names with `BoxNameTaken`. Only the enrolment exchange creates one.
**By:** agent. **Record:** ADR-0105.

**Question:** what does fleetd do with `ask_enabled`?
**Why now:** the plan says opt-in and default off.
**Answer:** a config file field, default false. The runner wiring belongs to the fleetd lane.
**By:** agent. **Record:** ADR-0102.

**Question:** what happens to a spec that names an image before Wave 2?
**Answer:** it is refused while `IMAGES_ENABLED` is false.
**By:** agent. **Record:** ADR-0103.

**Question:** push channel, expiry behaviour and self-host platform (the architect's three decisions).
**Answer:** the recommended options: Web Push in Wave 2 with no push before; decisions take `default_key` and plans stop at expiry; Linux with systemd only.
**By:** agent. **Record:** ADR-0104, ADR-0101, ADR-0105.


**Question:** how does the server hold an answer for the undo window?
**Why now:** the plan asks for a revocable 6 s hold and the proto has no revoke field.
**Options:** a service field a test sets; a `held_until` column read by the poll.
**Answer:** `ask.held_until`. A poll reads a held answer as `open`. Tests backdate the column. The store has `Asks::revoke`; the RPC waits for a proto field through the coordinator.
**By:** agent. **Record:** ADR-0101.

**Question:** how do plan children travel?
**Why now:** a plan outcome must carry the embedded decisions' answers.
**Answer:** each embedded decision is a child ask. `AnswerAsk` on a plan merges the answered children into the steer outcome as JSON and re-validates it through `fleet_core::ask`. A plan reroll carries answered children into the new version.
**By:** agent. **Record:** ADR-0101.

**Question:** do `ReopenAsk` and the transcript event ship now?
**Why now:** both are in the contract, neither is in the task list.
**Answer:** no. `ReopenAsk` answers `UNIMPLEMENTED`; the transcript event waits for the fleetd lane.
**By:** agent. **Record:** ADR-0101.

**Question:** does the CLI ship in this lane?
**Why now:** `Command::Asks` and `Session` live in `crates/fleet-cli/src/lib.rs`, outside the lane's scope.
**Answer:** no. The stub stays and the coordinator is asked for the lib.rs wiring.
**By:** agent. **Record:** none.

## 2026-11-22: own-box test and job isolation

**Asked by:** coordinator, planning the own-box test on one Lima VM for simon.
**Question:** how do concurrent jobs on one own box stay isolated from each other?
**Why now:** the user wants one Lima VM running several isolated jobs with an owner-set concurrency limit, and asked whether Sysbox or one VM per job is needed for network isolation. Each job already has its own network namespace (`PrivateNetwork=yes`, egress through a per-job unix socket to the fleetd proxy). The shared pieces are the `fleet-job` uid, `/proc`, the job directories and the login directory.
**Options:** A, a pool of slot users `fleet-job-1..8` on the existing per-job units, with a box-level `fleet-jobs.slice`; B, a Sysbox container per job (needs a launcher rewrite, CE gives weak cross-job isolation, Debian is not a listed distro); C, one Lima VM per job (nested virt needs an M3 or newer Mac with macOS 15 or newer, VMs are created outside fleetd).
**Answer:** A now. B is deferred, to be revisited when jobs need Docker inside; it stays on the backlog and nothing is built for it. C is rejected for now. If the isolation lane conflicts heavily with other lanes, defer it and run the concurrency, box-facts and Lima lanes without it.
**By:** user. **Record:** `OWN-BOXES-TEST-PLAN.md` and `RESEARCH-sysbox-job-isolation.md` in the coordinator scratchpad; no ADR yet (ADR-0108 concurrency and ADR-0109 box facts are planned; the isolation ADR follows its lane).


**Question:** what does the server do with the fleetd version in the exchange request?
**Answer:** it ignores it. The heartbeat carries the version.
**By:** agent. **Record:** ADR-0106.

**Question:** what does `fleet box own add` print as the install command?
**Why now:** the fleetd own-box client does not exist, so no command is defined.
**Answer:** a placeholder `sudo fleetd enrol-own --server <url> --code <code>`. The fleetd lane replaces it.
**By:** agent. **Record:** ADR-0105.
**Question:** which platforms does the own-box installer support?
**Why now:** the handoff limits alpha.
**Answer:** Linux with systemd only, no Docker image, no macOS.
**By:** agent. **Record:** ADR-0105.

**Question:** does an own box get the box shell?
**Why now:** the egress floor cannot be enforced on user hardware.
**Answer:** off; the shell service starts only for a managed box.
**By:** agent. **Record:** ADR-0105.

**Question:** which user owns the login directory on an own box?
**Why now:** the default login user `user` may be someone's real account.
**Answer:** the installer creates a `fleet-owner` login user in `fleet-login` and a default login at `/home/user/.claude-logins/main`.
**By:** agent. **Record:** ADR-0105.

**Question:** where do the one-time code and the box token live?
**Why now:** fleetd must delete the code and rewrite the token, and `/etc/fleetd` is root-owned.
**Answer:** the fleetd state directory (`/var/lib/fleetd`, 0700): `enrol-code` and `own-box` (0600). The state file holds the box name because the renew reply has none.
**By:** agent. **Record:** ADR-0106.

**Question:** when does an own box renew, and is there a cap?
**Why now:** ADR-0106 sets a 7 day token and half-life renewal.
**Answer:** renew at half of the remaining life, clamped to the managed-box bounds, at most 0.9 of the life, capped at 7 days.
**By:** agent. **Record:** ADR-0106.

**Question:** how does fleetd learn it is an own box, and which URL does it exchange against?
**Why now:** a second URL variable adds a config path to validate.
**Answer:** `FLEETD_OWN_BOX=1` (file key `own_box`); the exchange reuses `FLEET_SERVER_URL`.
**By:** agent. **Record:** ADR-0105.

**Question:** may an own box use the plaintext credentials opt-in?
**Why now:** pre-alpha tolerates a weaker boundary but the box holds a bearer token on user hardware.
**Answer:** no; `FLEETD_ALLOW_PLAINTEXT_CREDENTIALS` is refused in own mode.
**By:** agent. **Record:** ADR-0106.

**Question:** what happens when saving the renewed token fails?
**Why now:** the old token is already revoked server-side, so retrying the renew would revoke the box.
**Answer:** fleetd logs a warning and keeps the new token in memory. A restart then loads the old, revoked token, and the owner removes the box and enrols a new one.
**By:** agent. **Record:** ADR-0106.

## 2026-11-22: enable managed boxes on the dev server

**Question:** does `FLEET_ENROL_LISTEN` conflict with the `FLEET_INTERNAL_CLIENTS` allowlist in `infra/deployment.yaml`?
**Why now:** the rustdoc of `Config::from_env` said the enrolment listener requires no allowlist.
**Options:** drop the allowlist from the Deployment; keep it and fix the rustdoc.
**Answer:** keep it. `internal_client::resolve` requires the allowlist when `FLEET_INTERNAL_LISTEN` is on and refuses it only when that listener is off. The Deployment runs both listeners, so the allowlist stays. The rustdoc is corrected.
**By:** agent. **Record:** `crates/fleet-server/src/config.rs`.

**Question:** which user and home does the box image define?
**Why now:** the home PVC mounts at `/home/box`, and the image had no such user. fleetd defaults `login_user` to `user` and the units bind `/home/user/.claude-logins`.
**Options:** mount the home at `/home/user` and create `user`; create `box` and move the logins root to `/home/box`.
**Answer:** create `box` (uid 2000, member of `fleet-login`) and rewrite the logins root in the image units and tmpfiles to `/home/box`, with `FLEETD_LOGIN_USER=box` and `FLEETD_LOGINS_DIR` in `box.env`. The mount path default stays.
**By:** agent. **Record:** ADR-0107.

**Question:** how does the box image digest reach `FLEET_BOXES_IMAGE`?
**Why now:** Image Updater rewrites `image:` fields and cannot manage an env value.
**Options:** a pull request from CI into `infra/deployment.yaml`; a kustomize patch in the operator repo; a manual edit.
**Answer:** the `build-box` job opens a pull request that writes the digest. The value ships empty, which keeps boxes off until the first pin is merged.
**By:** agent. **Record:** ADR-0107.

**Question:** how does the CI job build `fleetd` for the box image?
**Why now:** the runner has Docker only, and `build-image.sh` called `cargo zigbuild` on the host.
**Answer:** a builder Dockerfile (`deploy/sandbox/Dockerfile.fleetd`) exports the binary, the same way `Dockerfile.fleet-server` builds. The local script uses it too.
**By:** agent. **Record:** ADR-0107.

**Question:** which secret lets the job push a branch and open the pull request?
**Why now:** the job token is read-only on the repository.
**Answer:** a new secret `BOXES_PR_TOKEN`. The step skips when it is unset. The maintainer creates it.
**By:** agent. **Record:** ADR-0107.

## 2026-11-22: box pin follow-up

**Question:** which storage classes do boxes use?
**Why now:** ADR-0091 assumed fleet-owned StorageClass objects and loop-device PVs.
**Answer:** the existing `longhorn` (home) and `lvm-local-nvme` (scratch), set through `FLEET_BOXES_STORAGE_CLASS` and `FLEET_BOXES_SCRATCH_STORAGE_CLASS` in `infra/deployment.yaml`. `storageclass.yaml`, `loop-pvs.*` and `reset-slot.sh` are marked superseded, not deleted.
**By:** user. **Record:** ADR-0108.

**Question:** who owns the static box cluster objects?
**Why now:** ADR-0108 was a draft with an operator app and hand apply as options.
**Answer:** no operator. Homelab owns them through GitOps. ADR-0108 is Accepted. Quota 11 pods and 21 PVCs and `fleet-box-static` stay with homelab.
**By:** user. **Record:** ADR-0108.

**Question:** how does the enrol URL reach box pods, and how is TLS handled?
**Why now:** fleetd managed mode needs an https enrol URL and the listener is plain h2c.
**Answer:** `https://fleet-enrol.simonmalm.com` through the cluster gateway (homelab adds the route). The 7073 Service port carries `appProtocol: kubernetes.io/h2c` (already set). The server reads new `FLEET_BOXES_SERVER_URL` and `FLEET_BOXES_ENROL_URL` and puts `FLEET_SERVER_URL`, `FLEETD_MANAGED=1` and `FLEETD_ENROL_URL` in the pod env. The image no longer bakes them; a `PassEnvironment=` drop-in hands them to fleetd.
**By:** user (URL, route), agent (env mechanism). **Record:** ADR-0107.

**Question:** how does the box image digest reach `FLEET_BOXES_IMAGE`?
**Why now:** this replaces the pull request decision of the `boxes-enable` entries above.
**Answer:** no CI pin PR. `build-box` prints the digest in the job summary. The coordinator runs `pin-image.sh` at release. `BOXES_PR_TOKEN`, `BOX_SERVER_URL` and `BOX_ENROL_URL` are gone from the workflow and docs. The release docs gain a step to bump the workspace version before tagging.
**By:** user. **Record:** ADR-0107.

**Question:** may `FLEET_BOXES_*` overrides be set while `FLEET_BOXES_IMAGE` is empty?
**Why now:** the Deployment must carry the storage classes and URLs while boxes stay off until a digest is pinned, and the server refused any override without the image.
**Options:** keep the refusal and set the overrides only at pin time; ignore overrides while the image is unset.
**Answer:** ignore them. The image stays the single on switch, and the pin then changes one value. The startup test now asserts the override is ignored.
**By:** agent. **Record:** `crates/fleet-server/src/config/boxes.rs`.

**Question:** which ADR numbers do the next planned ADRs take?
**Why now:** 0108 is taken.
**Answer:** own-box concurrency is ADR-0109 and box facts is ADR-0110. Later lanes use them.
**By:** user. **Record:** this entry.

## 2026-11-22: box lifecycle and scratch

**Question:** when does a managed box scale down, and what survives?
**Why now:** scratch is Retain and leaks, and ADR-0088 defers idle scale to zero.
**Answer:** WORKING and WAITING_JOB keep the pod. WAITING_USER pushes a WIP checkpoint branch and its question, then scales to zero after a grace. FINISHED and FAILURE scale to zero after idle. Resume is a fresh pod on the checkpoint branch with the Claude transcript from the home volume and a continue prompt that carries the answer. Home persists, deleted after 30 idle days with the box record kept. Scratch is one persistent claim per user, shared by that user's pods and jobs, kept after scale-down for a time limit (24h proposed), then deleted by the server.
**By:** user. **Record:** ADR-0111 (to be written).

**Question:** timer values and who sets them.
**Why now:** the lifecycle needs numbers before it is built.
**Options:** global defaults now, per-user settings later; per-user settings from the start.
**Answer:** global defaults now: grace 10 min after WAITING_USER, 15 min idle after FINISHED or FAILURE, scratch 24h after scale-down, home 30 days idle. Per-user settings later.
**By:** agent, on the user's "take recs". **Record:** ADR-0111 (to be written).

## 2026-11-22: box console logs

**Question:** how does the guest journal reach `kubectl logs`, and does fleetd need a new startup line?
**Why now:** managed boxes fail to enrol and nothing inside the guest is visible.
**Answer:** a journald drop-in forwards the journal to `/dev/console` at info level. fleetd already logged the managed mode but not its settings, so that one line gains the enrol URL, token path, token file presence and whether each env var was set. No `ExecStartPre` env dump and no `StandardOutput=journal+console` on fleetd: the journald forward already carries fleetd output.
**By:** agent. **Record:** `deploy/sandbox/image/journald-console.conf`.

**Correction 2026-11-26:** the forward does not make the guest journal reach `kubectl logs` under Kata. `kubectl logs` stays empty and `kubectl exec` fails, so the drop-in does not serve its stated purpose. ADR-0128 replaces the route: fleetd ships the journal tail to the server.

## 2026-11-22: box lifecycle build choices (lane lifecycle-core)

**Question:** is the idle scale-to-zero line in the phase 2 routine choices still in force?
**Why now:** the line "No scale-to-zero for idle boxes in phase 2" (about line 63) contradicts the lifecycle the user chose above.
**Answer:** superseded by ADR-0111. The old line stays as history, the file is append-only.
**By:** agent. **Record:** ADR-0111.

**Question:** which service carries the checkpoint ack RPC?
**Why now:** adding `AckCheckpoint` to `FleetWorker` broke every fleetd test stub that implements that trait.
**Options:** extend `FleetWorker` and edit the stubs; a new box-scope service.
**Answer:** new `FleetBoxLifecycle` service, classified box-only by path prefix.
**By:** agent. **Record:** `fleet.proto`, `auth.rs`, ADR-0042.

**Question:** does `FLEET_BOXES_LIFECYCLE` gate the ack RPC?
**Why now:** the handoff says the flag is config only with no behaviour.
**Answer:** no. The flag is parsed into `Config` and not plumbed into `FleetService`. The RPC only writes columns nothing reads yet.
**By:** agent. **Record:** ADR-0111.

**Question:** where does the pause deadline live?
**Answer:** a nullable `managed_box.pause_deadline_at` column, set by the L3 manager. Server timestamps only, on the DB clock.
**By:** agent. **Record:** migration 0070.

**Question:** how do `set_state` and `retire_revoking` treat `paused`?
**Answer:** they refuse a move to `paused` and from `paused` to `creating`. Only `pause` and `resume` make those moves, because each also touches tokens and owner clocks in the same transaction.
**By:** agent. **Record:** `managed_box.rs`.

**Question:** does a paused box count toward slots?
**Answer:** no for `count_live`, yes for the unique index `managed_box_one_live_per_owner`.
**By:** agent. **Record:** ADR-0111.

**Question:** what shapes may checkpoint values take?
**Answer:** branch `^[A-Za-z0-9._/-]{1,200}$` with git ref rules refused (no `..`, no `.lock` suffix, no leading `-`), sha 40 or 64 lowercase hex, Claude session id `^[A-Za-z0-9-]{1,64}$`. Enforced as newtypes at the handler and again by CHECK constraints.
**By:** agent. **Record:** `checkpoint.rs`, migration 0070.

**Question:** what does `Job.resume` carry before the claim path is built?
**Answer:** `None` from the store mapping. L3 fills it.
**By:** agent. **Record:** `store.rs`.

## 2026-11-22: box lifecycle platform lane (L2)

**Question:** how does `spec.rs` know the lifecycle flag, and where does the access mode live?
**Why now:** the pod builder reads only `BoxesConfig`, and the handoff keeps the ephemeral volume behind the flag.
**Options:** pass the flag to every builder; carry it in `BoxesConfig`.
**Answer:** `BoxesConfig` carries `scratch_persistent` (set from `FLEET_BOXES_LIFECYCLE` in `Config::from_lookup`) and `scratch_access_mode` (`FLEET_BOXES_SCRATCH_ACCESS_MODE`, `rwop` default, `rwo` fallback).
**By:** agent. **Record:** `deploy/boxes/README.md`, ADR-0111.

**Question:** which label does a scratch claim carry?
**Why now:** the existing `fleet.dev/owner` label holds a digest that CEL cannot compare with a claim name.
**Answer:** `fleet.simonmalm.com/owner` with the raw owner id, on the claim only. The claim name carries the id already, so nothing new leaks.
**By:** agent. **Record:** `spec.rs`, `admission-policy.yaml`.

**Question:** how is a scratch size above 8Gi handled?
**Answer:** `BoxesConfig::new` refuses it at startup, so the builder needs no second check.
**By:** agent. **Record:** `config.rs`.

**Question:** how wide is the PV patch authority?
**Why now:** home PVs share the namespace and class with scratch PVs.
**Answer:** the VAP also requires the claim name `^scratch-[0-9]+$`, so fleet-server cannot flip a home volume. Stricter than the plan.
**By:** agent. **Record:** `deploy/boxes/pv-reclaim.yaml`.

**Question:** does `delete_scratch_pvc` act on a `Terminating` claim?
**Answer:** no. It returns success: the PV was patched on the first call.
**By:** agent. **Record:** `kube_platform.rs`.

## 2026-11-22: box lifecycle build choices (lane lifecycle-fleetd)

**Question:** how does fleetd know the lifecycle is on?
**Why now:** `FLEET_BOXES_LIFECYCLE` is a server flag and does not reach the box.
**Options:** forward the flag into the pod; a box config key.
**Answer:** config keys `lifecycle` and `resume_session`, both default false. A deployment sets the server flag and the box key together.
**By:** agent. **Record:** `config.rs`.

**Question:** which branch holds the checkpoint?
**Answer:** `fleet-wip/<job id>` on the Job's repo, force-free: the push is fast-forward only and the Job's own `swarm/<job id>` branch is left alone.
**By:** agent. **Record:** `checkpoint.rs`.

**Question:** how does the resume prompt get the question and answer?
**Why now:** `ResumeInfo` carried neither.
**Answer:** two optional fields, `question` and `answer`, added to `ResumeInfo` (fields 5 and 6). The server fills them in lane L3. fleetd cuts each to 8000 characters.
**By:** agent. **Record:** `fleet.proto`, `resume.rs`.

**Question:** when does `claude --resume` run?
**Answer:** only with `resume_session` on, an acked checkpoint, a recorded session id and that session's transcript under the login's config dir. Anything else starts fresh with the continue prompt. The fallback is the tested path.
**By:** agent. **Record:** `resume.rs`.

**Question:** how does `docker-data.sh` decide to format?
**Answer:** `blkid -p` finds no signature: format. ext4: `e2fsck -p`, exit above 1 fails. Any other signature: refuse. Device and mount point are arguments so the test can stub them.
**By:** agent. **Record:** `docker-data.sh`.

## 2026-11-22: box lifecycle build choices (lane lifecycle-manager)

**Question:** which switch turns the manager passes on?
**Options:** a second flag; `FLEET_BOXES_LIFECYCLE`, which already turns on the persistent scratch volume.
**Answer:** the existing flag. Pause without a persistent scratch claim loses the Docker cache and leaks nothing worth a second switch. With it off, behaviour is unchanged.
**By:** agent. **Record:** `boxes/config.rs`, `boxes/manager.rs`.

**Question:** what happens to the Job that waits on an Ask when the pod is deleted?
**Why now:** the lease reaper marks an expired `RUNNING` Job `LOST` and the Ask reaper cancels the open Ask of a Job that is not `RUNNING`, so ADR-0111's "the lease requeues" loses the Ask.
**Options:** let the lease expire; a new job state; park the Job `RUNNING` with an extended lease.
**Answer:** park it `RUNNING` with an extended lease, requeue it (no box, no lease) at resume. Home expiry fails it with a fixed reason. No new state, no change to the reapers.
**By:** agent. **Record:** `boxes/lifecycle.rs`, ADR-0111.

**Question:** how do tests move the clock?
**Answer:** durations are injectable in `LifecycleConfig`; tests backdate stored timestamps with SQL, because the server reads the Postgres clock.
**By:** agent. **Record:** `tests/it/box_lifecycle_manager.rs`.

**Question:** where does the resume backoff live?
**Answer:** in memory per manager instance, 5 seconds doubling to 300. A restart resets it, which only costs one early retry.
**By:** agent. **Record:** `boxes/manager.rs`.

**Question:** which logins does home expiry mark `auth_failed`?
**Answer:** the owner's Claude logins that are not bound to an `own-` box and not tombstoned.
**By:** agent. **Record:** `boxes/lifecycle.rs`.

**Question:** how does the box guest journal reach the node?
**Why now:** managed boxes boot under Kata and never enrol, and `kubectl logs` is empty.
**Answer:** `box-bootlog.service` appends `journalctl -b -f` to `/var/log/fleet/boot.log` (first `/home/box/.fleet-boot.log` on the home volume, moved by ADR-0128). Each start keeps the last 1 MiB of the previous log. Only variable names and token file names and sizes are written.
**By:** agent. **Record:** `deploy/sandbox/image/box-bootlog.sh`. Amended 2026-11-26: the log is mode 0640 group `fleet-log` (ADR-0128), and moved to the root-owned `/var/log/fleet/boot.log` after the security review (SEC-002).

## 2026-11-23: login sync, removal and usage (lane login-remove)

**Question:** how does the server learn that a login directory is gone?
**Why now:** a login row stayed `ready` after the directory was deleted by hand, because fleetd reports only directories it finds.
**Options:** a `vanished` state on `ReportLogin`; a server-side stale-row sweep; a new `SyncLogins` RPC with the names on disk.
**Answer:** `SyncLogins`, sent after each full sweep, per-Box token. fleetd does not hold a user token and cannot list the server's rows, so only a presence list works. A failed or oversize listing sends nothing, and `pending` rows stay.
**By:** agent. **Record:** ADR-0112.

**Question:** tombstone or delete the row on remove and sync?
**Options:** tombstone (matches other credentials); hard delete.
**Answer:** hard delete. A tombstoned name refuses every later report with `ALREADY_EXISTS`, and a login row has no `credential_use` rows. Pool memberships cascade.
**By:** agent. **Record:** ADR-0112, `cred/logins.rs`.

**Question:** does `fleet box logins remove` delete the directory through the box shell?
**Options:** type `rm -rf` into the box shell; print the command.
**Answer:** print the command. The shell path needs a terminal and a running box, and the fleetd mount stays read-only (ADR-0095).
**By:** agent. **Record:** ADR-0112, `box_cmd.rs`.

**Question:** which message does a remove of another user's login return?
**Answer:** the same fixed `NOT_FOUND` as an unknown name, so a user cannot probe which names others hold.
**By:** agent. **Record:** `service/logins.rs`.

**Question:** which token count does the usage column show?
**Options:** in plus out; all four counters.
**Answer:** `tokens_in` plus `tokens_out`. Cache reads dominate the sum and say little about plan use.
**By:** agent. **Record:** ADR-0112.

**Question:** build Claude plan-limit usage (`/usage`)?
**Answer:** no. The only documented source is the statusline input of a running session. The other routes are undocumented, rate limited or cost a model turn. Recorded as unverified in ADR-0112.
**By:** agent. **Record:** ADR-0112.

**Question:** was the architect agent consulted before the RPC design?
**Answer:** no. The design is two RPCs and three fields on an existing service, and the handoff left the wire choice to the lane. ADR-0112 records the choice and the rejected options.
**By:** agent. **Record:** ADR-0112.

### 2026-11-23: Does SyncLogins bind to the exact reporting box, and may RemoveLogin clear a tombstone?
- Why it arose: the security review flagged that a Managed Box can delete the user's rows bound to another Managed Box, and that `RemoveLogin` deletes tombstoned rows.
- Options: exact `login_box = $3`; keep the `ReportLogin` rule that treats a user's Managed Boxes as one binding; filter tombstones out of `RemoveLogin`.
- Answer: keep the shared Managed Box rule, since a replaced box keeps the home volume and exact binding would strand rows. Let a user clear a tombstone on their own login. Both are written in ADR-0112.
- By: agent

### 2026-11-23: Which apt layer goes into a base image, and what else?
- Why it arose: the v0.6.10 `build-box` job stalled on `apt-get install` against a slow Ubuntu mirror. The user chose to take apt off the release path (option 3).
- Options: base image with the apt layer only; base image with apt, the docker static binary and claude.
- Answer: apt only. The docker and claude downloads are pinned by version and sha256, come from CDNs that did not stall, and change when a version bumps; moving them would force a base rebuild per bump. Not measured.
- By: agent. Record: ADR-0113.

### 2026-11-23: Does the `tooling` step of `build-box` need the same treatment?
- Why it arose: it runs `apt-get install docker.io curl` on the runner, the same mirror that stalled.
- Options: leave it; add `Acquire::Retries`; bake a runner image.
- Answer: leave `build-box` as is, as the handoff said. The step is the same exposure and still on the release path. Report to the coordinator: a pre-baked runner image with docker is the real fix; retries are a cheap mitigation. The new `build-box-base` job sets `Acquire::Retries=5` on its own tooling step.
- By: agent. Record: ADR-0113.

### 2026-11-23: Where does the base build job live?
- Why it arose: `image.yml` triggers on tags; a main-push trigger with a path filter would run every job in it (server, ui, box) on each base change.
- Options: add `if:` guards to every job; a separate workflow.
- Answer: separate `.forgejo/workflows/image-base.yml`, triggered by a push to `main` touching `base.Dockerfile` or by `workflow_dispatch`.
- By: agent. Record: ADR-0113.

### 2026-11-23: Which toolchain and dependency layers go into a builder image?
- Why it arose: release builds installed pip, zigbuild, the musl targets and the registry on every run, and `npm ci` on every UI build.
- Options: toolchain only; toolchain plus fetched registry; toolchain, registry and precompiled third-party crates (cargo-chef style).
- Answer: toolchain plus fetched registry for cargo, toolchain plus `npm ci` for the UI. Precompiling saves 11 to 16 s locally and needs one artifact tree per profile, target and package set. Measured table in ADR-0114.
- By: agent. Record: ADR-0114.

### 2026-11-23: How is a builder tagged, and when does CI rebuild it?
- Why it arose: `Cargo.lock` carries the workspace version, so every release commit touches it, and a plain path filter would rebuild the builder per release.
- Options: path filter only; path filter plus a hash tag with a skip when Harbor has the tag; build on a schedule.
- Answer: path filter plus a `deps-<hash>` tag. The cargo hash covers the Dockerfile, `skeleton.sh` and the registry-sourced lockfile entries only; the UI hash covers the Dockerfile and the three manifest files. The job exits early when Harbor has the tag.
- By: agent. Record: ADR-0114.

### 2026-11-23: Does the UI app build fail when the baked dependencies are stale?
- Why it arose: `npm ci` deletes `node_modules` and fails on lockfile drift, so the app stage cannot repair a stale base.
- Options: run `npm ci` in the app stage; hash check against the base and fail; ignore drift.
- Answer: hash check. The base stores the manifest hashes, the app stage compares and fails with a sha256 error. The cargo builder degrades to a download instead, because cargo fetches crates the registry lacks.
- By: agent. Record: ADR-0114.

### 2026-11-23: Which platform does `mise run verify` use, and where does the image come from?
- Why it arose: the host is arm64, the pinned builder digest is amd64, and nextest fails under qemu.
- Options: pull the pinned digest under qemu; publish a multi-arch builder; build the builder locally for the host architecture.
- Answer: build locally with `docker build` for the host architecture; Dockerfile layers keep repeat runs short. The Dockerfile picks the nextest tarball by architecture.
- By: agent. Record: ADR-0114.

### 2026-11-23: Was the architect agent consulted?
- Why it arose: the standing rule asks for it before structural changes.
- Answer: no. The design repeats the pattern of ADR-0113 (base image, digest pin script, path-filtered workflow) and the handoff fixed the scope. ADR-0114 records the choices and rejected options.
- By: agent. Record: ADR-0114.

### 2026-11-23: Does the digest placeholder block the commit?
- Why it arose: no pin exists until the first push to Harbor, which needs credentials this lane cannot read.
- Answer: commit the consumers with an all-zero digest, as the box base lane did, and list the bootstrap commands in the report. A release build fails until the coordinator pins both builders.
- By: agent. Record: ADR-0114.

### 2026-11-23: Does `fleet box setup` accept a Claude setup token?
- Why it arose: the user keeps tokens in fnox and wants the wizard to skip the interactive sign-in.
- Options: keep deferring; store the token server-side; store it only in the box.
- Answer: only in the box, through a `LoginToken` shell target. The server relays bytes and stores none.
- By: user, 2026-11-23. Record: ADR-0115.

### 2026-11-23: Does the relay carrying the token in memory count as an accepted terms risk?
- Why it arose: the token passes through server memory in transit.
- Answer: yes, recorded under "Inferred, not part of the design:" in ADR-0115, and asked of Anthropic as requirements.md question 5a.
- By: user, 2026-11-23. Record: ADR-0115.

### 2026-11-23: Is `--token-stdin` offered, and how is expiry handled?
- Why it arose: an env variable is the only source in the handoff, and a setup token expires.
- Options: env only; env and stdin; add an expiry sidecar file.
- Answer: env and stdin. No expiry sidecar: the 401 retry of ADR-0112 covers expiry. A token login counts toward `MAX_LOGINS_PER_USER`. A login holding both a token and `.credentials.json` uses the token, and the CLI says so.
- By: user, 2026-11-23. Record: ADR-0115.

### 2026-11-23: Which argument and terminal rules guard the token?
- Why it arose: a secret on argv shows in `ps` and shell history.
- Options: no `--token` flag; a `--token` flag that works; a hidden `--token` that always refuses.
- Answer: hidden `--token` that always refuses with fixed text. `--token-env` and `--token-stdin` need `--login`. `--token-stdin` on a terminal refuses. The `LoginToken` target refuses the `as_admin` override, because the admin path reaches another user's box.
- By: agent. Record: ADR-0115.

### 2026-11-23: Was the architect agent consulted?
- Why it arose: the standing rule asks for it before structural changes.
- Answer: no. The handoff carries the accepted design of the architect; ADR-0115 records it.
- By: agent. Record: ADR-0115.

### 2026-11-23: Does a token replace the stored one when the login is already ready?
- Why it arose: review-bugs found that a Ready login with an expired token could never take a fresh token, because the smoke Job fails on the old one and a Ready login skipped the store.
- Options: store only when not ready (the handoff text); store whenever a token is given; a separate replace flag.
- Answer: store whenever a token is given with `--login`. The user passed the token on purpose, and a flag adds a second way to say the same thing.
- By: agent. Record: ADR-0115.

## 2026-11-23: box job concurrency

### 2026-11-23: Does a hosted box run several Jobs at once?
- Why it arose: the user wanted one Claude login to run parallel Jobs.
- Options: N Jobs per box with a slice and per-job config dirs; one Job per box and more boxes per user.
- Answer: one Job per box. Scale with more boxes per user. The slice, `fleet-jobs-memory.service`, per-job `CLAUDE_CONFIG_DIR`, `CARGO_BUILD_JOBS` and disk admission are cut. `max_jobs` stays, default 1, for self-hosted boxes. ADR-0095 "Many Jobs per login" is replaced for hosted boxes.
- By: user (via the coordinator). Record: ADR-0109.

### 2026-11-23: Does ADR-0109 amend ADR-0108?
- Why it arose: the handoff lists 0108, but 0108 holds no concurrency statement.
- Answer: no. ADR-0109 amends 0020, 0095 and `docs/plan.md`.
- By: agent. Record: ADR-0109.

### 2026-11-23: Poller shape for `max_jobs`
- Why it arose: the serial loop had to allow N slots without changing the default.
- Answer: a `JoinSet` of Job tasks, a claim only while a slot is free, a failed Job sets a hold-off before the next claim. Review fixes: a claim returned after stop ends the loop, and finished Jobs are reaped before the hold-off check.
- By: agent. Record: ADR-0109.

### 2026-11-23: Was the architect agent consulted?
- Why it arose: the standing rule asks for it before structural changes.
- Answer: no. The handoff carries the accepted plan.
- By: agent. Record: ADR-0109.

### 2026-11-23: How do we find where `fleet box setup --login --token-env` spends 1m55s?
- Why it arose: a measured run accounted for about 45 s of 115 s. Box ready took 31 s and the smoke job 12 s. Token store, the wait for the login to show `ready` and the gap before the smoke job were not visible. The box shell is unreachable from outside.
- Options: add logs and measure again; change the waits now.
- Answer: add logs only. `fleet box setup` prints one `timing:` line per step and a total. The server logs ReportLogin, login state changes, LoginToken session open and close (byte counts and duration, never bytes), and job queued, started and finished. fleetd logs the login token store, each login status check with its result and duration, each sweep and the enrol call. No wait changes.
- By: user, 2026-11-23 (task); log placement by agent.

### 2026-11-23: What happens to the `rejected request` WARN every 10 s?
- Why it arose: fleet-server warned every 10 s about an unauthenticated request. The UI `/readyz` probe sends an anonymous `GetSession` on each kubelet readiness period (10 s), and the server answers `Unauthenticated` by design.
- Options: leave the WARN; downgrade the known probe case; add the probe path to the anonymous list.
- Answer: log an `Unauthenticated` `GetSession` that carries no credential at debug and keep the WARN for every other rejection. The anonymous list stays as it is, so the auth boundary does not change.
- By: agent. Source of the second pod IP: unverified, no cluster access in this lane.

### 2026-11-23: What does the per-login cap count, and where does the default come from?
- Why it arose: the handoff names a cap and an "active count" without saying which Job states count or how a login learns it is a token login.
- Options: count `QUEUED` and `RUNNING`; count `RUNNING` only. Store the cap as a not-null column; store null for the default.
- Answer: the cap compares `RUNNING` Jobs, and `ListLogins` returns both `running_jobs` (the cap's count) and the existing `active_jobs`. `max_jobs` is nullable and a SQL function `login_cap` turns null into 3 for `token` and 1 for `oauth`, so a login that flips to `token` follows the new default and a chosen 1 stays a chosen 1.
- By: agent. Record: ADR-0116.

### 2026-11-23: How does a login become a token login?
- Why it arose: ADR-0115 stores the token in the box and the server holds no record of it.
- Options: a `login_auth` field on `ReportLogin` only; mark on opening the `LoginToken` shell only; both.
- Answer: both. fleetd sends `UNSPECIFIED` until the fleetd lane fills the field, so the shell open marks the login now. A login stored before this change is `oauth` until the owner stores a token again.
- By: agent. Record: ADR-0116.

### 2026-11-23: How is the claim serialised, and how does the backoff grow?
- Why it arose: a count check with no lock lets two claimers both pass; the handoff asks for no new column for the doubling.
- Options: lock the candidate login row after the pick; lock the owner's login rows before the claim statement. Doubling stored per login; doubling per Job requeue.
- Answer: lock all of the owner's live login rows `FOR UPDATE` in id order before the claim statement, which costs one User's claims running one at a time. The backoff doubles per requeue of the Job (`5 min` times `2^requeues`), takes a future reset time first, never shortens a stored `limited_until`, and any exhausted observation of any kind counts for a Login Job.
- By: agent. Record: ADR-0116.

### 2026-11-23: Does the credential proxy principle change this lane?
- Why it arose: the standing principle of 2026-11-23 bars new places where the job can read a credential.
- Answer: no credential value is read, stored or emitted here. The ADR-0115 env variable stays as the known exception, stated in ADR-0116.
- By: agent. Record: ADR-0116.

### 2026-11-23: Was the architect agent consulted?
- Why it arose: the standing rule asks for it before structural changes.
- Answer: no. The handoff carries the accepted architect plan.
- By: agent. Record: ADR-0116.

## 2026-11-23: forgejo repos become runnable

**Question:** what makes a non-GitHub repository runnable, given fleetd already delivers a per-host token?
**Options:** (A) any registered row; (B) a live `forgejo_pat` for the owner and host, read at list time; (C) a stored column set at add.
**Answer:** B. A stored column goes stale when the credential is deleted or expires. `github.com` stays runnable because the App mints its token.
**By:** agent. **Record:** ADR-0068 Runnable.

## 2026-11-23: CLI after the credential pool removal

**Question:** what does `fleet job submit` do once `--no-login` and the pool are gone, and what happens to the `fleet:agent:claude-subscription` task?
**Options:** (A) keep `--no-login` as a no-op; (B) delete it; for the task, (A) keep it pointing at a refused kind; (B) delete it with its fnox entry.
**Answer:** B for both. A user with no ready login now gets the fixed refusal from `fleet box setup`, and no stored credential can replace a login. The task and `CLAUDE_SUBSCRIPTION_TOKEN` stored a kind the server no longer accepts.
**By:** agent. **Record:** ADR-0118.

## 2026-11-23: CLI parity tests move to forge kinds

**Question:** how do `parity_credentials.rs` rows that used `anthropic_api_key` and the agent kinds survive?
**Options:** (A) delete every such row; (B) keep each boundary row on `github_pat`.
**Answer:** B. Value-shape, newline, cap, argv and host boundaries are properties of `credential put`, not of the agent kinds. Rows that tested only an agent kind (`put/claude_subscription_token`, the kimi and codex puts, `verify/anthropic_api_key`) and the labeled pool listing tests are deleted.
**By:** agent. **Record:** ADR-0118.

## 2026-11-23: ADR number and module name for the pool removal

**Question:** which ADR number records the removal, and what happens to the `pool` module of fleet-core and fleet-proto that still holds the login backoff bounds?
**Options:** ADR: (A) 0118, the next free number; (B) a number above the reserved 0121. Module: (A) keep `pool`; (B) rename to `limit`.
**Answer:** 0118 and `limit`. 0117 and 0121 are reserved and 0118 is free. The module no longer holds anything about a pool, and ADR-0116 still needs its limit enums.
**By:** agent. **Record:** ADR-0118.

## 2026-11-23: Codex and Kimi jobs after the pool removal

**Question:** what runs a Job whose agent is `codex` or `kimi`, now that the server releases no agent key?
**Options:** (A) keep the runners and read a key from the box; (B) delete the runners and refuse the Job with the fixed no-login text.
**Answer:** B. The runners had no other credential source, and a box-local path for them is a separate design. A Job for either agent is refused by fleetd. A `codex` or `kimi` Job that carries a Claude login used to skip the agent check and now takes the refusal too.
**By:** agent. **Record:** ADR-0118.

## 2026-11-23: Checked-in ui gen stays unregenerated

**Question:** regenerate `ui/src/lib/gen` after the proto change?
**Options:** (A) regenerate; (B) leave it.
**Answer:** B. `npm run gen` on this branch also rewrites `fleet_pb.ts` by about 2,700 lines and adds `ask_pb.ts`, `enrol_pb.ts` and `own_box_pb.ts`, because the checked-in gen was already stale. The coordinator regenerates after the merge so the lane diff stays small.
**By:** agent. **Record:** ADR-0118.

## 2026-11-23: The fleetd end-to-end job test is deleted

**Question:** what happens to `fleetd/tests/it/e2e_jobs.rs`, which ran a loginless Job from the CLI through the real server and fleetd to a pushed branch?
**Options:** (A) keep it on a login; (B) delete it.
**Answer:** B. A loginless Job is now refused at release. A login Job is claimed only by a managed or own box owned by the submitter, and the static box token cannot claim it, so a rebuilt test needs an own-box enrolment. The own-box journey (`own_box.rs`) and `journey_box_setup` cover the claim and run with a login. The CLI, server and fleetd halves each keep their own tests.
**By:** agent. **Record:** ADR-0118.


## 2026-11-23: fan-out fleetd scripts (L2)

**Question:** how do the derive and install scripts parse JSON, frame the credential and read the expiry?
**Options:** (A) `jq` on the box; (B) `python3`; (C) a fleetd-side parser that opens the file. For the frame: argv or `printf`, or a here-document. For the sidecar: override the status expiry, or report both.
**Answer:** A, because the template build already installs `jq` and C breaks the rule that fleetd opens no credential file; `jq` added to the sandbox image. A here-document carries the frame, because systemd expands `%` and `${` in unit command lines and an argument would leak into the process list. Install turns off canonical mode, because a terminal line holds 4095 bytes. The sidecar replaces the status expiry, and an expired one reports `AuthFailed`, as `classify` does for `loginExpiresAt`. The install-ready marker `FLEET-LOGIN-INSTALL-READY` lives in fleetd for now; the server lane moves it to fleet-core if it needs it.
**By:** agent. **Record:** ADR-0121.
### 2026-11-23: How are managed boxes named?
- Why it arose: the name was `sbx-<id>` from the row id, so each failed box used a number and the first healthy box was `sbx-11`.
- Options: keep the id; a short random id; a name the user chooses.
- Answer: default `sbx-` plus the last six hex digits of a UUIDv7 (the random tail), retried on a clash. `fleet box add --name` and `fleet box setup --name` set a name instead. The integer id stays the key.
- By: user (handoff). Record: ADR-0093.

### 2026-11-23: Must a chosen name be unique per user or across users?
- Why it arose: the handoff says unique per user, but the name is also the pod name in the one `fleet-boxes` namespace, and every lookup by name (shell, token, login pin) reads `managed_box.name` alone.
- Options: per-user names with a hidden pod name; names unique across all users.
- Answer: unique across all users, which the existing `managed_box_name_key` already enforces. The refusal text is the same whoever holds the name, so it does not reveal other users' boxes, and a refused name spends the add attempt window.
- By: agent. Record: ADR-0093.

### 2026-11-23: Which prefixes does a chosen name refuse?
- Why it arose: the handoff names `sbx-` and `own-`. `box-<digits>` is the static box class, and a chosen name of that form would collide with a static box token.
- Answer: `box-` is refused too. `BoxName` now has four disjoint classes, and `is_managed` is true for generated, older and chosen names.
- By: agent. Record: ADR-0093.

### 2026-11-23: Does the generated name keep the old digit form?
- Why it arose: existing boxes are `sbx-<digits>`, and a generated name is `sbx-<6 hex>`.
- Answer: the `sbx-` class accepts one to 20 lowercase hex digits, a superset of both. Migration 0072 drops the generated-column expression, so existing names stay, and widens the name checks on `managed_box`, `box_tokens` and `credentials.login_box`.
- By: agent. Record: ADR-0093.


### 2026-11-23: Does a chosen name free up when its box ends?
- Why it arose: `managed_box_name_key` is a full unique constraint, so a `gone`, `failed_start` or `lost` row keeps its name, and the same `--name` after a failed start answers "name taken".
- Answer: the name stays held. Lookups, tokens and logins key on the name alone, and a second row with the same name would make them ambiguous. Reusing a name needs those keys to carry the box id first.
- By: agent. Record: ADR-0093.

### 2026-11-23: What happens to a foreign pod when a create clashes on the pod name?
- Why it arose: a chosen name can equal a pod the server did not create. The failed create then ran `delete_pod` by name.
- Answer: a create that fails with `AlreadyExists` skips the pod delete and only moves the row to `failed_start`.
- By: agent. Record: ADR-0093.
## 2026-11-23: box facts (lane box-facts)

### 2026-11-23: Where does the snapshot live and what is the taken time?
- Why it arose: the handoff allowed one row of JSON or typed columns.
- Options: typed columns; `jsonb`; a history table.
- Answer: one `box_facts` row per owner and box name with `jsonb` facts, replaced on each report. The taken time is the server clock at the report.
- By: agent. Record: ADR-0110.

### 2026-11-23: Which `PATH`, `HOME` and account do the probes use?
- Why it arose: the handoff asks for probes that see what a job sees, and a job's `PATH` depends on its resolved tools.
- Options: fleetd's own environment; the account's tool directories plus the system tail; the exact job `PATH`.
- Answer: `HOME` of the job account (`job_user`, else the login user), `PATH` of its `.cargo/bin`, `.local/bin` and the system tail, run as that account under the systemd launcher. The tool cache is left out; ADR-0110 records the gap under "Inferred, not part of the design:".
- By: agent. Record: ADR-0110.

### 2026-11-23: How does an empty box name resolve, and what does a foreign box return?
- Why it arose: the CLI defaults to the own box, and a user may hold a managed box and own boxes.
- Options: the caller's newest box; the only box with facts, else an error; refuse an empty name.
- Answer: the only box with a snapshot; two or more ask for a name; a box of another user returns the same `NOT_FOUND` as an unknown box, so no box name leaks.
- By: agent. Record: ADR-0110.

### 2026-11-23: How does the box learn its image?
- Why it arose: the pod env carried no image, so the digest fact would be empty.
- Options: leave it empty; add the image to the pod env; fleetd asks the server.
- Answer: `guest_env` in `crates/fleet-server/src/boxes/spec.rs` now always sets `FLEET_BOXES_IMAGE` from the server config. This is the one edit outside the facts files, and its test changed with it. An own box has no such variable and reports an empty image.
- By: agent. Record: `crates/fleet-server/src/boxes/spec.rs`.

### 2026-11-23: What does "login names and their state count" report?
- Why it arose: fleetd learns login state only by running `claude auth status`, which the facts timer must not do.
- Answer: the login directory names that pass `LoginName` and their count (the CLI prints `n: a, b`). Login state stays in `fleet box logins`.
- By: agent. Record: ADR-0110.

### 2026-11-23: Was the architect agent consulted?
- Why it arose: the standing rule asks for it before structural changes.
- Answer: no. The handoff fixed the design and the change copies the login reporter pattern.
- By: agent. Record: ADR-0110.
## 2026-11-23: login fan-out server broker

### Which box ids can be a fan-out source?
- Why it arose: logins can report from a managed box or an Own Box, and the two tables have separate id spaces.
- Answer: managed boxes only, keyed by `managed_box.id`. An Own Box report in interactive mode is refused with a fixed text.
- By: agent. Record: ADR-0121.

### Where does the per-target expiry live?
- Why it arose: the handoff names one `login_fanout` table, but a skipped target needs its own expiry to be retried.
- Answer: a second table `login_fanout_target` keyed by owner, login and box id, cascading from `login_fanout`.
- By: agent. Record: ADR-0121.

### Where does the broker learn the expiry without storing the token?
- Why it arose: the server may hold no token, and the push threshold needs a time.
- Answer: it parses `claudeAiOauth.expiresAt` from the in-memory frame with a typed struct and keeps only that number. A frame without it is a failed derive. Unverified against the fleetd scripts.
- By: agent. Record: ADR-0121.

### How does the flag relate to the box shell?
- Why it arose: the broker rides the shell hub.
- Answer: `FLEET_LOGIN_FANOUT=on` refuses start without `FLEET_BOX_SHELL=on`, like the other gated flags.
- By: agent. Record: ADR-0121.

### How is the scheduler wired without changing `serve_with_boxes`?
- Why it arose: the fleetd journey tests call `serve_with_boxes` and fleetd is not this lane's to edit.
- Answer: new `serve_with_fanout` takes the limits; `serve_with_boxes` calls it with none. The scheduler task aborts when the last service clone drops.
- By: agent. Record: ADR-0121.

### Was the architect agent consulted?
- Why it arose: the standing rule asks for it before structural changes.
- Answer: no. The handoff carries the accepted architect plan.
- By: agent. Record: ADR-0121.

## 2026-11-24: login fan-out claim gate and CLI

### Where does the claim gate live, and does a claim wait for the push?
- Why it arose: the claim is one `UPDATE` and a push takes up to two 30 s sessions.
- Options: wait for the push inside the claim RPC; gate in SQL and push in a background task.
- Answer: the gate is a SQL predicate shared with the gated-Job listing. A box that finds no Job triggers the push in a background task, deduplicated per login and box, and the Job stays queued.
- By: agent. Record: ADR-0121.

### What does "hard refuse" mean when the login box is down?
- Why it arose: the handoff says refuse with a fixed reason, and a failed Job loses the owner's work.
- Options: fail the Job; return an error to the claiming box; leave it `QUEUED` with a fixed reason.
- Answer: leave it `QUEUED` with its own fixed reason. No data is lost and the login box coming back or a push to another box releases it.
- By: agent. Record: ADR-0121.

### How does `fleet status` show the queue reason?
- Why it arose: the `Job` message had no field for it.
- Answer: new `Job.queue_reason` (field 39) backed by `jobs.queue_reason` (migration 0077). The claim clears it.
- By: agent. Record: ADR-0121.

### Which CLI shape sets the login mode?
- Why it arose: no command set a login mode, and the handoff names a `--mode` flag.
- Options: a flag on `fleet box logins`; a subcommand.
- Answer: `fleet box logins set-mode <name> --mode <mode>`, because a flag on the list command would change what a bare list does. Status is `fleet box logins fanout status`.
- By: agent. Record: ADR-0121.

### Which RPCs does the owner need?
- Why it arose: `ReportLogin` takes a box token and only the box can report a mode.
- Answer: `SetLoginMode` and `ListLoginFanout` on `FleetLogins`, both per-user token. `SetLoginMode` checks that the login is the caller's before the flag or the box.
- By: agent. Record: ADR-0121.

### Does the claim gate run on every poll?
- Why it arose: a gate query per poll costs a read.
- Answer: only on a poll that claimed nothing for an owner with the fan-out on. The scheduler keeps tokens above the gate on other polls.
- By: agent. Record: ADR-0121.

### How is the cap enforced under concurrent adds?
- Why it arose: The old unique index cannot count. A plain count check races.
- Options: A deferred constraint trigger, a users-row lock, a per-owner advisory lock in a BEFORE INSERT trigger.
- Answer: The advisory lock trigger `managed_box_cap`: one statement path, no dependency on a second row, concurrent adds queue per owner.
- By: agent. Record: ADR-0119.

### Does a paused box count toward the cap?
- Why it arose: A paused row keeps its name and volume and resumes without a count check.
- Options: Count it, skip it.
- Answer: Count it. It is live in the same sense as the old index.
- By: agent. Record: ADR-0119.

### Rename the `OwnerHasLiveBox` error and `already_has_box` audit outcome?
- Why it arose: They now mean the owner is at the cap.
- Options: Rename across store, manager, audit check constraint and tests, or keep the names and document them.
- Answer: Keep the names, change the texts and docs. A rename edits an audit constraint and a client-visible code with no new behaviour.
- By: agent. Record: ADR-0119.

### How does the cap refusal reach the CLI?
- Why it arose: `ALREADY_EXISTS` carries both a taken name and the cap.
- Options: A new status code, a message compare against a fleet-core constant.
- Answer: The CLI compares the message with `fleet_core::BOX_CAP_TEXT`. The old print-the-existing-box fallback is removed, since several boxes make it ambiguous.
- By: agent. Record: ADR-0119.

### Which code answers an unnamed read with several boxes?
- Why it arose: `FAILED_PRECONDITION` already means boxes are off in the CLI refusal map.
- Options: `FAILED_PRECONDITION`, `INVALID_ARGUMENT`.
- Answer: `INVALID_ARGUMENT` with `BOX_NAME_REQUIRED_PREFIX` and the owner's own names, as `GetBoxFacts` does.
- By: agent. Record: ADR-0119.

### How does `fleet box status` read several boxes?
- Why it arose: `GetMyBox` returns one.
- Options: Loop `GetMyBox`, add `ListMyBoxes`.
- Answer: New read RPC `ListMyBoxes`, added to `READ_RPCS`, the owner_reads table and the ADR-0042 table.
- By: agent. Record: ADR-0119.

### Which flag picks an existing box in `fleet box setup`?
- Why it arose: `--name` already names a box to add.
- Options: Reuse `--name` for both, a new `--box`.
- Answer: New `--box`, existing boxes only. A typo never adds a box. `fleet exec` gets the same `--box` as a picker filter.
- By: agent. Record: ADR-0119.

### Is the box facts RPC changed?
- Why it arose: It already takes a name and refuses an empty name over several boxes.
- Options: Extend its refusal text with the names, leave it.
- Answer: Leave it. It is correct and its text is pinned by tests.
- By: agent. Record: ADR-0119.

### Were the second box's volumes in scope?
- Why it arose: `home-<owner id>` and `scratch-<owner id>` are `ReadWriteOncePod`, so a second pod of one owner cannot mount them.
- Options: Add per-box volume names now, leave it to the pod and volume lane.
- Answer: Left to the pod and volume lane per the handoff. ADR-0119 records it. Until then a second box fails to start.
- By: agent. Record: ADR-0119.

### Was the architect agent consulted?
- Why it arose: The standing rule asks for it before structural changes.
- Options: Spawn it, use the handoff's architect pass.
- Answer: Not spawned. The handoff carries the architect pass.
- By: agent. Record: ADR-0119.

## 2026-11-24: rust toolchain slice 1

### How does the agent find `cargo` when mise symlinks the install?
- Why it arose: `installs/rust/<version>` is a symlink to the rustup proxy dir, and the tool cache refuses symlinked entries.
- Options: Relax the cache symlink rule, resolve `rust` to the real toolchain dir, give the agent rustup proxies and `RUSTUP_HOME`.
- Answer: `ToolCache::lookup` resolves `rust` to `rustup/toolchains/<version>-<triple>` with the same owner and mode checks. The agent `PATH` names its `bin`. Deviation from the handoff's plain `<name>/<version>/bin`.
- By: agent. Record: ADR-0124.

### Where do `CARGO_HOME` and `CARGO_TARGET_DIR` live in slice 1?
- Why it arose: The handoff says per job, no persistence.
- Options: Under the job home on scratch, under the repo checkout.
- Answer: `<home>/cargo-home` and `<home>/cargo-target`. Home sits under `jobs_dir`, which is scratch.
- By: agent. Record: ADR-0124.

### Which Bash timeouts for a cold build?
- Why it arose: Claude Code defaults are 2 and 10 minutes.
- Options: Leave, raise through `BASH_DEFAULT_TIMEOUT_MS` and `BASH_MAX_TIMEOUT_MS`.
- Answer: 30 and 60 minutes, set only for jobs with `rust`. Names from the Claude Code env reference. Cold build time is unmeasured.
- By: agent. Record: ADR-0124.

### Scratch quota and admission policy at 15 GiB
- Why it arose: The cap in `config.rs` is useless while the claim policy refuses above 8Gi.
- Options: Change only the server constant, change the draft cluster objects too.
- Answer: Claim policy 15Gi, ResourceQuota 11 x 15 = 165Gi, ADR-0091, 0108, 0111 wording and the golden pod test follow. Homelab applies the cluster objects. `spec.rs` and `box_pod_spec.rs` quote the default, so two literals changed outside `config.rs`.
- By: agent. Record: ADR-0124.

### Registry install shape for `rust` and `cargo-nextest`
- Why it arose: The handoff left cargo-binstall versus release binary open.
- Options: cargo-binstall, mise core `rust` plus the aqua release-binary `cargo-nextest`.
- Answer: mise core `rust` with `profile = "minimal"` and the registry short name `cargo-nextest` (aqua, GitHub release asset on every OS and arch).
- By: agent. Record: ADR-0124.

### Was the architect agent consulted?
- Why it arose: The standing rule asks for it before structural changes.
- Answer: Not spawned. The handoff carries the architect plan.
- By: agent. Record: ADR-0124.
### Where does a 401 act, mid-stream or at run end?
- Why it arose: The handoff names run end; the CLI process has already exited on a `result` 401.
- Options: Kill on sight, act after exit.
- Answer: Act after exit, and only on a failed exit with an `Unauthorized` line.
- By: agent. Record: ADR-0123.

### What keeps the lease alive during the refresh?
- Why it arose: The drive loop is over while the refresher runs.
- Options: New heartbeat loop, `keep_alive`.
- Answer: `keep_alive`, raced with shutdown as the setup steps are.
- By: agent. Record: ADR-0123.

### How are caps carried across the resume?
- Why it arose: Whether a resumed run counts cumulatively is unverified.
- Options: Pass the original caps, subtract the spend.
- Answer: Subtract, with `RESUME_COUNTERS_CUMULATIVE` as the one-line switch.
- By: agent. Record: ADR-0123.

### Where does the "later than before" expiry baseline live?
- Why it arose: `claude auth status` is the refresh action, so no earlier status exists.
- Options: Extra status call before, per-process map of accepted expiries.
- Answer: Per-process map in `StatusRefresh`. The first refresh after a restart checks the 10 minute floor only.
- By: agent. Record: ADR-0123.

### How does a dead login reach `auth_failed`?
- Why it arose: Slice 1 is fleetd only.
- Options: New RPC, the existing limit observation on the terminal report.
- Answer: The 401 line already yields an `auth_failed` observation that rides on the terminal report. A refreshed login drops it.
- By: agent. Record: ADR-0123.

### Was the architect agent consulted?
- Why it arose: The standing rule asks for it before structural changes.
- Options: Spawn it, use the handoff's architect plan.
- Answer: Not spawned. The handoff carries the plan.
- By: agent. Record: ADR-0123.
## 2026-11-24: verify fixes for the box set and queue reason

### What does a paused box mean for the old one-box test?
- Why it arose: `a_paused_box_holds_no_slot_but_blocks_a_second_box_for_its_owner` expected `OwnerHasLiveBox` on a second box, and the cap is now three.
- Options: Delete the assertion, move it to a cap test.
- Answer: ADR-0119 says a paused row counts toward the cap. The slot test drops the assertion. A new test `a_paused_box_counts_toward_the_cap` fills the set with a paused box and two more, then expects a refusal on the fourth.
- By: agent. Record: ADR-0119.

### How does the RPC refusal test reach the cap under a slot limit?
- Why it arose: `refusals_are_fixed_text_that_never_echo_the_request` ran with two slots, so three boxes for one owner hit the slot limit first.
- Options: Raise the slot limit, lower the cap in the test.
- Answer: Slot limit 4. Alice adds three boxes and the fourth answers `ALREADY_EXISTS`, then bob takes the last slot and carol gets `RESOURCE_EXHAUSTED`. The message check also asserts the owner id is absent.
- By: agent. Record: ADR-0119.

### Which RPCs were unclassified?
- Why it arose: The handoff named `ListMyBoxes`, which `CLASSIFIED` already held.
- Options: Classify only the named RPC, compare the proto against the list.
- Answer: The proto diff showed `SetLoginMode` and `ListLoginFanout` (ADR-0121) missing from `CLASSIFIED` and the ADR-0042 table. Both are per-user client RPCs, so both are `scoped`. `READ_RPCS` and the write list already held them.
- By: agent. Record: ADR-0042, ADR-0121.

### How does the previous-release schema get `queue_reason`?
- Why it arose: The store selects `queue_reason` on every job read, and the test migrates a partial schema.
- Options: Edit migration 0076, add 0076 to the partial list like 0031, 0042, 0051 and 0065.
- Answer: Add 0076 to the partial list as `QUEUE_REASON_VERSION`. The column is nullable and plain, so the test still shows the snapshot columns arrive empty.
- By: agent. Record: none.

### Which name stands in for an unknown tool?
- Why it arose: `rust` joined the closed registry (ADR-0124), so the proto test no longer saw `UnknownTool`.
- Options: Another registry-adjacent name such as `node`, a name that cannot join the registry.
- Answer: `cobol`. The grep over `crates/`, `docs/` and `deploy/` found no other test, fixture or doc that uses `rust` or `cargo-nextest` as a refused tool.
- By: agent. Record: ADR-0124.
### Which id names a box's volumes?
- Why it arose: The admission policy allows only `^(home|scratch)-[0-9]+$`, and ADR-0119 left the volume names per owner, which a second pod cannot mount.
- Options: The `managed_box.id` row id, an owner id plus slot number (needs a policy change), keep the owner id and share the claims.
- Answer: The numeric box row id. It passes the policy unchanged and is unique for the box's life. The scratch label `fleet.simonmalm.com/owner` now carries the box id, so the policy's name-equals-label rule still holds.
- By: agent. Record: ADR-0126.

### Replace `owner_volume` or add a column?
- Why it arose: The expiry clocks must be per box. The table is keyed by owner.
- Options: A new table keyed by box id (drop the old one), a `box_id` column with the owner key kept.
- Answer: Migration `0078` drops `owner_volume` and creates `box_volume`. The old rows are throwaway clocks on a closed pre-alpha. Module and types renamed to `box_volume`, `BoxVolumes`.
- By: agent. Record: ADR-0126.

### What does home expiry mark `auth_failed`?
- Why it arose: `expire_home_effects` marked every managed-home Claude login of the owner. With three boxes one expiry would fail logins that live on the other homes.
- Options: Keep the owner-wide update, scope it to logins whose `login_box` is the expired box.
- Answer: Scope it to the expired box. It joins `managed_box` on id, so the SQL has no client input.
- By: agent. Record: ADR-0126.

### Fix the stale one-box test in the lifecycle manager suite?
- Why it arose: `a_paused_box_holds_no_slot_but_blocks_a_second_box_for_its_owner` expected `OwnerHasLiveBox` for a second box with one paused. The cap is three since 0077, so it could never pass.
- Options: Delete the test, rewrite it to the cap-three rule.
- Answer: Rewritten: a second box of that owner is created, deleted, then the other user takes the one slot.
- By: agent. Record: ADR-0126.

### Was the architect agent consulted?
- Why it arose: The standing rule asks for it before structural changes.
- Options: Spawn it, use the handoff's design as the plan.
- Answer: Not spawned. The handoff and ADR-0119 carry the design.
- By: agent. Record: ADR-0126.


### Where does the job id case change live?
- Why it arose: The server compares job ids as case-sensitive Postgres text and stores them uppercase.
- Options: Change the server to compare case-insensitively, normalise in the CLI.
- Answer: CLI only. A clap value parser (`job_id::parse`) uppercases ULID-shaped input before any RPC. `Scrub::job_id` lowercases on display. Text that is not ULID shaped passes through. Stored ids and the wire format are unchanged.
- By: agent. Record: none.

### Where does the sign-in link live?
- Why it arose: The relay forwards bytes, and the PTY output reaches the terminal through `Display`.
- Options: Scan in the relay loop, scan in `Display` after the output filter, scan in the setup command.
- Answer: `Display`, on the filtered bytes, enabled by `Settings.claude_link` (set only for the box home shell) and only on a TTY. The scanner joins rows made only of URL text and fires once.
- By: agent. Record: none.

### What does the post-sign-in chmod touch?
- Why it arose: A recursive chmod hits job-user files and prints dozens of errors.
- Options: Redirect stderr, `find -maxdepth 1 -user $(id -u)`.
- Answer: `find "$d" -maxdepth 1 -user "$(id -u)" -exec chmod g+rwX {} +`. It covers the directory and its top-level entries the box user owns, so `.credentials.json` stays group-readable. ADR-0087 and ADR-0095 text updated.
- By: agent. Record: ADR-0095.

### Fix the journey test or the CLI for the lowercase job id?
- Why it arose: `fleet submit` prints the job id in lowercase since eca3e1b9, but the job directory and the held job's gate file use the stored uppercase id, so the journey waited on `live-<lowercase>` for 120 s.
- Options: Uppercase the id in the test where it names a filesystem path, or print the stored case from the CLI.
- Answer: The test. Lowercase display is the intended CLI contract; only the filesystem names keep the stored case. No other test or doc names a job path from CLI output.
- By: agent. Record: none.

### Which rows does a login sync delete?
- Why it arose: with two live boxes, each box's sweep deleted the other's `ready` and `auth_failed` rows, because the sync clause treated all Managed Boxes of a user as one binding.
- Options: Keep the shared binding, match `login_box` to the syncing box only.
- Answer: Match the syncing box only. `ReportLogin` keeps its rebind rule, since one row per label cannot hold two boxes. ADR-0112 text updated.
- By: agent. Record: ADR-0112.

### How does `fleet box setup` and `fleet exec` refuse several boxes?
- Why it arose: the shell open path mapped every `INVALID_ARGUMENT` to the generic "request failed", hiding the server's list of box names.
- Options: Pass the server text, rebuild fixed text with the names.
- Answer: Rebuild `you have several boxes, pass --box <name>: <names>` from the server names, sanitised. Any other `INVALID_ARGUMENT` stays fixed text. `fleet box status` already lists every box in the source tree, so it needed no change.
- By: agent. Record: none.

### Which quota number do the docs and the draft quota carry?
- Why it arose: ADR-0124 and the draft `resourcequota.yaml` held 165Gi (11 x 15), while homelab applied 190Gi.
- Options: Keep 165Gi in the draft and note the gap, set the draft to the deployed 190Gi.
- Answer: The draft and the docs say 190Gi. ADR-0124 keeps its 165Gi decision and gains a dated update note. ADR-0091, 0108 and 0111 give 165 GB for the 11 claims and 190Gi for the quota. The reason for the 25Gi headroom is unknown here.
- By: agent. Record: ADR-0124.

### Where does the fleet-boxes.md storage claim live?
- Why it arose: the handoff cites `docs/fleet-boxes.md:24`, which fleet does not have.
- Options: Create the file, repoint to ADR-0111.
- Answer: No fleet file or pointer names it, so it lives only in the homelab repo. The budget in fleet is ADR-0111 and ADR-0091. Nothing to repoint.
- By: agent. Record: none.

## 2026-11-25: asks phone readiness

### Which gap does this lane fix?
- Why it arose: the handoff allows one fix under about 100 changed lines.
- Options: the gRPC ask source (over 100 lines, needs generated stubs), `fleet asks` and `fleet answer` (about 100 to 150 lines), the viewport and iOS meta tags in `ui/src/app.html`.
- Answer: the viewport and iOS meta tags. They block the phone layout, change 3 lines and take a file test.
- By: agent. Record: none.

### Which status bar style does the installed app use?
- Why it arose: `black-translucent` draws the page under the status bar, and only the review stack pads for the top inset.
- Options: `black-translucent`, `default`.
- Answer: `default`, so every page keeps its current top spacing.
- By: agent. Record: none.

### Do the gesture mismatches with ADR-0104 get fixed?
- Why it arose: up opens details, left rejects or rerolls, down defers, while the ADR says up steers and left skips.
- Options: change the code, change the ADR, leave both.
- Answer: leave both and report it as a product decision. It needs a device test and a designer spec.
- By: agent. Record: none.

### Where does the readiness note live?
- Why it arose: the handoff names `docs/asks-phone-readiness.md`, outside the ADR set.
- Options: a new doc, an ADR update.
- Answer: the new doc, and a corrected status line on ADR-0104 and its README row, which said nothing was built.
- By: agent. Record: ADR-0104.
## 2026-11-25: rust probe prep

### How does the CLI attach a Profile to one job?
- Why it arose: `fleet submit` sent an empty `profile` field, so no single job could run under a Profile.
- Options: Add `--profile <name>` to submit, use a batch, leave it.
- Answer: `--profile <name>` on `fleet submit`, empty without the flag.
- By: agent. Record: none.

### How does the CLI save a Profile that sets `tools`?
- Why it arose: `profile create` sent only JSON, and tools are accepted only from TOML.
- Options: Detect TOML by file extension, add a `--toml` flag.
- Answer: `--toml`. An explicit flag keeps the input format visible and the stored hash the same as for equal JSON.
- By: agent. Record: none.

### Does the box egress preset follow `check_tool_hosts`?
- Why it arose: the preset lacked `release-assets.githubusercontent.com` and `mise-versions.jdx.dev`, which `check_tool_hosts` requires for `cargo-nextest`.
- Options: Add the two hosts and a test, loosen the check.
- Answer: Add the hosts and pin the preset against the rust tools in a test. The ceiling stays exact.
- By: agent. Record: ADR-0124.

### Where does the nextest entry go on the agent `PATH`?
- Why it arose: mise installs the nextest binary at `installs/cargo-nextest/<version>/` with no `bin`, and `build_agent_path` required `bin`.
- Options: Put the entry directory on the `PATH`, ask mise to create `bin`.
- Answer: The entry directory, for `cargo-nextest` only. Corrects the slice 1 assumption about the `bin` layout.
- By: agent. Record: ADR-0124.

### Do Profiles for rust list `Bash(cargo *)` allows?
- Why it arose: ADR-0124 said the Profile needs those allows, but any `allow` rule replaces the default and drops bare `Bash`.
- Options: Keep the ADR text, rewrite it, add the allows in code.
- Answer: Rewrite the ADR bullet. The runbook Profile sets no `allow`.
- By: agent. Record: ADR-0124.

### Is `jobs_dir` on scratch?
- Why it arose: the slice 1 entry on `CARGO_HOME` says home sits under `jobs_dir`, which is scratch. The scratch claim mounts only at `/var/lib/docker`.
- Options: Fix it in this lane, record it as a defect and a slice 2 lane.
- Answer: Record it. The change touches the image, the pod spec and tmpfiles, and a live check decides the mount layout. ADR-0124 now says the job and tool trees are on the root filesystem. This entry corrects the slice 1 answer.
- By: agent. Record: ADR-0124.

### Where does the slice 2 lane list live?
- Why it arose: the handoff asks for a draft list of lanes.
- Options: ADR section, the report only.
- Answer: An ADR-0124 section labelled Inferred, plus the report.
- By: agent. Record: ADR-0124.

### How does the box image take an arm64 build?
- Why it arose: the simulation host is arm64 and the image is amd64-only in three files.
- Options: `ARG TARGETARCH` with an amd64 default, a separate arm64 Dockerfile.
- Answer: `ARG TARGETARCH=amd64` in `Dockerfile` and `Dockerfile.fleetd`, `BOX_ARCH` in `build-image.sh`. An arm64 build gets a `-arm64` tag and refuses `--push`, so no arm64 image reaches the release path. The amd64 URLs, checksums and targets are unchanged.
- By: agent. Record: ADR-0127.

### What checksum pins the arm64 Docker tarball?
- Why it arose: the arm64 build needs the aarch64 Docker static tarball, and `download.docker.com` returned 403 from the lane host.
- Options: invent a value, skip the check on arm64, leave it unset and fail the build.
- Answer: `DOCKER_SHA256_ARM64` defaults to empty and the arm64 build fails with "no docker sha256 for arm64" until it is set. The value must come from the vendor download, not from this lane.
- By: agent. Record: ADR-0127.

### Where does the box simulation interface live in step 0?
- Why it arose: lanes C, D and E code against the rig before it exists.
- Options: traits in `fleet-sim/src/lib.rs`, structs with `todo!()` bodies.
- Answer: traits and plain data types with no bodies, because the workspace denies `todo`. Lane C supplies the implementation.
- By: agent. Record: ADR-0127.

### Does the builder image or the script carry `jq`?
- Why it arose: three fleetd shell tests failed in `mise run verify` because the derive and install scripts call `jq` and the builder image has none.
- Options: Install `jq` in `deploy/builder/Dockerfile`, drop `jq` from the scripts.
- Answer: Install it in the builder image. ADR-0121 makes `jq` a box dependency and the sandbox base image already installs it, so only the builder differed.
- By: agent. Record: ADR-0121.

### How does the host build handle Linux-only items?
- Why it arose: host clippy on macOS failed on `bus_missing` dead code and `OpenptFlags::CLOEXEC`.
- Options: cfg-gate the items, add `allow`s, drop the host build.
- Answer: `#[cfg(target_os = "linux")]` on `bus_missing` and its test, and a Linux-only `CLOEXEC` flag in `open_pty`. Linux behaviour is unchanged.
- By: agent. Record: none.

### How does fake-claude get its test seams?
- Why it arose: the handoff bans environment variables as test seams, and the contract test must drive the MCP peer in process.
- Options: a hidden CLI flag for the scenario dir, a lib crate with an injected `Config`.
- Answer: `fake-claude` is a lib plus a thin `main`. `run(&Config, args, stdin, stdout, stderr)` takes the scenario dir, hook program, config dir, cwd, login lifetime, poll and wait limits and an `McpSpawn` as fields. The shipped binary builds `Config::from_env()` from `CLAUDE_CONFIG_DIR`, `HOME` and `CLAUDE_CODE_OAUTH_TOKEN`, which claude reads itself.
- By: agent. Record: ADR-0127.

### What do `@gate` and the 401 and auth-status directives mean?
- Why it arose: plan section 3 names the directives and gives no semantics.
- Options: stateless directives, state files in `CLAUDE_CONFIG_DIR`.
- Answer: `@wait-file <path>` waits for a path under the cwd. `@gate <name>` writes `<name>.reached` in the cwd and waits for `<name>.open`, so a test can sync both ways. `@auth-status exit=N` writes a sentinel that `auth status` honours until the next `auth login`. `@result-401` emits the retry hint and a 401 result, ends the run, and fires again until a login bumps a login counter, so a resumed run after re-login passes. A resume without a marker replays the scenario recorded for the session id.
- By: agent. Record: ADR-0127.

### Does fake-claude take a JSON dependency?
- Why it arose: the plan says std-only, and the fake must read and patch stream-json lines and speak JSON-RPC.
- Options: serde_json, a small in-crate parser and printer.
- Answer: a 250-line `json.rs` that keeps key order and number text. serde_json stays a dev-dependency of the contract test only.
- By: agent. Record: ADR-0127.
### Bake the Rust toolchain or fix the mise route?
- Why it arose: the box has no cargo, and the mise route needs a `[mise]` table, a cache uid and a lockfile fix first.
- Options: bake into the image, fix mise.
- Answer: Bake it (coordinator decision, user may overrule). Mise route deferred. Cost: a toolchain bump rebuilds the image.
- By: agent. Record: ADR-0124.

### What triggers the Rust env for a job with no tools?
- Why it arose: `rust_env` ran only for a Profile with `rust`, behind the tool preflight.
- Options: existence check of `/opt/rust/toolchain` at startup, a config key, a rust-only Profile.
- Answer: `RunConfig::baked_rust`, set at startup from the directory. No new config key, no Profile needed, preflight untouched.
- By: agent. Record: ADR-0124.

### Does an empty `egress_allow` mean open?
- Why it arose: the plan thought the managed config had none.
- Options: add hosts, leave.
- Answer: Empty is deny-all except the model API host. The build already appends `deploy/box/config.toml`, which lists the crates hosts, so no change. The git host needs no entry: fleetd clones and pushes.
- By: agent. Record: ADR-0124.

## 2026-11-26: box and agent resource limits

### What size is a box, and what caps it?
- Why it arose: a cold `cargo clippy --workspace` of fleet does not fit the 1 cpu, 2Gi pod and the 2300M agent unit. The node has 24 cpu and about 49 GB allocatable, and a box costs its pod size plus 1 vCPU, 2 GB of Kata guest base and VMM overhead.
- Options: raise the constant to 4 cpu and 8Gi, make it server config with the cap equal to the default, make it server config with a higher cap.
- Answer: server config `FLEET_BOXES_CPU` and `FLEET_BOXES_MEMORY`, default 4 and 8Gi, cap 4 and 8Gi, refused with a fixed message above the cap. Four boxes at 5.25 cpu and 10.25Gi fill the node, so the `fleet-boxes` quota gains `requests.cpu: "21"` and `requests.memory: 41Gi` and the admission policy admits up to the cap with limits equal to requests. A larger cap needs a bigger node.
- By: agent. Record: ADR-0088.

### How are the agent unit limits scaled?
- Why it arose: the unit has `MemoryMax=2300M` (56% of the old 4 GB guest) and `RuntimeMaxSec=2h`, tied to a constant in `fleetd` config.
- Options: scale memory to 60% of the new 10 GB guest and double the runtime, or leave the runtime.
- Answer: `MemoryMax=6G` and `RuntimeMaxSec=4h`. `UNIT_RUNTIME_MAX_SECS` moves to 4h, so the largest `agent_timeout_secs` is 14100. The existing fleetd test reads the unit file and ties both numbers.
- By: agent. Record: ADR-0031.

## 2026-11-26: fleet ask CLI

### How do the stub `fleet asks` and `fleet answer` become real?
- Why it arose: ADR-0101 and the phone readiness review (gap 3) found no way to list or answer a real Ask from a terminal.
- Options: keep two top-level commands, or one `fleet ask` group with `list`, `show` and `answer`.
- Answer: one `fleet ask` group. The old commands and the dead `ask::own_box` stub are deleted. No alias, since both only refused.
- By: agent. Record: ADR-0101.

### What does `ask answer` validate, and against which version?
- Why it arose: the server validates again, but a local check gives a fixed, clear refusal and sends nothing for a bad key.
- Options: send and map the server refusal, or validate first with `Outcome::from_json` against the spec of the version answered.
- Answer: validate first, against the spec of `--version` (default newest from `GetAsk`). A version the Ask does not hold prints "answer is stale, reload" without a send. A server `FAILED_PRECONDITION` with the stale text prints the same line. `expired` has no flag and no path to the wire.
- By: agent. Record: ADR-0101.

### What do the refusals print?
- Why it arose: job text must not reach error output.
- Options: pass server messages through `Scrub`, or fixed strings by status code.
- Answer: fixed strings by status code, as `fleet box own`. The shared client token surfaces as "a per-user API token is required for asks".
- By: agent. Record: ADR-0101.

### Which asks does `ask list` show by default?
- Why it arose: the task names `--state open` and no default.
- Options: all states, or open only.
- Answer: open only without `--state`. `--state` repeats and takes any state name. The list pages with `page_token` until the server returns none, at most 50 pages of 100.
- By: agent. Record: ADR-0101.
## 2026-11-26: UI ask source

### Which asks does the gRPC source list, and how?
- Why it arose: `ListAsks` returns summaries with a title only, but the UI `Ask` needs a spec, so each ask costs a `GetAsk`.
- Options: map summaries and fetch the spec on open, fetch every ask, change the proto.
- Answer: one `ListAsks` page of at most 50, then a `GetAsk` for each, sorted newest first. The proto stays as is. A user with more than 50 asks sees the newest 50 until the server returns them in a documented order.
- By: agent. Record: `docs/asks-phone-readiness.md`.

### How do children and `superseded` map?
- Why it arose: `GetAskReply.children` holds summaries without a decision key, and `GetAsk` refuses a child id. The server returns only the newest version.
- Options: match children by title, by order, add a key to the proto.
- Answer: pair children with the newest version's open decisions by order, the order the server creates them. A child has no outcome and an empty history. `superseded` is not emitted, because no response carries the fact. Inferred, not part of the design: a later server change may add a child key and a version state.
- By: agent. Record: `docs/asks-phone-readiness.md`.

### What do the job name and box show?
- Why it arose: `AskSummary` carries a job id only.
- Options: show the id, call `GetJob` for each distinct job, extend the proto.
- Answer: the job id as the name, and the box from `GetJob`, empty when that call fails. The UI has no job name on the wire.
- By: agent. Record: `docs/asks-phone-readiness.md`.

### A write without a CSRF token
- Why it arose: `answer` is a mutation and `rpc.write` needs the token.
- Answer: the source refuses with PermissionDenied before any call leaves, so a route that forgot the token fails closed.
- By: agent. Record: ADR-0104.
## 2026-11-26: fleetd ask shell commands

### How does an agent with no MCP reach the ask service?
- Why it arose: the tools exist only as an MCP server, and a box agent that cannot load one has no path to the owner.
- Options: a new socket service, a new CLI over the same `AskTransport`, or a hook.
- Answer: `fleetd ask submit` and `fleetd ask wait` over the existing Job socket transport. No new auth or egress path. The spec is validated with `fleet_core::ask` before any send, and the request is built by the same function the MCP tools use.
- By: agent. Record: ADR-0102.

### Which exit codes does `ask wait` use?
- Why it arose: the task fixes 0, 75 and "nonzero" for expired and cancelled.
- Options: one nonzero code, or one per end state.
- Answer: 3 for expired, 4 for cancelled, 1 for a refusal or transport failure. The reply JSON still goes to stdout for 3 and 4, so an expired decision shows its default option.
- By: agent. Record: `docs/asks-phone-readiness.md`.

### Does `install.sh` force `ask_enabled = true` into an existing config?
- Why it arose: the same config merge serves `--claude-only` installs and operator-edited files.
- Options: always set it, or set it only in a new config.
- Answer: a new config only. An operator value stays. The sandbox image sets it, and a running box takes it with a new image pin.
- By: agent. Record: `deploy/README.md`.

## 2026-11-26: box guest log shipping (lane boxlogs-server)

### Where does the guest journal go?
- Why it arose: `kubectl logs` is empty and `kubectl exec` fails under Kata, and a job failed with no surviving explanation.
- Options: fleetd ships a redacted tail to the server, a forwarder to Alloy or Loki, the boot log only, console to pod stdout.
- Answer: fleetd ships to the server over the box token channel (architect decision 2026-11-26). The alternatives are in the ADR.
- By: agent. Record: ADR-0128.

### Does the Job account join `fleet-log`?
- Why it arose: the boot log group needs members.
- Options: box user only, box user and the Job account, box user and `fleetd`.
- Answer: box user only. The job unit has no use for the boot log and a compromised Job gains nothing from it. `fleetd` reads the journal by its own route in the shipper lane.
- By: agent. Record: ADR-0128, `deploy/sysusers.d/fleet.conf`.

### Which time does a line carry?
- Why it arose: a journal line has a box clock time.
- Options: the box time, the server receive time.
- Answer: the server receive time. A box with a wrong clock would misorder and misfilter lines, and `ReportBoxFacts` already uses the server time. `--since` counts relative to the server clock.
- By: agent. Record: ADR-0128.

### What does a bad failure tail do?
- Why it arose: the tail rides on `ReportJob`, and refusing the request would lose the failure report.
- Options: refuse the report, drop the tail and keep the report.
- Answer: drop the tail with a fixed warning. Display data does not block a state change.
- By: agent. Record: ADR-0128.

### How do plain reads and job reads relate?
- Why it arose: a job tail and the shipped stream both land in `box_log`.
- Options: show both together, keep them apart.
- Answer: apart. A read without `--job` returns unattached lines only. A read with `--job` returns only the tail attached to that job. Job tails are exempt from the age and size sweep and leave with the job row.
- By: agent. Record: ADR-0128.

### Unit and level sets
- Why it arose: the handoff asks for a unit enum without naming members.
- Answer: units `FLEETD`, `JOB`, `ENROL`, `DOCKERD`, `BOOT` cover the units of the sandbox image that matter for diagnosis; levels `ERROR`, `WARN`, `INFO`, `DEBUG`. Adding a member is a proto change.
- By: agent. Record: ADR-0128.

### Limits
- Why it arose: the handoff asks for one shared size constant.
- Answer: `MAX_BOX_LOG_REPORT_BYTES` of 64 KiB, 500 lines, 2048 bytes per line, 100 lines per job tail, in `fleet_core::box_log`. Values are a first guess, with no measurement behind them.
- By: agent. Record: ADR-0128.

### Where does the prune run?
- Why it arose: the retention `Policy` is about job telemetry ages.
- Options: extend `Policy` and `RetentionStats`, call a separate prune from the retention loop.
- Answer: a separate call in `run_retention`, so the telemetry policy and its tests stay unchanged. A write also trims its box to the byte budget.
- By: agent. Record: ADR-0128.


## 2026-11-26: box guest log shipping (lane boxlogs-fleetd)

### How does fleetd read the journal?
- Why it arose: other units' lines need journal read access, and a job must not control what fleetd runs.
- Options: `journalctl -f -o json` with one fixed argv, a per-job `journalctl -u <id>`, linking libsystemd.
- Answer: one long-lived `journalctl` with a fixed argv and one `-u` pattern per unit. The job tail comes from a per-job buffer the reader fills, so no job id reaches an argv. No new dependency.
- By: agent. Record: ADR-0128, `crates/fleetd/src/box_log/journal.rs`.

### How does fleetd get journal read access?
- Why it arose: the `fleetd` user cannot read units it does not own.
- Options: `SupplementaryGroups=systemd-journal` on both fleetd units, `sysusers.d` membership, a root helper.
- Answer: `SupplementaryGroups=systemd-journal` in `fleetd.service` and `fleetd-systemd.service`. The group reads the whole journal, a wider read than the mapped units; fleetd redacts before anything leaves the box. A helper would add a privileged process for no gain.
- By: agent. Record: `deploy/fleetd-systemd.service`, `deploy/README.md`.

### What does a failure before the job unit starts attach?
- Why it arose: "workspace could not be prepared" fails inside fleetd, so no job unit has lines.
- Options: nothing, the last `fleetd.service` lines, a line fleetd writes about the job.
- Answer: the last 100 `fleetd.service` lines. They hold the existing warning with the clone detail. fleetd writes no new line, so no prompt text can enter.
- By: agent. Record: ADR-0128.

### Is the journal cursor persisted?
- Why it arose: a fleetd restart would otherwise re-read old lines.
- Options: a cursor file in the state dir, an in-memory cursor.
- Answer: in memory. A restart of `journalctl` resumes after the last cursor, a restart of fleetd re-reads 200 lines. A file adds a write path and a failure mode for a duplicate-lines problem that display data tolerates. Listed as not built in the ADR.
- By: agent. Record: ADR-0128.

### Which boxes ship?
- Why it arose: `ReportBoxLog` needs a per-Box token tied to a box the server knows.
- Options: managed and own boxes only, every box with a token.
- Answer: managed and own boxes, the set that reports facts. A static box with `FLEET_TOKEN` ships nothing.
- By: agent. Record: ADR-0128.

### Why is the redactor loaded before enrolment?
- Why it arose: the reader starts before enrolment and must redact before it buffers.
- Options: redact at send time, load the redactor first.
- Answer: load it first. A missing required secrets file now fails before enrolment instead of after. A line then never sits unredacted in memory.
- By: agent. Record: `crates/fleetd/src/runtime.rs`.

### The server `READ_RPCS` length
- Why it arose: main did not compile after the merge of the box log and web push lanes: `READ_RPCS` listed 57 paths and declared 56.
- Options: fix it here, leave it for the coordinator.
- Answer: changed the length to 57 so this lane builds. No path changed.
- By: agent. Record: `crates/fleet-server/src/auth/session.rs`.

## 2026-11-26: Web Push sender

### Where does the VAPID private key come from?
- Why it arose: the handoff says to load it like other server secrets, and the credential master key is a file while the tokens are environment variables.
- Options: a key file path, an environment variable holding the PEM.
- Answer: `FLEET_VAPID_PRIVATE_KEY` holds a PKCS#8 PEM, with `FLEET_VAPID_SUBJECT` beside it. Both or neither, and a set pair needs `FLEET_MASTER_KEY_FILE`. A Secret `fleet-vapid` feeds both as optional env, so no file mount is needed. Replaced on 2026-11-26 by the entry below for the source of the key and the subject.
- By: agent. Record: ADR-0129.

### Which push hosts may a subscription name?
- Why it arose: the endpoint is client input and the server posts to it.
- Options: any https host that resolves to a public address, or a vendor allowlist.
- Answer: an allowlist of `fcm.googleapis.com`, `updates.push.services.mozilla.com` and subdomains of `push.apple.com` and `notify.windows.com`, plus the no-private-address check after resolution. A new vendor needs a code change.
- By: agent. Record: ADR-0129.

### How often and how hard does the sender push?
- Why it arose: the handoff asks for a dedupe window, a retry cap and a TTL without numbers.
- Options: a longer window, no retries.
- Answer: 30 second dedupe per user, 3 tries with doubling delay, TTL 3600, at most 8 rounds in flight, at most 10 subscriptions per user.
- By: agent. Record: ADR-0129.

### Who owns an endpoint that two users subscribe?
- Why it arose: a shared browser can sign in as a second user and subscribe the same endpoint.
- Options: keep both rows, keep the newest owner only.
- Answer: the newest subscriber owns it and the other row is deleted, so a push for one person never reaches a device now signed in as someone else.
- By: agent. Record: ADR-0129.

### Does an idempotent replay of a submit push?
- Why it arose: a box retries `SubmitAsk` with the same key and gets the stored reply.
- Options: push on every call, push only when a row was created.
- Answer: push only when a row was created. `Submitted` carries a `replayed` flag for this.
- By: agent. Record: ADR-0129.

### Which ADR number?
- Why it arose: other lanes may add ADRs in parallel.
- Answer: 0129, renumbered by the coordinator after a collision with ADR-0128.
- By: agent. Record: ADR-0129.

## 2026-11-26: box log security review fixes

### Where does the boot log live?
- Why it arose: a root script wrote `/home/box/.fleet-boot.log` inside a directory the box user writes, so a planted symlink made a root-only file box-readable (SEC-002).
- Options: harden the script on the home path, move the log to a root-owned directory.
- Answer: `/var/log/fleet/boot.log` in a `root:fleet-log` 0750 directory, plus symlink refusal and `install`/`chgrp -h`. The log no longer survives a pod restart, which the home volume copy did; the shipped journal covers that need.
- By: agent. Record: ADR-0128.

### How are many tiny lines bounded?
- Why it arose: the byte budget summed text bytes, so empty lines cost nothing (SEC-001).
- Answer: refuse empty lines, charge at least 64 bytes per row, cap 20 000 rows per box.
- By: agent. Record: ADR-0128.

### Which job reports may carry a tail, and how much per user?
- Why it arose: a tail attached to any report let a box store rows with no budget (SEC-006).
- Answer: only a `FAILED` terminal report, and each user keeps 5 MiB and 20 000 tail rows, the oldest evicted first.
- By: agent. Record: ADR-0128.

### What does the log redactor mask?
- Why it arose: only the box token, client token and two shapes were masked (SEC-003).
- Answer: add `with_common_shapes` to the `fleet-core` redactor for per-user API tokens, `sk-ant-`, `ghp_`-style tokens, JSON web tokens and bearer values, used for box logs only. The cross-line limit is in the ADR.
- By: agent. Record: ADR-0128.

### Is the box row locked on write?
- Why it arose: the live-box check and the insert ran without a lock, so a box could be removed between them (SEC-005).
- Answer: `SELECT ... FOR SHARE` on the box row in the insert transaction.
- By: agent. Record: ADR-0128.

### Who generates the VAPID key, and where does the subject live?
- Why it arose: the external-secrets Password generator cannot make a P-256 key, so the operator had to create `fleet-vapid` by hand. Homelab now allows cert-manager `Issuer` and `Certificate` in the `fleet` project.
- Options: operator-made Secret, cert-manager Certificate.
- Answer: a namespaced self-signed `Issuer` and a `Certificate` write Secret `fleet-vapid` with an ECDSA P-256 PKCS#8 key in `tls.key`, `rotationPolicy: Never`. `FLEET_VAPID_SUBJECT` is a plain env value in `infra/deployment.yaml`. The server takes PKCS#8 only and refuses SEC1. Replaces the Secret-source part of the 2026-11-26 entry "Where does the VAPID private key come from?".
- By: user (cert-manager); agent (subject as plain env, 100-year duration, `renewBefore: 1h`, placeholder `.invalid` DNS name). Record: ADR-0129.

### How does a box move to a newer image without a new home?
- Why it arose: a release pins a new digest, but a box pod keeps the image it was created with. Delete and add made a new row and a new `home-<id>` volume, which lost the User's Claude logins.
- Options: pause and resume (needs `FLEET_BOXES_LIFECYCLE`, off in production), a new `rolling` state with a migration, an in-memory marker on a `creating` row.
- Answer: the reconciler rolls one idle `ready` box per pass: tokens close, the row goes `creating` with the pod cleared, the pod is deleted and recreated through the resume tail. The set of rolls in flight lives in memory, so no migration and no lifecycle dependency. A crash mid-roll fails the row as an interrupted create.
- Answer: any `QUEUED` or `RUNNING` Job or open shell blocks the roll, so a box parked on an Ask keeps its old image until the Job ends. `FLEET_BOXES_ROLL_IMAGE` is on by default. `fleet box status` shows `image_pending`. Delete then add does not reuse the home volume.
- By: agent. Record: ADR-0130.

### Where does the image roll keep its state, and when does it give up?
- Why it arose: review of the roll found that the in-memory marker made a restart mid-roll fail the row as an interrupted create and start the home expiry, that the busy check and the roll were separate steps, that a roll could retry forever and that a pod with no readable image never rolled.
- Answer: migration `0081` adds `roll_started_at`, `roll_from_uid` and `roll_attempts` to `managed_box`, and the row is the marker. `begin_roll` locks the row `FOR UPDATE` and checks Jobs and shells inside the transaction. A Job claim takes the row `FOR SHARE` and returns no Job while the roll runs.
- Answer: a roll fails the row as `roll_failed` after 900 seconds or 8 attempts and leaves the home volume clock unstarted. A pod with no image or no digest counts as drifted. A listed pod with a new UID and the pinned digest is recorded, not deleted.
- By: agent. Record: ADR-0130. Replaces the in-memory marker of the entry above.

### Does an unreadable pod image roll the box?
- Why it arose: the second review found that counting a missing image or digest as drift lets a mapper or webhook miss roll every box.
- Answer: no. Only a readable digest that differs from the pin is drift. A new pod with an unreadable image is recorded. A new pod with a readable wrong digest fails the roll as `roll_failed`, after its pod is deleted. Every Job claim, with or without an owner, takes the box rows `FOR SHARE`. Boxes left `creating` by a pre-`0081` build fail as `create_interrupted` once. Replaces the "no digest counts as drifted" answer above.
- By: agent. Record: ADR-0130.

### What does the start bound measure?
- Why it arose: the first live roll failed box 14 as `start_timeout` on the pass after the roll began. The bound counted from `created_at`, so any old box that restarted its pod exceeded 180 seconds at once. A resume had the same fault.
- Options: reuse `roll_started_at` (cleared by `record_pod`, unset on resume), add a stamp.
- Answer: migration `0082` adds `starting_at`, set by `record_pod`. The reconciler ages a row from `coalesce(starting_at, created_at)`. The migration stamps rows already `starting` with now, so a deploy does not fail them.
- By: agent. Record: ADR-0130.

## 2026-11-27: box backup

### Should a Managed Box have a server-held backup of the login files?
- Why it arose: a lost home volume, a deleted box or a failed roll costs every Claude sign-in, and each is a browser round trip.
- Options: no backup, a backup the User holds the key for, a backup the server can decrypt.
- Answer: the server keeps an encrypted backup of the login files and restores it into a new box. This ends the route B promise that fleet never stores Claude tokens server-side (ADR-0087), and the maintainer accepted that for the closed pre-alpha stage.
- By: user. Record: ADR-0131.

### Who holds the backup key?
- Why it arose: a user-held key keeps route B whole but loses the logins when the User loses the key.
- Options: user-held age key, server key from cert-manager, ESO or Vault key.
- Answer: the server holds the key. cert-manager generates it into Secret `fleet-backup`, mounted optional and read-only at `/etc/fleet/backup-key`. The Secret is the only copy, so the operator backs it up by hand and never rotates it.
- By: user (server holds the key); agent (cert-manager mechanism, separate from the master key, optional mount). Record: ADR-0131.

### What does the first slice back up?
- Why it arose: a whole-home backup grows with repositories and caches and widens a leak.
- Options: (A) login files and `.claude*` only, (B) the whole home.
- Answer: scope A.
- By: user. Record: ADR-0131.

### Is the backup restored on box create?
- Why it arose: a manual restore after every create is one more step, but it needs the create path to know the backup.
- Answer: yes, later. Slice 1 is manual backup and restore. Auto restore on create is deferred.
- By: user. Record: ADR-0131.

### What happens to backups when a box is deleted?
- Why it arose: a backup that dies with the box does not help recovery, and a backup that stays holds login material.
- Options: delete with the box, keep until purged.
- Answer: keep, with a purge command.
- By: user. Record: ADR-0131.

### Where does the backup live, and does it reuse the credentials table?
- Why it arose: the `credentials` table seals under the master key and logs a use row per Job, which does not fit a blob restored on demand.
- Answer: a separate table sealed under the backup key. The server lane fixes the schema. Own boxes are out of scope, because fleetd on user hardware never uploads `.credentials.json` (ADR-0105).
- By: agent. Record: ADR-0131.

## 2026-11-27: box login backup (lane backup-server)

### Which cipher seals a backup to the P-256 certificate?
- Why it arose: the design said `openssl cms` to an ECDSA P-256 certificate, with a fallback if the `openssl` crate could not do it.
- Options: CMS EnvelopedData with AES-256-GCM (ECDH key agreement to the certificate); CMS with AES-256-CBC (no integrity); an ECIES scheme built by hand on openssl primitives.
- Answer: `CmsContentInfo::encrypt` with `Cipher::aes_256_gcm()` and `CMSOptions::BINARY`, stored as DER. `decrypt` takes the private key and the certificate. The unit tests seal and open a payload, reject one flipped byte and reject a certificate of another key, and passed. GCM gives tamper detection, so no fallback was needed.
- By: agent. Record: ADR-0131.

### What does `restore --from latest` mean?
- Why it arose: box names are unique and never reused (ADR-0116), so a new box has no backups of its own and "latest of this box" would be empty.
- Options: newest backup of the named box; newest backup of the caller across all their boxes.
- Answer: an unset `backup_id` restores the newest backup of the caller across every box they own or owned. An id restores that backup if the caller owns it. List and purge take a box name in any state, so a deleted box still lists and purges its backups.
- By: agent. Record: ADR-0131.

### How does the server reach fleetd for a backup or restore?
- Why it arose: ADR-0016 keeps the server from dialling fleetd.
- Options: a task table in Postgres; an in-memory broker with one task per box; a new server-to-fleetd stream.
- Answer: an in-memory broker. The client RPC queues one task for the box and blocks for up to 120 seconds. fleetd polls `PollBoxBackupTask` about every 5 seconds, then uploads or downloads. A server restart drops a pending task and the client sees a failure, which is acceptable because the backup is manual and retried by hand.
- By: agent. Record: ADR-0131.

### One gRPC service or two?
- Why it arose: the client RPCs need a per-user token and the fleetd RPCs a per-Box token, and auth picks the requirement by service path.
- Answer: `FleetBoxBackups` (client, `Person`) and `FleetBoxBackupWorker` (box scope). The worker service allows messages of one chunk plus 1 KiB.
- By: agent. Record: ADR-0131.

### When is the idle guard checked?
- Why it arose: a Job can claim the box during the up to 120 second wait.
- Answer: `ensure_idle` (state `ready` and no `ROLL_BLOCKED` cause) runs at start, at restore, when an upload completes and when a download begins. A Job claimed between the last check and the transfer is not blocked. Accepted: the backup is manual and the window is short.

## 2026-11-27: box backup CLI

### How does the CLI tell a server without a backup key from a busy box?
- Why it arose: the contract answers both with `FAILED_PRECONDITION` and a fixed message, and names no shared text for either, so the CLI cannot choose between "not configured" and "busy" by code alone.
- Options: treat every `FAILED_PRECONDITION` as one refusal that lists both causes; add a shared constant in `fleet-core` that the server sends and the CLI matches.
- Answer: `fleet_core::box_backup::BOX_BACKUP_KEY_OFF_TEXT`, which the server now sends through its `BackupError::Off` text. The CLI prints "not configured" for that exact message and "busy or not ready" for any other `FAILED_PRECONDITION`. The server lane must send the constant. The proto is unchanged.
- By: agent. Record: ADR-0131.

### Which box does a backup command use, and how long does it wait?
- Why it arose: the contract takes a box name and defines no empty name, and the client RPCs return only when fleetd has finished, which can take the task wait of 120 seconds, longer than the 45 second request timeout of the shared channel.
- Options: send an empty name and let the server pick; the CLI picks from `ListMyBoxes`. A shared channel timeout; a channel with none and a per-call deadline.
- Answer: the CLI validates a named box with `BoxName` and, without one, takes the only live box from `ListMyBoxes`, listing the names when there are several. Backup and restore run on a channel without the request timeout and give up after the task wait plus 15 seconds, with a fixed notice that says the outcome is unknown. `purge` with no name and no live box asks for the name. `args_conflicts_with_subcommands` makes a box named `list` or `purge` unreachable as a positional name.
- By: agent. Record: ADR-0131.

### May a backup restore into a different box of the same User?
- Why it arose: the security review flagged that `restore` takes any backup id of the caller for any box of the caller.
- Options: bind a backup to its source box; allow any of the owner's boxes.
- Answer: allow it. Box names are never reused, so a restore into a new box needs the backup of the old box. Backups of another User stay `NOT_FOUND`. The restore reply names the source box so a wrong pick is visible.
- By: agent. Record: ADR-0131.

### How is an upload that outlives its task handled?
- Why it arose: the review found `finish` sealed and stored before it checked the task was live, so a late upload stored a backup and pruned older ones.
- Answer: `finish` takes the task out of the broker first and refuses when the client has gone, then stores, then replies. A broken upload returns the task to offered, and an offered task is offered again until fleetd starts it. Purge is refused while a task is pending. The server holds at most 8 tasks and refuses empty chunks after the first. Zeroizing archive buffers is skipped.
- By: agent. Record: ADR-0131.

### How does fleetd read and write the box home for the login backup?
- Why it arose: fleetd runs as its own uid and must not touch the box home as root or as itself (ADR-0094), yet the backup reads and the restore writes files the box user owns.
- Options: `setuid` in the daemon (needs a capability fleetd lacks), a transient systemd unit under the box uid like the login status check, an in-process read as fleetd.
- Answer: the transient unit. `fleetd box-backup collect|restore --home <home>` runs under the box uid through `systemd-run` (a plain child where the launcher is not systemd). Collect prints the archive to stdout and fleetd reads at most the 31 MiB cap plus one byte; restore reads the archive from stdin. The exit code carries the outcome (3 for a size limit, 1 otherwise). A hostile archive therefore reaches only what the box user already owns. Design: ADR-0131.
- By: agent.

### Which tar implementation does fleetd use?
- Why it arose: the `tar` crate is not in `Cargo.lock` and the box had no registry access. Its `unpack` also accepts symlinks and hardlinks that the restore must refuse, so every entry needs a custom check anyway.
- Options: add `tar`, hand-write the ustar subset on the existing `flate2` dependency.
- Answer: hand-write it in `crates/fleetd/src/box_backup/archive.rs`. It reads and writes regular files and directories, and refuses every other type (symlinks included), GNU long names and pax headers as malformed. No dependency is added, so `deny.toml` is unaffected.
- By: agent.

### Which symlinks and hardlinks does a restore accept?
- Why it arose: the handoff asks to refuse links that escape the root. A lexical check on targets can be defeated by a chain of links, and review found that a symlink with a one-component path or a target outside its first component still escapes.
- Options: resolve each target against the extracted tree, accept descendant-only targets, refuse every link.
- Answer: refuse every symlink and hardlink. The collector never emits a link, so a restore of an own archive never meets one. Superseded an earlier descendant-only rule.
- By: agent.

### What caps does the login archive carry, and what does a collect do past them?
- Why it arose: the contract fixes only the 31 MiB gzip cap. A restore also needs bounds on what a small gzip can expand into.
- Answer: 16 MiB per file, 128 MiB of file bytes in total, 8192 entries, and 31 MiB of gzip (`MAX_BOX_BACKUP_ARCHIVE_BYTES`). The collect and the restore enforce the same numbers on the bytes they produce or read, and the restore also bounds the decoded stream. A collect that passes any cap aborts with the `TOO_LARGE` outcome instead of leaving a file out, so a stored backup is never silently partial. An entry whose path does not fit a ustar header (over 255 bytes) is left out.
- By: agent.

### Where does a restore unpack, and does it re-probe the logins?
- Why it arose: a failed restore must leave the home unchanged, and the handoff says to restart or re-probe the login units if the login reporter needs it.
- Answer: the restore unpacks into `<home>/.fleet-restore-*/new` on the home filesystem, refuses any top-level entry that does not start with `.claude`, records the identity (device and inode) of each new entry in `ids/`, renames each existing entry into `old/` and each new entry into place, and rolls the renames back when one fails. A killed restore leaves a staging directory. The next start rolls it back before deleting it: for each entry in `old/`, if the home entry is absent or is the recorded new one, the old entry goes back. A foreign entry or a failed undo keeps the staging directory. The login reporter needs no nudge: a login directory that appears is checked every 10 seconds for 30 minutes, and a replaced one is checked within the 30 minute sweep. Inferred, not part of the design: a restore over an already signed-in login shows the old status for up to 30 minutes.
- By: agent.

### Which paths does a login backup leave out?
- Why it arose: review SEC-002 found that `.claude` holds session transcripts, shell snapshots and plugin trees that are bulky and private.
- Answer: collect skips `projects`, `shell-snapshots`, `plugins`, `todos` and every `history*` entry of `.claude` and of each `.claude-logins/<name>`. Restore refuses an entry under those paths as out of scope. The `.claude*` prefix stays.
- By: agent.

### Where may the unsandboxed child run, and what happens to its unit on a timeout?
- Why it arose: review SEC-003 and a unit leak. The plain-child fallback runs the archive code as fleetd's uid, and killing the `systemd-run` client leaves the unit running.
- Answer: `Sandbox::Local` exists only under `cfg(test)` or the `testing` feature. A box with a non-systemd launcher, uid 0 or the box user equal to fleetd's uid logs a warning and runs no box backup. A guard runs `systemctl stop --no-block fleet-box-backup.service` when a task is cut short and is disarmed after a clean child exit.
- By: agent.

### What time limit and server URL rule does box backup use?
- Why it arose: the task lease is 120 s, and the archive crosses the network (review SEC-005).
- Answer: one 100 s deadline covers download, collect and upload; a task past it reports FAILED. The child limit equals it. The server URL must be https, or http to a loopback host; otherwise box backup is disabled with a warning.
- By: agent.

### How does a restore treat a truncated or corrupt archive?
- Why it arose: review SEC-006 found that a cut-off stream could unpack as a partial login.
- Answer: restore requires the tar end marker, reads the stream to EOF so the gzip CRC is checked, and treats an exhausted decode cap as TooLarge. A file is opened with `O_NOFOLLOW|O_NONBLOCK` and checked with fstat before it is read (SEC-004); a file that vanishes or shrinks during collect is skipped.
- By: agent.
### How does the CLI keep purge and a cross-box restore from running by accident?
- Why it arose: review of the CLI. Purge deletes every backup of a box and the default box was implicit. An unset `backup_id` restores the newest backup across all the User's boxes, which can put another box's login into this one.
- Options: trust the server contract as is; confirm in the CLI.
- Answer: `purge` takes a required box name and deletes only with `--yes`, after printing the box and the `ListBoxBackups` count. `restore` picks the backup from `ListBoxBackups` of the named box (newest by default) and sends its id, printing source box and id first. An id the list does not hold and `--from latest-any` (the newest across all boxes, sent as an unset `backup_id`) need `--yes`. The server contract is unchanged. A `DEADLINE_EXCEEDED` on restore says the restore may or may not have happened.
- By: user (review). Record: ADR-0131.

### What does a collect do with a file the box user cannot read, and how does a failure name its cause?
- Why it arose: a live box backup failed with the fixed `backup file operation failed` and the guest log held no cause.
- Answer: a `PermissionDenied` on an entry under `.claude*` is left out and counted, unless the entry is a login credential (anything under `.claude-logins`, `.credentials.json`, `.claude.json`): that fails the backup. The collect child prints `io_kind=<ErrorKind>` and `skipped=<n>` on stderr, fleetd reads at most 512 bytes, accepts only an alphanumeric kind, and logs `io_kind`, `exit_code` and `skipped`. No path, file name or content reaches the log or the user.
- By: agent. Record: ADR-0131.

### Which privilege does the collect unit keep to read credentials another account wrote?
- Why it arose: the live collect child exited 1 with `PermissionDenied` as the box uid. Claude writes `.credentials.json` with mode 0600 under the uid that refreshes it, so a file rewritten by a job account or another status account is unreadable to the box uid.
- Answer: the collect unit keeps `CAP_DAC_READ_SEARCH` as an ambient capability and nothing else; the restore unit keeps none and still runs as uid 2000. The collect walks the home by file descriptor (`openat` with `O_NOFOLLOW` per entry, `fstat` on the descriptor, entries on another device skipped), so a path swapped for a symlink mid-walk is never followed. The collect unit also runs with `TemporaryFileSystem=/:ro` and read-only binds of the home, the fleetd binary and the system library paths, `ProtectProc=invisible`, `PrivateDevices=yes` and a syscall filter that denies `open_by_handle_at` and `name_to_handle_at`; the home is read-only for it. Inferred, not part of the design: this is the live cause; the `where` field in the next failure log confirms it. The collect child also prints `where=<logins|claude_dir|claude_json|other>` and fleetd logs it as `where`, never a name or path.
- By: agent. Record: ADR-0131.

### How does a failed restore name its cause?
- Why it arose: the live restore child exited 1 and fleetd logged only the exit code, so the failing step stayed hidden.
- Options: log the child's stderr verbatim; print fixed words only, as collect does.
- Answer: the restore child prints `io_kind=<ErrorKind>`, `where=<logins|claude_dir|claude_json|other>` (the class of the entry whose rename failed) and `step=<staging|unpack|install>`. fleetd reads at most 512 bytes of stderr, accepts only those fixed words and logs them as `io_kind`, `where` and `step`. No path, file name or content reaches the log. Restore needs no new capability.
- By: agent. Record: ADR-0131.

### How does a restore run when the box user cannot write the home?
- Why it arose: the live restore child failed at `step=staging` with `PermissionDenied`. The home is a persistent volume mounted without `fsGroup` or a chown, so the box user probably cannot create entries in it.
- Options: give the restore unit a write capability; stage inside the writable `.claude-logins` and install what the home allows; fail the whole restore.
- Answer: no capability. Stage in the home when the child can write it, as before. Stage inside `.claude-logins` only when the home is not writable. A failure logs `dir_uid`, `dir_gid` and `dir_mode` as numbers parsed strictly. The classes left out travel as fixed words (`logins`, `claude_dir`, `claude_json`, `other`) in the restore reply, which the CLI prints.
- By: agent. Record: ADR-0131.

### Does a restore replace or merge the login directories?
- Why it arose: an install into `.claude-logins` cannot replace the directory itself without a writable home.
- Options: replace the directory when the home is writable and merge otherwise; always merge.
- Answer: replace wholesale when the home is writable, as before. Merge child by child only when the home is not writable and both the archive and the home hold a real `.claude-logins` directory. A login the box holds and the archive lacks stays in that case.
- By: agent. Record: ADR-0131.

### What does a restore do with a login child it may not move?
- Why it arose: moving an existing login directory aside needs write permission on that directory, which a login owned by another user denies. The sticky bit on `.claude-logins` denies the same for foreign entries.
- Options: fail the restore; skip that child and report `logins`.
- Answer: skip the child and report `logins`. The rest of the restore proceeds.
- By: agent. Record: ADR-0131.

### Which directories may rollback and stale cleanup touch?
- Why it arose: a stale `.fleet-restore-*` directory in a shared location could be planted, and rollback then moves entries by name.
- Options: trust names; require every staging directory to be a real directory owned by the effective uid with mode 0700, opened with `O_NOFOLLOW`.
- Answer: the second. A stale staging directory that fails the check is skipped, never rolled back or removed. Rollback moves only entries whose identity (device and inode) matches what the run installed, and removes entries added without an old counterpart the same way.
- By: agent. Record: ADR-0131.

### Install through a descriptor or re-verify before each rename batch?
- Why it arose: installing through the staging descriptor means `renameat` calls throughout the unpack and install code.
- Options: rewrite install around `renameat` on the staging fd; verify device, inode, owner and mode 0700 right before each rename batch.
- Answer: the cheaper second option. The check and the rename resolve the path separately, so a race remains for an attacker who can already replace a 0700 directory of the same uid. Recorded as a residual in ADR-0131.
- By: agent. Record: ADR-0131.

### How does a user keep the CLI token out of the keychain?
- Why it arose: on macOS the keychain prompts for the password on every read, and a shell without keychain access falls back silently to a stale shared file token that the server refuses.
- Options: remove the keychain; a `--no-keychain` flag on login only; the flag plus an environment variable read by every command.
- Answer: the third. `FLEET_NO_KEYCHAIN` applies to every command, so reads skip the keychain; `login --no-keychain` covers a single login. Precedence becomes `FLEET_CLIENT_TOKEN`, then the file. The keychain stays the default.
- By: agent. Record: ADR-0097 amendment 2026-11-28.

### Does logout still touch the keychain under the opt-out?
- Why it arose: the handoff says logout removes both stores.
- Options: delete only the file; read and delete both stores as before.
- Answer: read, revoke and delete both stores as before, so an earlier keychain login is cleaned up. Under the opt-out a keychain error does not fail logout. Login with the opt-out reads and revokes only file tokens.
- By: agent. Record: ADR-0097 amendment 2026-11-28.

### How is FLEET_NO_KEYCHAIN parsed, and how does a user learn of a leftover keychain token?
- Why it arose: review of the first cut. Any non-empty value opted out, so `0` or `false` silently opted out. An opt-out login leaves an older keychain token that outranks the new file token once the opt-out is dropped, and checking for it would prompt the macOS password.
- Options: keep any non-empty value; parse strictly; for the leftover token, delete it at login (keychain call), warn only, or do nothing.
- Answer: strict parse (`1`, `true`, `yes` opt out; empty, `0`, `false`, `no` do not; anything else is a fixed config error). An opt-out login makes no keychain call and prints one fixed line naming the leftover risk and the fix, `fleet auth logout` without the opt-out. `fleet auth status` prints a fixed stderr note that the keychain is ignored.
- By: agent. Record: ADR-0097 amendment 2026-11-28.
### 2026-11-28: May a box install the tools a Profile names without a `[mise]` pin table?
- Why it arose: a live job with the rust-probe Profile (`rust` 1.99.0, `cargo-nextest` 0.9.150) failed with `tool preflight failed`, reason `no mise pins are configured on this box`. The box image config has no `[mise]` table and no `tool_cache_uid`, and the image carries no mise binary.
- Options: fill the `[mise]` table with a sha256 and a minisign signature and key at image build; accept only the baked `rust` and `cargo-nextest` versions and skip mise; drop the pin requirement and install what the Profile names.
- Answer: drop the pin requirement. The image bakes mise (version and per-arch sha256 checked at build) at `/usr/local/libexec/fleet/mise` and writes `tool_cache_uid` from `id -u fleet-job`. The tool preflight turns on with `tool_cache_uid` alone. With no `[mise]` table the binary is checked by owner, mode and size only, with no sha256 or signature check at run time. A `[mise]` table, when present, still gets the full check. Kept: registry names with exact versions, the egress ceiling check, the server stamp and `profile:tools`. The install runs `mise install` with `--locked` only when the job directory holds a `mise.lock`; fleetd writes none, so the install is unlocked.
- Trade-off: weaker than ADR-0124's pre-approved pins, since the run-time check no longer ties the binary to a hash. The closed pre-alpha stage allows it.
- By: user steer, applied by agent. Record: ADR-0124 amendment 2026-11-28.

### 2026-11-28: Which gaps of the on-demand install stay open in pre-alpha?
- Why it arose: review of the on-demand install (entry above) found two weaker checks: SEC-001, no run-time hash of the mise binary when `[mise]` is absent, only owner, mode, exec bit and size; SEC-002, unlocked installs with no checksums, since fleetd writes no `mise.lock`.
- Options: close both now with a pinned hash in config and a generated lockfile with URL and checksum per platform; defer both.
- Answer: defer both. The closed pre-alpha stage has no real user data. Both must close before beta or any real user data.
- By: agent. Record: ADR-0124 amendment 2026-11-28.

### 2026-11-28: Where does the install unit's output go, and how are the mise config vars isolated?
- Why it arose: a live install unit exited non-zero with no visible cause (`install failed: other error`). Reproduced with the image's mise 2026.11.14: `MISE_GLOBAL_CONFIG_FILE=/dev/null` and `MISE_SYSTEM_CONFIG_FILE=/dev/null` make mise exit 1 (`unknown config file type: /dev/null`), and any other value of either variable makes mise ignore `MISE_CONFIG_FILE`.
- Options for the output: change the job error to carry it; put it in the fleetd log line only. For the config vars: an empty file in the job dir; leave both unset.
- Answer: the log line only. The job error stays the fixed `tool preflight failed` (the report path takes `&'static str`, and the fixed text keeps stderr off the server's job record); the box log ships the fleetd line, which now carries the last 2 KiB of unit journal after redaction behind a fixed prefix. Leave both vars unset: `MISE_TRUSTED_CONFIG_PATHS` still trusts only the job `mise.toml`, `/etc/mise` is root-owned and absent in the image, and the global config sits under the unit's own `HOME`.
- By: agent.

### 2026-11-28: Which caps rise for the tool install, and does the agent forwarder log refusals?
- Why it arose: the live install failed with `unexpected end of file` in under 1 ms on hosts the box allows. Reading the code shows the forwarder closes connection 5 unread, and the proxy, which would answer `403`, never sees it.
- Options: raise the caps for the install unit only; raise them for every job; leave them and retry in mise. For the log: install forwarder only; both forwarders.
- Answer: raise the install forwarder and the proxy tunnel cap to 16 and the job socket cap to 24; the agent forwarder keeps 4. The caps are resource limits, not a host boundary. Log from the install forwarder only, so the agent path keeps its bytes-only relay.
- By: agent. Record: ADR-0124 amendment 2026-11-28.

### 2026-11-28: Where does the tool cache look for an installed tool?
- Why it arose: probe 0.6.32 failed with `agent path refused: tool is not in the cache` after a successful install. The cache keyed `root/<name>/<version>`; mise writes `installs/<install dir>/<version>` and names the nextest aqua dir `aqua-nextest-rs-nextest-cargo-nextest`.
- Options: map only `cargo-nextest`; move every non-rust tool to `installs/<dir>/<version>` with a per-tool dir name; ask mise for a flat layout.
- Answer: every non-rust tool reads `installs/<install dir>/<version>`, the dir name mapped for nextest and the wire name for the rest, since core tools use their own name. `jq`, `just` and `uv` stay unconfirmed. Every bin dir must also canonicalize inside the cache root. Refusals log a fixed text with the tool and the directory shape; the preflight logs the install result and the resolved bin dirs.
- By: agent. Record: ADR-0124 amendment 2026-11-28.

### 2026-11-28: How does the cache pick an install directory, a bin directory and the rust toolchain?
- Why it arose: review of af7cf4d3. The wire name was wrong for aqua tools, `bin` was assumed, and `rust` was resolved by lookup only.
- Options: a hand-written name table; probe a candidate list; for rust, evict it or exempt it.
- Answer: probe `install_dirs` (aqua-derived, then wire name) and `bin`, entry root, `uv-*` for the binary, all under the owner, mode and confinement checks, with the canonical path on the `PATH`. One resolver for every cache path. `rust` is never evicted. A pre-release or second toolchain match is a miss. Legacy `root/<name>/` dirs are swept by `evict`.
- By: agent. Record: ADR-0124 amendment 2026-11-28.

### 2026-11-28: Why did the rust lookup miss after a successful install, and how is the mode fixed?
- Why it arose: probe 0.6.33 logged `tool rust is not in the cache` after the install unit exited 0. mise source (v2026.11.14, `core/rust.rs`) gives the toolchain dir `rustup/toolchains/<version>-<triple>` under `MISE_RUSTUP_HOME`, which the unit sets, so the path matches. The unit runs with `UMask=0007`, so new directories are `0770`, and the cache refuses group write.
- Options: relax the cache check to allow group write; set `UMask=0027`; seal the cache after the install; both of the last two.
- Answer: `UMask=0027` and a `seal_cache` pass after every exit, which also repairs old `0770` directories. The cache check stays strict. The listing diagnostic prints the octal mode and uid of each entry, beyond the names the task asked for, because the mode is the suspected cause. Unverified until a live run.
- By: agent. Record: ADR-0124 amendment 2026-11-28.

### 2026-11-28: How does `fleet box setup` show the sign-in link once and end the shell after a good login?
- Why it arose: a live run printed the authorize URL three times (claude's own, a hyperlink label, a plain copy) and left the user in the box shell after `Login successful.`.
- Options: drop the hyperlink and keep the plain copy; keep the hyperlink row and drop the plain copy; have `setup` detect the success line and end the session. For the shell: end the typed line with `exit` only on success; always `exit`.
- Answer: keep the one hyperlink row, drop the plain copy, since claude's own output already carries the plain URL. The typed line keeps the login status in `s`, runs the chmod step, then `[ "$s" -eq 0 ] && exit`, so a failed login leaves the shell open with its error visible. No output parsing.
- By: agent. Record: ADR-0087 setup line.

### 2026-11-28: How is the smoke validation made faster?
- Why it arose: the user asked for a faster login check; smoke runs 6 to 10 s.
- Options: poll the Job faster in the CLI; lower the fleetd claim interval; wake the claim on submit; a direct box-side login check instead of a Job.
- Answer: poll the smoke Job every 500 ms now (CLI only, no wire change, no load beyond about 2 requests a second for the Job's life). The claim wake and the direct check change a wire contract or the job-sandbox boundary, so they wait for real timing lines and a user choice. No timing was measured.
### 2026-11-28: How does the CLI print timings and debug information?
- Why it arose: a slow `fleet` command showed nothing about where the time went; only `fleet box setup` printed timings.
- Options: per-command timing code; a tonic interceptor; a wrapper around the `Channel` under every client.
- Answer: the wrapper (`TracedChannel`) plus a `Trace` handle, behind global `--timing` and `--debug` (and `FLEET_DEBUG`), all on stderr. Interceptors see no RPC path and no reply, and per-command code misses new commands.
- By: agent. Record: ADR-0132.

### 2026-11-28: May the shared timing line change precision?
- Why it arose: the handoff says to reuse the `timing:` format of `setup`, which prints one decimal. A normal RPC shows `0.0s` at that precision.
- Options: keep one decimal; print three for every user of the shared helper.
- Answer: three decimals, same shape otherwise. `fleet box setup` lines change from `1.2s` to `1.234s`; its test checks prefixes only.
- By: agent. Record: ADR-0132.

### 2026-11-28: Which precision does the wizard keep, and what do the RPC lines carry?
- Why it arose: review of the first cut. It changed the wizard's stdout lines to three decimals, ran a second clock under `--timing`, hardcoded `retries=0` and showed `grpc=-` on every success. This entry replaces the precision answer of the entry above.
- Options: keep three decimals for the wizard; keep its one decimal on the shared clock. For the lines: read the gRPC status from the trailers, or drop it; drop the retry field, or count retries.
- Answer: the wizard keeps one decimal on stdout and takes its start from the trace clock, so both totals match. Stderr lines use three decimals. The RPC line carries the HTTP status only, since reading trailers needs a body wrapper. The retry field goes, since the CLI does not retry. Record: ADR-0132.
- By: agent.
### 2026-11-28: How does `fleet exec` run one command without a terminal?
- Why it arose: the coordinator and other agents cannot inspect a box, because `fleet exec` refuses without a terminal.
- Options: a new RPC that runs a command; a new flag on the existing shell session; a new subcommand.
- Answer: `--command` on the existing session, which sends the line and a bare `exit` as typed-ahead input. No proto or server change, so no new capability and the audit row is identical. Bounds: `--timeout` default 60 s, max 600 s; 1 MiB total output after the filter, then a non-zero exit. `--box` picks the box home when a box has running Jobs too; several targets without `--box` or a job id refuse. The PTY echo and prompts stay in the output.
- By: agent. Record: ADR-0096 amendment 2026-11-28.

### 2026-11-28: How does a one-shot `fleet exec` get a distinct exit status and a safe command line?
- Why it arose: review of 956b771a. Timeout, output cap and refusals all exited 1, like a command that exits 1. Typing the raw line broke on control bytes, quotes, heredocs, stdin readers and stopped jobs.
- Options: new exit codes or keep 1; raw line or one base64 line; filter denylist or allowlist; clap `requires` or a runtime check for `--as-admin -c`.
- Answer: 124 timeout, 125 output cap, 126 no status; one base64 `eval` line with a start marker that drops the echo; the output filter becomes an allowlist; `--as-admin -c` is a runtime usage error in `run`, since clap cannot require one of two arguments conditionally. The protocol has no close frame, so the CLI drops the stream, which the server already ends as a client close.
- By: agent. Replaces the bounds answer of the entry above where they differ. Record: ADR-0096 amendment 2026-11-28.
### 2026-11-28: Does `fleet box logins remove` delete the login files on the boxes?
- Why it arose: the user asked for it after a removed login left `~/.claude-logins/<name>` behind, `fleet box setup` found the stale files, skipped the sign-in and its smoke jobs failed with `Not logged in`. This replaces the 2026-11-23 answer to "does `fleet box logins remove` delete the directory through the box shell?" (print the command).
- Options: type `rm -rf` into a user shell (the 2026-11-23 rejection); a server-initiated shell session that runs a fixed script on the box; a fleetd poll that learns of pending removals.
- Answer: the server-initiated session, a new `LoginRemove` target next to `LoginDerive` and `LoginInstall` (ADR-0121). It reuses the relay, the session slot and the audit row, needs no terminal, and runs as the box user, who owns the files. A poll would need a new RPC and wait up to 30 minutes.
- By: agent. Record: ADR-0112 amendment 2026-11-28.

### 2026-11-28: What does `RemoveLogin` do when a box cannot delete?
- Why it arose: an Own Box has no relay, and a managed box can be offline, busy or paused.
- Options: remove the row anyway and report the boxes; keep the row and report the boxes.
- Answer: keep the row, the fan-out state and the cached status, and return the boxes in `kept`. A removed row returns with the next sweep while a directory exists, and the user learns which box needs a fix. A repeat run succeeds on the boxes already done. Boxes in `gone` or `failed_start` are skipped.
- By: agent. Record: ADR-0112 amendment 2026-11-28.

### 2026-11-28: What happens to backups of the login?
- Why it arose: the handoff asked to delete backups unless `--keep-backup` is given.
- Options: purge every backup of the boxes that held the login; rewrite the archives without the login; leave them and say so.
- Answer: leave them. A backup is one archive of every login of a box, encrypted to a certificate the server holds no private key for (ADR-0131), so it cannot be edited, and purging it would delete the other logins' backups, which the user did not ask for. The command prints the pointer to `fleet box backup list` and `fleet box backup purge`. No `--keep-backup` flag exists, since nothing is deleted by default.
- By: agent. Record: ADR-0112 amendment 2026-11-28.

### 2026-11-28: How does the command confirm?
- Why it arose: the handoff asks for a fixed prompt naming the login and the boxes unless `--yes` is given.
- Options: an interactive y/N prompt; refuse without `--yes` after printing the boxes, as `fleet box backup purge` does.
- Answer: the purge idiom. It works without a terminal, a prompt answer cannot be piped by accident, and one dry-run RPC names the boxes.
- By: agent. Record: ADR-0112 amendment 2026-11-28.

### 2026-11-28: How does `RemoveLogin` stay safe against old clients, old servers and a Job that starts mid-removal?
- Why it arose: review found that a `dry_run` flag defaults to execute, so an old server ignores it and deletes the row, an old client skips the plan, and a Job could enqueue between the active check and the row delete.
- Options: keep `dry_run`; invert it into `confirm`; a durable `removing` state on the row.
- Answer: `confirm` (default plan only) and a separate read-only `PlanLoginRemoval` RPC. A plan sent as a `RemoveLogin` is a real removal on an old server, so an old server answers the new RPC `UNIMPLEMENTED` and the new CLI refuses before any removal call. A `RemoveLogin` without `confirm` is `INVALID_ARGUMENT`. The row carries `login_removing_at`, set under a row lock with the active check inside; enqueue, claim, the fan-out scheduler and `ReportLogin` upserts refuse or skip a removing login. A late Job or store failure clears the state and says files may already be deleted. Known limits: an old CLI against a new server sees a plan and prints "removed" (it deletes nothing); the plan hash and a busybox `rm` hardening are not built.
- By: agent. Record: ADR-0112 amendment 2026-11-28.

### 2026-11-28: What can finish a removal that a box cannot complete?
- Why it arose: an Own Box can never delete through the relay, so a removal that needs every box could never finish.
- Options: no way out; a re-run only; `--force` that removes the row and reports the boxes that keep files.
- Answer: a re-run deletes on the pending boxes; `--force` (with `--yes`) removes the row and states which boxes keep files. A sweep may list the login again while such a directory exists. Boxes that are not `ready` count as unreachable for `--force`.
- By: agent. Record: ADR-0112 amendment 2026-11-28.

### 2026-11-28: How do two removals of one login, an Own Box name and a lost box behave?
- Why it arose: round 2 of review found that two confirms overwrote each other's pending list, `own-` names were told from managed boxes by prefix, a `lost` box pended forever, and a sweep could drop a removing row.
- Options: a lease on `login_removing_at`; a transaction-scoped advisory lock per user and login for the whole run; keep as is.
- Answer: the advisory lock, since a lease cannot tell a live run from a finished one and a re-run must not wait. The lock lives in a transaction, so it goes when the server dies. Own Boxes resolve through `own_box` of the same owner. `lost` is dropped like `gone`. `SyncLogins` skips a removing row. A failed run clears the pending list with the state.
- By: agent. Record: ADR-0112 amendment 2026-11-28.

### 2026-11-29: How does a Rust job's cargo reach crates.io?
- Why it arose: every cargo run in a `rust-probe` job got `CONNECT tunnel failed, response 403`, though the Box ceiling lists the crates hosts. The runner narrows each agent to its model hosts, and an Environment's egress hosts reach only the Setup unit (ADR-0067, ADR-0038).
- Options: an Environment recipe with the three hosts (does not reach the agent); a Profile egress field (refused by ADR-0034 and ADR-0038); a fixed per-tool host set in fleetd.
- Answer: the fixed set. A job whose Profile carries `rust` also gets `crates.io`, `index.crates.io` and `static.crates.io`, inside the Box ceiling. No other job changes.
- By: agent, on the maintainer's instruction to open those three hosts for the Rust profile only. Record: ADR-0124 amendment 2026-11-29.

### 2026-11-29: Why do Login Jobs fail on an expired access token, and where does the refresh run?
- Why it arose: a Login Job ended on `401 OAuth access token has expired` and two more on `Not logged in` while `claude` run directly on the box worked.
- Options: allow the OAuth host in the job proxy; copy the login per job; refresh outside the sandbox as the box user under a lock, before launch and after a 401.
- Answer: refresh outside the sandbox. The job proxy allows `api.anthropic.com` only, so a job cannot refresh, and the sandboxed job shares the login directory with the box user, whose 0600 rewrite hides the file from the Job account. The box user runs one `claude -p` request per login under a lock and opens the file to the group. Opening the proxy would let jobs rotate the single-use refresh token, and copies were ruled out on 2026-11-21.
- By: agent. Record: ADR-0133.

### 2026-11-29: Does a failed refresh before launch stop the job?
- Why it arose: a refresh can fail on a network error while the access token is still valid.
- Options: fail the job with `ERR_LOGIN_EXPIRED`; log and launch.
- Answer: log and launch. The 401 path of ADR-0123 still catches a truly dead login.
- By: agent. Record: ADR-0133.

### 2026-11-29: How long does a refresh count as current?
- Why it arose: a refresh before every job costs a request.
- Options: every job; a fixed window; read the expiry.
- Answer: one hour per login per fleetd process. `loginExpiresAt` is the end of the sign-in and does not show the access token expiry.
- By: agent. Record: ADR-0133.


### 2026-11-29: Round 1 of review: where does the refresh run `claude`, and as what?
- Why it arose: the security gate found that `claude -p` ran as the box user over a login directory the job group writes, so a planted `settings.json` hook ran unsandboxed with open network and the logins root bound.
- Options: harden the unit only; run in a scratch config dir with only the credentials copied in; run in the login dir with `--bare`.
- Answer: a scratch config dir, driven by a new `fleetd login-refresh` child inside a hardened unit that binds the one login dir. `--bare` never reads OAuth. This supersedes the entry "Why do Login Jobs fail on an expired access token" on where the call runs: the call no longer reads the login dir config.
- By: agent. Record: ADR-0133.

### 2026-11-29: Which exit does a failed refresh take?
- Why it arose: round 1 found every failure was `Dead`, so a timeout or a 5xx told the Job its login had expired.
- Options: keep one failure class; add `Transient` for failures that say nothing about the login.
- Answer: three classes. `Dead` only for a 401 or `invalid_grant` text. A `Dead` login fails the job closed before launch with `ERR_LOGIN_EXPIRED`, which supersedes the entry "Does a failed refresh before launch stop the job?". A `Transient` one launches, and after a 401 is retried once and then fails with `login refresh unavailable, retry`.
- By: agent. Record: ADR-0133.

### 2026-11-29: How is freshness judged and how often may a login be refreshed?
- Why it arose: a one-hour memo ignores suspend and restarts, and a queue of jobs on a dead login hit the endpoint once each.
- Options: the memo only; the access `expiresAt` plus the file mtime; add failure backoff and a forced cap.
- Answer: the child reads `claudeAiOauth.expiresAt` and skips while 10 minutes remain, the parent voids its 5-minute memo when the file mtime changes, failures answer for 60 seconds, a forced refresh coalesces for 30 seconds, and 3 forced refreshes per login per 10 minutes is the cap. This supersedes the entry "How long does a refresh count as current?". The field name is unverified.
- By: agent. Record: ADR-0133.

### 2026-11-29: Group mode of the credentials file
- Why it arose: round 1 asked for g+r only, with one writer, and a note on the shared gid.
- Options: 0660 as the wizard does; 0640 and only the refresh writes; a per-login group.
- Answer: 0640. The shared `fleet-login` gid stays, and a per-login group is written up in ADR-0133 and not built, since it changes the wizard and `install.sh`.
- By: agent. Record: ADR-0133.

### 2026-11-29: Round 2 of review: when is a rotated token copied back?
- Why it arose: a timeout or oversized output returned before the copy-back, and the consumed refresh token was lost with the scratch directory.
- Options: copy back only after a clean exit; copy back whenever the scratch credentials differ and parse as a login, unless the verdict is `dead`.
- Answer: the second. A failed publish keeps the scratch directory as `fleet-kept-*` in the box-private root, and a changed inode or mtime of the live file (a new sign-in) skips the copy back. This supersedes the 2026-11-29 entry "Round 1 of review: where does the refresh run `claude`, and as what?" on the copy-back rule only.
- By: agent. Record: ADR-0133.

### 2026-11-29: What does the forced-refresh cap count and answer?
- Why it arose: the cap counted starts and answered `dead`, so a transient failure and the runner's retry could fail a healthy login closed.
- Options: keep the cap; count only runs that ended `refreshed` and answer `transient`; drop the cap.
- Answer: count only forced runs that ended `refreshed`, answer `transient` past 3 in 10 minutes. A forced run also passes `--if-stale`, so a spoofed 401 costs no request while the token has more than 10 minutes left. This supersedes the 2026-11-29 entry "How is freshness judged and how often may a login be refreshed?" on the cap and on forced requests.
- By: agent. Record: ADR-0133.

### 2026-11-29: Login directory mode and a missing credentials file
- Why it arose: without the sticky bit a Job in the login group can unlink or rename the box user's files in the login directory, and a missing file read as `dead`.
- Options: keep 2770; 3770; a per-login group.
- Answer: 3770 in the wizard, `install.sh` and the docs, and a missing `.credentials.json` is `transient`. The per-login group stays unbuilt. This supersedes the 2026-11-29 entry "Group mode of the credentials file" on the directory mode only.
- By: agent. Record: ADR-0133.

### 2026-11-29: Where do refresh scratch directories live, and what hardening is added?
- Why it arose: the local runner used the shared temp dir, a failed copy-back needs a place that outlives the unit, and the unit lacked four properties.
- Options: temp dir; the fleetd state dir; the unit's own `StateDirectory`. For the unit: add `SystemCallFilter=@system-service` or leave it out.
- Answer: `StateDirectory=fleet-login-refresh` for the unit and `login-refresh` under `STATE_DIRECTORY` for the local runner, a sweep of old `fleet-refresh-*` directories, and `ProtectProc=invisible`, `PrivateDevices=yes`, `RestrictNamespaces=yes`, `UMask=0077`. `SystemCallFilter` stays out because no source shows `claude` runs under it. `PR_SET_PDEATHSIG` is not set because it needs `unsafe`.
- By: agent. Record: ADR-0133.

### 2026-11-29: Round 3 of review: forced runs and the caching of failures
- Why it arose: a forced run with `--if-stale` is a no-op on a revoked login whose `expiresAt` is fresh, and a forced `transient` started a unit per call.
- Options: keep `--if-stale` on forced runs; drop it for forced runs and rely on the cap; cache forced failures by credentials mtime.
- Answer: forced runs omit `--if-stale`, forced `transient` and `dead` answer for 60 seconds while the mtime is unchanged, and a result near expiry answers pre-start calls for 60 seconds. This supersedes the answer of "What does the forced-refresh cap count and answer?" on `--if-stale`.
- By: agent. Record: ADR-0133.

### 2026-11-29: Round 3 of review: kept directories, scratch root and unit stop
- Why it arose: `fleet-kept-*` grew without bound, the local scratch root fell back to the shared temp dir, and a detached kill thread could hit the next run's unit.
- Options: keep every kept dir; newest only with a 7 day sweep. A temp-dir fallback; the jobs dir; fail closed. A detached stop; an awaited stop with a pending set.
- Answer: newest kept dir only, credentials only, 7 day sweep; scratch root under the jobs directory when `STATE_DIRECTORY` is unset, validated as private to the box user; an awaited stop with a pending set that makes a call for that unit answer `transient`. This supersedes "Login directory mode and a missing credentials file" where it said fleetd never changes the mode: the child now migrates a box-owned 2770 dir.
- By: agent. Record: ADR-0133.

### 2026-11-29: Round 4 of review: kept dir names and the sealed check
- Why it arose: the scratch root is shared by all logins, so pruning by prefix removed other logins' tokens, and a sticky dir of any other mode counted as sealed.
- Options: one root per login; the login in the kept name; compare the exact mode and verify after `fchmod`.
- Answer: the login in the kept name, an exact 3770 comparison with a second `fstat`, and a startup sweep only on a private root. This supersedes the kept-dir naming of "Round 3 of review: kept directories, scratch root and unit stop".
- By: agent. Record: ADR-0133.

### 2026-11-29: Box image build cache
- Why it arose: a release rebuilt the box image from nothing and `build-box` plus the two other image jobs took 23 minutes (run 298).
- Options: move the pinned downloads into `base.Dockerfile`, which needs a base build and a new pin before the commit can land; inline cache from a `buildcache` tag, which needs no pin; a registry cache export, which needs a `docker-container` builder (ADR-0114).
- Answer: inline cache from `fleet-box:buildcache`, pushed after the release tag. A layer is reused only when its instruction text, build args and parent match, so a changed version or checksum rebuilds it. The `cargo` layer is not covered, because cache mounts and intermediate stages stay out of an inline cache.
- By: agent. Record: `deploy/sandbox/build-image.sh`.
### 2026-11-29: Where is the group of a login's credentials file repaired, and how is it judged?
- Why it arose: a sign-in left `.credentials.json` as `box:box` 640, Jobs in `fleet-login` could not read it, and the login stayed `ready`.
- Options: repair in the wizard one-liner and `install.sh` by path; repair in the refresh child only; repair and judge in the status sweep through the box-side child.
- Answer: the third. `fleetd login-check` runs in the status unit as the box user, repairs the file by `fchown` and `fchmod` on open descriptors, and exits 78 when it cannot. The refresh child runs the same repair. The wizard one-liner stays unchanged.
- By: agent. Record: ADR-0133.

### 2026-11-29: How is a login whose file the job group cannot read shown?
- Why it arose: the listing showed `ready` for a login every Job failed on, and a login that is not `ready` takes no Job.
- Options: report `auth_failed`; add a state `unreadable` with a migration; add a reason column.
- Answer: a new state `unreadable` (`LOGIN_STATE_UNREADABLE`, migration `0085`), listed by `fleet box logins`. It is not `ready`, so a Job on it is refused at submit.
- By: agent. Record: ADR-0133.

### 2026-11-29: Why does `fleet box logins remove vp` answer "the server refused the login name"?
- Why it arose: the name passes the name rules on both sides.
- Options: a name rule that differs between CLI and server; a transport layer that rewrites the request; an older CLI that sends no `confirm`.
- Answer: the only `INVALID_ARGUMENT` texts of the remove path are a bad name, which the CLI checks first with the same type, and a missing `confirm`, which the CLI printed as the name text. The CLI now says "upgrade the CLI" for the confirm text, through a shared constant. Not reproduced: the maintainer's CLI version is unknown.
- By: agent. Record: ADR-0133.

### 2026-11-30: How is an allow entry of the poll-loop check keyed, and what counts as a bound?
- Why it arose: entries keyed on path and header let a moved or rewritten loop keep its allowance, and a bound word in a comment or string passed a loop.
- Options: keep the key and add a line number; key on path, enclosing function, header and a content hash; drop the allow file for an in-source marker.
- Answer: path, enclosing function, header and an 8 character hash of the loop text without comments. A comment edit keeps the allowance, a code change loses it, and the failure line prints the key to paste after review. A bound is an identifier with a bound word as one of its parts, `.take(n)`, or a comparison with a number or `Instant::now()`, read from code with comments and strings removed. A loop's own text excludes loops nested in it. Loops that now pass on a real `Instant::now()` or stop-flag bound dropped out of the file; three loops became visible and were listed after review.
- By: agent. Record: `infra/check-poll-loops.py`.

### 2026-11-30: When do two Markdown lists count as one for the duplicate-link check?
- Why it arose: a blank line ended a list, so a loose list escaped the check, and a nested list was merged into its parent.
- Options: follow CommonMark (one list per marker kind and indent, blank lines inside it); keep a blank line as a break and merge nested lists.
- Answer: CommonMark. A different marker kind or a paragraph starts a new list, a nested list has its own targets, and a non-UTF-8 file is reported instead of crashing.
- By: agent. Record: `infra/check-doc-links.py`.

### 2026-11-30: How does a login prove a Job can use it, without a model request?
- Why it arose: `ready` came from `claude auth status` run as the box user, and a login could be `ready` while a Job failed. `fleet box setup` paid $0.06 to $0.14 for a smoke Job to find out.
- Options: a new `CheckLogin` RPC; a second stage in the sweep that probes as the job account; run `claude auth status` as the job account.
- Answer: the second stage. `fleetd login-probe` runs in the unit `fleet-login-probe@<name>` under `job_user` with the job sandbox and opens and parses the credentials read-only. It runs no `claude`, because `auth status` may need the network and the unit has none, and a false failure would block every login.
- By: agent. Record: ADR-0135.

### 2026-11-30: Does the probe get its own login state?
- Why it arose: a probe failure needs a state the CLI and the submit gate already handle.
- Options: reuse `unreadable`; add `job_ready` or a `job_checked_at` field with a migration.
- Answer: reuse `unreadable` and widen its meaning. No wire change, no migration.
- By: agent. Record: ADR-0135.

### 2026-11-30: Does `fleet box setup` stop running the smoke Job by default?
- Why it arose: the handoff asks for the direct check before or instead of the smoke Job, with a flag for the full Job.
- Options: flip the default and add `--smoke`; keep the Job by default and refuse earlier on `unreadable`.
- Answer: keep the Job by default. `crates/fleetd/tests/spawn/journey_box_setup.rs` asserts the exact output of a default run and of `--no-smoke`, and this lane may not edit it. The check step prints nothing on success for the same reason. Flipping the default and printing what `ready` proves is a follow-up that edits that journey and `docs/journeys/boxes/setup-and-run-job.md`.
- By: agent. Record: ADR-0135.

### 2026-11-30: How does the internal listener get the same services as the public one?
- Why it arose: fleet-ui calls 7071, and `internal_router` built its `FleetService` with push, box control, shell, login fan-out and box backups unset. "Turn on notifications" got `FAILED_PRECONDITION`.
- Options: pass each missing part as a new argument; give `internal_router` and `serve_internal` the same `RouteParts` and `Extras` that `serve_with_push` takes and build both through `build_routes`.
- Answer: the second. One builder serves both listeners, so a new part cannot reach one and miss the other. The client identity check and the session arm stay on the internal router only.
- By: agent. Record: ADR-0082.

### 2026-11-30: What does a push subscribe or unsubscribe log?
- Why it arose: the failure above left no line in the server log.
- Answer: one `info` line per outcome with the user id, the result text and the endpoint host. Never the endpoint path, keys or auth secret. A refused endpoint logs host `-`.
- By: agent. Record: ADR-0129.


### 2026-11-30: How do phone tables and tap targets get fixed in the mobile audit?
- Why it arose: tables scroll sideways at 320 px and many controls are under 44 px.
- Options: collapse tables to stacked rows below `sm`; keep the scroll region and stop id cells wrapping; raise targets everywhere or only below `lg`.
- Answer: keep the scroll region and use `whitespace-nowrap` on id cells. Raise targets to 44 px below `lg` only, so the desktop density stays. A stacked-row table is a follow-up design change.
- By: agent.

### 2026-11-30: Which client for browser telemetry?
- Why it arose: the browser needs errors and traces in our own backend.
- Options: OTel browser SDK; Faro; hand-written client with a private envelope.
- Answer: hand-written client. The OTel browser packages are 0.x experimental, one is removed and one deprecated, and Faro pulls the same SDK and fixes the payload.
- By: agent. Record: ADR-0136.

### 2026-11-30: Where does the telemetry ingest endpoint live?
- Why it arose: untrusted browsers need a path to Alloy with limits and an allowlist.
- Options: Alloy or Collector receiver exposed to browsers; same-origin route in fleet-ui.
- Answer: `POST /telemetry` in fleet-ui, forwarding OTLP/JSON to `FLEET_OTLP_ENDPOINT`. No CORS or CSP change, and receivers have no per-client limit.
- By: agent. Record: ADR-0136.

### 2026-11-30: How does the browser trace join the backend trace?
- Why it arose: fleet-server exports no traces and another lane edits its wiring.
- Options: wait for fleet-server; propagate `traceparent` now through `handle` and a gRPC interceptor.
- Answer: propagate now, validate strictly, and leave the fleet-server read as a Rust follow-up.
- By: agent. Record: ADR-0136.

### 2026-11-30: Are stacks and successful requests exported?
- Why it arose: stacks carry code and values, and success traffic costs storage.
- Options: export both; export neither in v1.
- Answer: neither. Errors and failed fetches only, no stack field.
- By: agent. Record: ADR-0136.

