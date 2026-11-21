# Journey: set up a box and run a Job in it

Status: draft, awaiting the owner's confirmation before the journey test is written. Stage: alpha (docs/features.md).

- **User**: a signed-up fleet User with no box and a Claude Pro or Max account.
- **Critical**: yes. Failure stops the product for every User on Managed Boxes. The feature is alpha, so no probe and no SLO run yet. They start when the feature reaches beta (see Readiness review).
- **Features spanned**: managed-boxes (self-service add), claude-logins, box-shell, job routing, `fleet exec`, environments (optional step).
- **Journey test**: `crates/fleetd/tests/journey_box_setup.rs::box_setup_and_run_job`.

## Steps

| # | User does | User sees |
|---|---|---|
| 1 | Installs the CLI, runs `fleet auth login`, signs in with their passkey in the browser (ADR-0097), then runs `fleet auth status` | `fleet auth login` prints a verification URL and a code and ends with "signed in"; `fleet auth status` prints the username |
| 2 | Runs `fleet box setup` | "no box yet, adding one", then "box sbx-N starting", then "box sbx-N ready" |
| 3 | Names a login when asked, e.g. `personal` | "starting Claude sign-in in your box"; the wizard starts `claude` in the Box shell and the `claude` login prompt shows a URL |
| 4 | Opens the URL in their own browser, signs in on Anthropic's page, pastes the code into the shell | `claude` reports success; wizard prints "login personal ready (1 of 5)" |
| 5 | Sees the Git and secrets step, which changes nothing | "git access and secrets: skipped, add later with: fleet repo add <url>, fleet env --help" |
| 6 | Lets the wizard run the smoke Job on the first runnable registered repository (or `--repo <url>`) | "smoke job <id> queued", "running in sbx-N with login personal", "succeeded" and the Job's last progress line; with no repository "smoke job skipped: no repository, add one with: fleet repo add <url>, then re-run" |
| 7 | Submits a Job: `fleet submit --repo <url> --login personal --no-pr "<prompt>"` | Job id; `fleet watch <id>` ends with "succeeded" |
| 8 | Runs `fleet exec` while the Job runs | Picker lists `sbx-N (home)` and the Job row (id, repo, login, age); choosing the Job opens a shell whose `pwd` is the Job workdir |
| 9 | Runs `fleet box setup` again and answers n to "add another Claude login?" | "box sbx-N ok", "logins ok (1 of 5)"; nothing is created except a new smoke Job (none with `--no-smoke`) |

## Journey test

Stand-in: in-process fleet-server on real Postgres, `FakePlatform` in place of Kubernetes, real fleetd in managed mode enrolling with a test-signed projected token, fake `claude` (scripted `auth login`, `auth status`, `-p`), local PTY, shell unit through the launcher seam (real systemd under `it:linux`). Asserts every "User sees" row, step 9 asserts zero mutating RPCs. Not covered: Kata, Cilium, Anthropic sign-in, k8s scheduling.

## Readiness review

| Item | Answer |
|---|---|
| Failure modes | No free slot; box stuck `starting` past bound (Kata vsock tail); `failed_start`; enrolment refused; login fails or `auth status` exits 1; login expired later (`auth_failed`); Job never claimed; shell pairing expiry; egress floor blocks Anthropic hosts; node disk loss loses homes |
| Capacity | 10 slots, one per User, no scale to zero yet; 2 GB home each; 8 GB scratch each; probe user takes one slot |
| Rollback | `FLEET_BOX_SHELL=off` disables shell and `fleet exec`; disabling self-service add leaves admin create; migrations are additive; Static Boxes keep serving non-login Jobs |
| Signals | Probe success and latency; `managed_box` rows by state and age in `starting`; `box_enrol_audit` refusals; `shell_session` end reasons; Jobs queued with `claude_login` older than N min; `claude_login` rows in `auth_failed` |
| Probe | None while the feature is alpha. From beta: synthetic User, own box and login, every 30 min: box ready, smoke Job succeeds, `fleet exec` echo round trip |
| SLO | None while alpha. From beta, proposed: 99% probe success over 7 days; p95 under 5 min warm; page on 2 consecutive failures or 14x 1 h burn |
