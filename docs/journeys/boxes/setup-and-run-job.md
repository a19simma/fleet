# Journey: set up a box and run a Job in it

Status: journey test written, step 1 covered up to the browser (the test stands in for the browser and the passkey). Stage: alpha (docs/features.md).

- **User**: a signed-up fleet User with no box and a Claude Pro or Max account.
- **Critical**: yes. Failure stops the product for every User on Managed Boxes. The feature is alpha, so no probe and no SLO run yet. They start when the feature reaches beta (see Readiness review).
- **Features spanned**: managed-boxes (self-service add), claude-logins, box-shell, job routing, `fleet exec`, environments (optional step).
- **Journey test**: `crates/fleetd/tests/spawn/journey_box_setup.rs::box_setup_and_run_job`.

## Steps

| # | User does | User sees |
|---|---|---|
| 1 | Installs the CLI, runs `fleet auth login`, signs in with their passkey in the browser (ADR-0097), then runs `fleet auth status` | `fleet auth login` opens the browser (or prints a URL and a code on a remote or headless machine) and ends with "signed in"; `fleet auth status` prints the username and `token_expires` |
| 2 | Runs `fleet box setup` | "no box yet, adding one", then "box <name> starting", then "box <name> ready" |
| 3 | Names a login when asked, e.g. `personal` | "starting Claude sign-in in your box"; the wizard makes the login directory with mode 2770 in the Box shell (group `fleet-login`, ADR-0095), starts `claude` there, and the `claude` login prompt shows a URL |
| 4 | Opens the URL in their own browser, signs in on Anthropic's page, pastes the code into the shell | `claude` reports success; the wizard opens the written files to the group; wizard prints "login personal ready (1 of 5)" |
| 5 | Sees the Git and secrets step, which changes nothing | "git access and secrets: skipped, add later with: fleet repo add <url>, fleet env --help" |
| 6 | Lets the wizard run the smoke Job on the first runnable registered repository (or `--repo <url>`; `--base <ref>` sets the ref it branches from, default `main`) | "smoke job <id> queued", "running in <name> with login personal", "succeeded" and the Job's last progress line; with no repository "smoke job skipped: no repository, add one with: fleet repo add <url>, then re-run" |
| 7 | Submits a Job: `fleet submit --repo <url> --login personal --no-pr "<prompt>"`, or without `--login` | Job id; `fleet watch <id>` ends with the state SUCCEEDED. Without `--login` the Job takes the ready login with the lowest queued and running Jobs per cap (ADR-0100, ADR-0116); with logins but none ready the submit is refused with a fixed hint |
| 8 | Runs `fleet exec` while the Job runs | Numbered picker with the box row (`1) box <name>  age 21s`) and the Job row (`2) job <id>  box <name>  repo <url>  login personal  age 0s`), then `choose 1-2: `; choosing the Job opens a shell whose `pwd` is the Job workdir, choosing the box opens a shell in the box home; `exit` ends the shell. Another user's `fleet exec <id>` is refused with "no running job with that id in your box" |
| 9 | Runs `fleet box setup` again and answers n to "add another Claude login?" | "box <name> ok", "logins ok (1 of 5)", the Git and secrets line, then "smoke job skipped (--no-smoke)" or a new smoke Job, and "setup complete"; no box, login or credential is created. A re-run with a ready login offers another login and does not force a sign-in to a login that is not ready; naming one with `--login <name>` signs it in again. A poll that meets an unavailable server during the login wait or the smoke Job is retried until that wait's deadline |
| 10 | Runs `fleet box logins` | Header `name state checked expires active jobs_24h tokens_24h cost_24h_usd` and one row per login: the four original columns first, then the Jobs running now and the Jobs, tokens (`tokens_in` plus `tokens_out`) and estimated cost of the last 24 hours (ADR-0112). Plan-limit usage is not shown |
| 11 | Runs `fleet box logins remove personal` | "removed login personal" and the line `rm -rf ~/.claude-logins/personal` to run in the box shell (`fleet exec`); another user's login and an unknown name give the same fixed refusal. A login directory the User deletes by hand loses its row within 30 minutes (full sweep, ADR-0112) |
| 12 | A smoke Job fails with `OAuth access token has expired` | "the smoke job failed: the OAuth token of login personal has expired", then "sign in to this login again? [y/N]: "; yes opens the sign-in shell and runs the smoke Job once more; no, or no terminal, ends with fixed text. A login the server reports `auth_failed` signs in again with "login personal failed its status check" (ADR-0112) |
| 13 | Runs `fnox exec -- fleet box setup --login work --token-env CLAUDE_SETUP_TOKEN` (or pipes the token to `--token-stdin`) | "storing the setup token in your box", then "login work ready (n of 5)"; the token is never printed and never on argv (a `--token` flag refuses with fixed text); a login that is already ready gets the token stored too, so a fresh token replaces an expired one; a smoke Job that fails on an expired token ends with fixed text (ADR-0115) |
| 14 | With `FLEET_LOGIN_FANOUT` on, runs `fleet box logins set-mode personal --mode interactive-fanout` | "login personal is in interactive-fanout mode"; with the flag off, or a login that is not on a managed box, the fixed refusal "interactive fan-out is off on this server, or the login is not on a managed box"; another user's login gives the unknown-login refusal (ADR-0121) |
| 15 | Runs `fleet box logins fanout status` | Header `login mode login_box expires failures`, one row per login, and under an interactive-fanout login one row per box it reached with the token expiry and the last push; no token prints (ADR-0121) |
| 16 | Runs `fleet status <id>` on a Login Job a box could not start for want of token margin | A line `queued: <fixed reason>`; the Job stays QUEUED and a push to the box runs in the background (ADR-0121) |

## Journey test

Stand-in: in-process fleet-server on real Postgres, `FakePlatform` in place of Kubernetes, real fleetd in managed mode enrolling with a test-signed projected token, fake `claude` (scripted `auth login`, `auth status`, `-p`), local PTY, shell unit through the launcher seam (real systemd under `it:linux`). Asserts every "User sees" row from step 2 on, and that step 9 with `--no-smoke` adds no box, login or Job and makes no platform call. Refusals asserted: a static token cannot add a box, a stranger cannot exec a foreign Job, a submit with an unknown login creates no Job. Not covered: step 1 (`fleet auth login`), steps 14 to 16 (the fan-out: `crates/fleet-server/tests/it/login_fanout.rs` and `crates/fleet-cli/tests/it/box_logins.rs` cover them, no run on a live box), step 13 (setup token; unit and spawn tests in ADR-0115 cover its parts, no run on a live box), Kata, Cilium, Anthropic sign-in, k8s scheduling, real systemd. The real `claude auth login` prompt, URL and success output are unverified: the test scripts them with a fake. fleetd reads the owner and group of the logins root as its login access value, because the host passwd and group files cannot name `fleet-login`; the wizard command alone makes the login directory mode 2770, and fleetd refuses a Job on any other mode. No real `fleet-login` group, setgid or `systemd-run` unit runs in this test.

## Readiness review

| Item | Answer |
|---|---|
| Failure modes | No free slot; box stuck `starting` past bound (Kata vsock tail); `failed_start`; enrolment refused; login fails or `auth status` exits 1; login expired later (`auth_failed`, found by the idle sweep, never while a Job runs on it); Job never claimed; shell pairing expiry; egress floor blocks Anthropic hosts; node disk loss loses homes |
| Capacity | 10 slots, one per User, idle pause designed in ADR-0111 and not wired; 2 GB home each; 15 GB scratch each; probe user takes one slot |
| Rollback | `FLEET_BOX_SHELL=off` disables shell and `fleet exec`; disabling self-service add leaves admin create; migrations are additive; Static Boxes keep serving non-login Jobs |
| Signals | Probe success and latency; `managed_box` rows by state and age in `starting`; `box_enrol_audit` refusals; `shell_session` end reasons; Jobs queued with `claude_login` older than N min; `claude_login` rows in `auth_failed` |
| Probe | None while the feature is alpha. From beta: synthetic User, own box and login, every 30 min: box ready, smoke Job succeeds, `fleet exec` echo round trip |
| SLO | None while alpha. From beta, proposed: 99% probe success over 7 days; p95 under 5 min warm; page on 2 consecutive failures or 14x 1 h burn |
