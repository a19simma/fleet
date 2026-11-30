# Asks on a phone: readiness

Assessed 2026-11-25 on branch `docs/asks-phone-readiness`, from the source tree. Nothing here ran on a live instance or a phone. ADR-0104 said "nothing of the client is built" on 2026-11-22. That sentence is out of date: the client is built and tested against fixtures. What is missing is the link between the client and the server.

## Verdict

A phone shows the swipe UI today only on fixture data. It cannot show a real Ask. Gap 1 (the gRPC ask source) is closed in code but unrun against a live server. Gap 2 (box config) blocks a real Job from raising one.

## The path, hop by hop

| # | Hop | State | Evidence |
|---|---|---|---|
| 1 | Box enables the channel | Off by default. The sandbox image and `install.sh` do not set it. | `crates/fleetd/src/config.rs:314`, `deploy/sandbox/image/Dockerfile:43`, `deploy/box/install.sh:175` |
| 2 | fleetd registers an Ask service and a gate for each Job | Built and wired. Needs `ask_enabled` and `agent_launcher = "systemd"`; the sandbox image and a new box config set both. | `crates/fleetd/src/jobs.rs:560`, `crates/fleetd/src/jobs.rs:1050`, `crates/fleetd/src/jobs.rs:1099` |
| 3 | Runner injects `fleetd ask-mcp` and the ask protocol text for a Job with a gate | Built and wired. Tools are `ask_decision`, `submit_plan`, `ask_wait`. | `crates/fleetd/src/runner.rs:1484`, `crates/fleetd/src/runner.rs:2631`, `crates/fleetd/src/runner.rs:2694`, `crates/fleetd/src/ask_mcp.rs:134` |
| 4 | Job reports `AWAITING_INPUT` and its wall-clock timeout pauses | Built | `crates/fleetd/src/ask.rs:214`, `crates/fleetd/src/runner.rs:258` |
| 5 | fleetd sends `SubmitAsk` and long-polls `PollAsk` with the box token | Built. Covered by fake-backend tests. Not run against a real server. | `crates/fleetd/tests/it/ask.rs:274` |
| 6 | Server stores the Ask (migration 0068) and validates the spec | Built | `crates/fleet-server/src/service/ask.rs:166`, `crates/fleet-server/migrations/0068_asks.sql` |
| 7 | Phone lists Asks | UI page is built. Its data source is a stub (gap 1). | `ui/src/routes/(app)/decisions/+page.server.ts:13`, `ui/src/lib/server/asks/source.ts:23` |
| 8 | Gesture answers; the UI holds the answer 6 s locally, so Undo is a local cancel, then sends it | Built | `ui/src/lib/asks/review.svelte.ts:7`, `ui/src/lib/asks/review.svelte.ts:292`, `ui/src/lib/server/asks/answer.ts:28` |
| 9 | Server records the outcome with a 6 s hold before `PollAsk` returns it | Built | `crates/fleet-server/src/ask.rs:25`, `crates/fleet-server/src/ask.rs:710`, `crates/fleet-server/src/service/ask.rs:322` |
| 10 | Job reads the outcome and continues | Built, as hop 5 | `crates/fleetd/src/ask_mcp.rs:281` |
| 11 | Reaper expires and cancels stale Asks | Built | `crates/fleet-server/src/reaper.rs:59`, `crates/fleet-server/src/ask.rs:939` |

The 6 s window runs twice, once in the browser (`UNDO_MS`) and once in the server (`UNDO_WINDOW_S`). A phone answer therefore reaches the Job about 12 s after the swipe. Inferred, not part of the design: this doubling is unintended, since ADR-0101 names only the server hold and the server has no revoke RPC.

The end-to-end test across both halves is not written (`docs/journeys/asks/answer-from-phone.md`). The server half is `crates/fleet-server/tests/it/ask_rpc.rs`, the fleetd half is `crates/fleetd/tests/it/ask.rs`.

## What is built and what is stubbed

| Piece | State | Evidence |
|---|---|---|
| Route group | The ADR names `ui/src/routes/(app)/asks/`. The pages live under `decisions/`. `asks/` holds only the image proxy route. | `ui/src/routes/(app)/decisions/review/+page.svelte`, `ui/src/routes/(app)/asks/[id]/v/[n]/img/[hash]/+server.ts` |
| Inbox, review stack, plan card, steer, reroll, reject sheets, undo toast, no-JS form | Built, with unit and Playwright tests on fixtures | `ui/src/lib/components/ReviewStack.svelte`, `ui/src/lib/components/PlainAnswer.svelte`, `ui/tests/e2e/asks.test.ts` |
| Ask source | Interface, fixture and gRPC adapter. `hooks.server.ts` installs the adapter, or the fixture when `FLEET_ASK_FIXTURES=1`. Tested against fakes, not a live server. | `ui/src/lib/server/asks/grpc.ts`, `ui/src/lib/server/asks/map.ts`, `ui/src/hooks.server.ts` |
| Generated client | `ask_pb.ts` is generated into `ui/src/lib/gen/fleet/v1/` and `FleetClients` has `asks`. | `ui/src/lib/server/rpc.ts`, `crates/fleet-proto/proto/fleet/v1/ask.proto:22` |
| Manifest, service worker, offline shell | Built. Manifest start URL is `/decisions`. | `ui/src/routes/manifest.webmanifest/+server.ts:7`, `ui/src/service-worker/index.ts:1` |
| Push, client half | Toggle, subscribe and service worker `push` handler exist. Hidden unless `FLEET_PUSH_ENABLED=1`. | `ui/src/lib/push.ts:31`, `ui/src/service-worker/index.ts:47`, `ui/src/env.ts:31` |
| Push, server half | Built, off until `FLEET_VAPID_PRIVATE_KEY` is set (ADR-0129): `push_subscription`, `FleetPush`, the sender and the `SubmitAsk` trigger. The register callback posts to `/decisions/push`. Postgres tests not run in the sandbox. No push has reached a device. | `crates/fleet-server/src/push.rs`, `crates/fleet-server/src/service/push.rs`, `ui/src/routes/(app)/decisions/push/+server.ts` |
| `ReopenAsk` | `UNIMPLEMENTED` | `crates/fleet-server/src/service/ask.rs:358` |
| Ask images | Refused while `IMAGES_ENABLED` is false | `crates/fleet-server/src/service/ask.rs:365` |
| CLI `fleet ask list`, `show`, `answer` | Built. Needs a per-user API token; the shared client token is refused. Validates the answer with `fleet_core::ask` before sending and never sends `expired`. | `crates/fleet-cli/src/ask.rs`, `crates/fleet-cli/tests/it/ask.rs` |
| Shell path for an agent with no MCP | Built: `fleetd ask submit --kind decision\|plan --spec @file\|-` prints the ask id; `fleetd ask wait <ask_id> [--timeout S]` long polls at most 25 s and exits 0 on an answer, 75 while pending, 3 on expiry, 4 on cancel, 1 on a failure. The ask protocol text names both. | `crates/fleetd/src/ask_cli.rs`, `crates/fleetd/tests/it/ask.rs` |
| Plan hook path | Not built (ADR-0102) | `docs/adr/0102-ask-job-channel.md` |

### Unmerged worktrees

`git worktree list` names branches `ui/c1` to `ui/c4` and `ui/d1` in worktrees `ui-c1` to `ui-c4` and `ui-d1` under the maintainer's `.worktrees/fleet` directory, all marked prunable and at commit `8c493c79`. This sandbox cannot see that directory, so the uncommitted diffs were not read. What each adds is unknown. Read them on the maintainer's machine before treating any UI gap below as open.

## Gaps, ordered by what blocks a first phone test

| # | Gap | Blocks | Evidence | Size |
|---|---|---|---|---|
| 1 | Closed in code: `ask_pb.ts`, `asks` in `FleetClients`, and `grpcAskSource` with a mapper from `AskSummary` and `AskVersion` JSON to the UI `Ask`. Children pair with the newest version's open decisions by order. History is every older version. The adapter never emits `superseded`, since the server returns only the newest version. A child's outcome and a job's name are not on the wire: the card shows the job id as its name. Unrun against a live server. | Nothing | `ui/src/lib/server/asks/grpc.ts`, `ui/src/lib/server/asks/map.ts`, `ui/src/lib/server/rpc.ts:10` | Built. |
| 2 | Fixed in the files: `ask_enabled = true` is in the sandbox image config and in a new `install.sh` config. An existing box config keeps its value, and a running box takes the image change only with a new image pin. | A real Job raising an Ask | `deploy/sandbox/image/Dockerfile:80`, `deploy/box/install.sh:176` | Needs the new image pin to take effect. |
| 3 | Fixed: `fleet ask list`, `fleet ask show` and `fleet ask answer` list and answer a real Ask from a terminal. Hops 5 to 10 can be checked without the UI. | Verifying the server half without a phone | `crates/fleet-cli/src/ask.rs` | Done. |
| 4 | `viewport-fit=cover` missing, so every `env(safe-area-inset-*)` is 0 on iPhone and the home indicator covers the action bar. | A usable phone layout | `ui/src/app.html:5`, `ui/src/lib/components/ActionBar.svelte:16` | Fixed in this lane. |
| 5 | Manifest lists only an SVG icon and the page has no `apple-touch-icon`. iOS ignores the SVG, so the installed app has no icon. Web Push on iOS needs the installed app. | Install and push | `ui/src/routes/manifest.webmanifest/+server.ts:9` | PNG assets plus a link tag. Needs image files. Not fixed. |
| 6 | The gestures differ from ADR-0104. Up opens details, never steer. Left rejects a decision and opens reroll on a plan, and skip is key `s` or swipe down. Down defers. The card has `axes: 'x'`, so the main card has no vertical gesture. The ADR or the code must change. | Matching the spec | `ui/src/lib/components/ReviewStack.svelte:226`, `ui/src/lib/components/ReviewStack.svelte:234`, `ui/src/lib/components/ReviewStack.svelte:393` | Product decision. |
| 7 | iOS fights the swipe: no `user-select: none` or `-webkit-touch-callout: none` on the card, no left-edge guard for the back gesture, pointer capture only after the axis locks. | Swipe reliability on a real iPhone | `ui/src/app.css:131`, `ui/src/lib/asks/swipe.ts:38`, `ui/src/lib/asks/swipe.ts:54` | Needs a device to tune. |
| 8 | Steer textarea is 14 px, so iOS zooms the page on focus. | Steer sheet | `ui/src/lib/components/SteerSheet.svelte:40` | Small. Needs a device check. |
| 9 | Push needs a server: table, VAPID key, sender, a subscribe route. | Push | `crates/fleet-server/src/push.rs` | Fixed in code by ADR-0129. Needs the operator's VAPID secret and a test on a real device. |
| 10 | Defer has a button only on the image bars. The normal decision bar has no Defer button, and no bar has a Skip button. ADR-0104 requires a button for each gesture. | Accessibility | `ui/src/lib/components/ReviewStack.svelte:308` | Small. Needs the gesture decision (gap 6) first. |
| 11 | No end-to-end test across UI, server and fleetd. | Confidence | `docs/journeys/asks/answer-from-phone.md` | Follows gap 1. |
| 12 | Stale text: `crates/fleetd/src/config.rs` said "Nothing reads it until the asks lane lands" (rewritten), and ADR-0104 names a route group (`asks/`) that holds only the image route. The ADR status line and README row are corrected in this lane. | Trust in the docs | `crates/fleetd/src/config.rs:312`, `docs/adr/0104-ask-phone-client-and-push.md:3` | Docs only. |

The route group wording in ADR-0104 and the rustdoc at `config.rs:312` are left for the lane that closes gap 1.

## What the maintainer needs to try it on a phone

These facts come from the designer audit of the code and a research pass that could not fetch any primary page. The iOS claims below are unverified. Open the WebKit posts ("Meet Web Push", "Web Push for Web Apps on iOS and iPadOS") and Apple's "Sending web push notifications" before relying on them.

- **Hosting.** The UI is the SvelteKit app built by `Dockerfile.fleet-ui`. It proxies unported paths and the passkey ceremony to fleet-server. The phone must reach the dev server's public URL (`FLEET_SERVER_URL` in `fnox.toml`) over HTTPS. Whether the UI deployment is live there and which environment it carries is set in the homelab repo, which this lane cannot read.
- **Fixture mode.** `FLEET_ASK_FIXTURES=1` on the UI deployment serves the fixtures (`ui/src/hooks.server.ts:20`). This is the only way to feel the gestures before gap 1 closes. The fixtures are per user and live in memory, and answers change nothing on the server.
- **Sign-in.** The passkey session. On iOS the installed app has its own cookie jar (unverified), so open the app from the Home Screen and sign in inside it. A session made in Safari does not carry over. The passkey itself may come from iCloud Keychain. Whether a Safari-made passkey works in the installed app is unverified.
- **Install.** Safari, Share, Add to Home Screen. iOS 16.4 or later (unverified). Gap 5 means the icon is blank.
- **Push.** Built by gap 9 (ADR-0129) and off until the operator sets the VAPID secret. Even then it needs the installed app, a tap on the toggle (the permission prompt needs a gesture), and a `push` handler that always shows a notification, which the service worker does.
- **Service worker.** `/service-worker.js` is on the ported path list (`ui/src/lib/server/proxy.ts:26`). It caches the shell by build version.

## Steps to raise a test Ask from a real Job and answer it

These work only after gaps 1 and 2 close. Each step names a real route or command.

1. On a box built from the new image, `ask_enabled = true` is already set. On any other box, set it in `/etc/fleetd/config.toml` and restart `fleetd`. The box needs `agent_launcher = "systemd"`.
2. Submit a Job as the user who owns the box token (the box claims only that user's Jobs):
   `fleet submit --repo <owner/name> --base main "Call ask_decision with the question 'Which colour?' and options red and blue, then print the answer and stop."`
   `fleet submit` prints the job id.
3. `fleet watch <job id>`. While the Ask is open the phase is `AWAITING_INPUT`.
4. On the phone, open `/decisions`. The inbox lists the Ask. Tap it, or open `/decisions/<ask id>`, which redirects to `/decisions/review?focus=<ask id>`.
5. Swipe right to pick the recommended option, or press the Accept button. An undo toast runs for 6 s.
6. After the UI hold and the server hold (`UNDO_WINDOW_S`, 6 s), `fleet watch <job id>` shows the phase leave `AWAITING_INPUT` and the Job prints the answer.
7. `fleet logs <job id>` shows the outcome text the Job received.

No-JS check: `/decisions/review` accepts the same `answer` form action without script (`ui/src/routes/(app)/decisions/review/+page.server.ts:37`).

## Using fleet to develop fleet

What already blocks running a fleet lane on this repo, from the source tree. None of it ran on a live box.

| Area | State | Evidence |
|---|---|---|
| Rust Profile | A Profile carries a `[mise]` tool list. `rust` and `cargo-nextest` are registry tools with exact pins. No stored Rust Profile for this repo exists in the tree. The Rust probe lane owns it. | `docs/adr/0124-rust-toolchain-in-the-box.md:3` |
| `fleet submit --profile` | The single-job `submit` has no profile flag. Only `fleet batch submit --profiles` reaches a Profile. The Rust probe lane owns this. | `crates/fleet-cli/src/lib.rs:130`, `crates/fleet-cli/src/lib.rs:343` |
| Box image | ADR-0124 slice 1 is "built and wired, not run on a live box". The base image gains `gcc`, `libc6-dev`, `pkg-config` and `mold`, which needs an `image-base.yml` build and `pin-base-image.sh` before the box image carries them. Whether the pinned 0.6.19 image has them is unverified here. | `docs/adr/0124-rust-toolchain-in-the-box.md:3`, `deploy/sandbox/image/base.Dockerfile` |
| Egress | The box config allows crates.io, `static.rust-lang.org` and GitHub hosts. | `deploy/box/config.toml:1` |
| Resources | A hosted box has 2 cores. A cold `cargo` build time is unmeasured. Bash timeouts are 30 and 60 minutes for Jobs with `rust`. | `docs/decisions.md:1238` |
| Quota | 11 pods, 15 GiB scratch each, 190Gi scratch quota. The draft quota file carries 190Gi. Homelab applies it. | `deploy/boxes/resourcequota.yaml:11` |
| Login pool | Jobs run under a Claude login. Without `--login` the server picks the ready login with the fewest queued and running Jobs. A login has a per-login cap and a backoff after a limit hit. The `fleet` command and web control for `SetLoginCap` are not built. A login needs a live `claude auth` state, which the idle check and mid-job refresh try to keep (ADR-0100, ADR-0123). | `crates/fleet-cli/src/lib.rs:160`, `docs/adr/0116-per-login-job-cap.md:3` |
| Job submit path | `fleet submit --repo --base` runs a Job on the user's own box. Several boxes need `--box`. The Job token binding means the box token must belong to the submitting user. | `CLAUDE.md` (Static sandbox box), commit `2011de0f` |
| Verify inside the Job | The repo verify needs `DATABASE_URL` on Postgres 17 for server tests and `mise run css:check`. No Postgres is provided in a box. | `CLAUDE.md` (Verify) |
| Asks for the lane | A lane that wants to ask its owner needs gaps 1 and 2 first. | this document |

A lane can run today only as a plain `fleet submit` Job with no Rust toolchain, which cannot build this workspace. The first blocker is the Rust Profile plus `submit --profile`, then a live-box run of ADR-0124 slice 1.

## Unverified

- Every iOS behaviour above: install requirement, cookie jar separation, passkey use in the installed app, service worker and push delivery. The research pass read search summaries only.
- Whether a publicly valid certificate is needed for push on iOS. No source was found.
- The three unmerged `ui/c*` and `ui/d1` worktrees.
- Any live behaviour of the dev server, the UI deployment or the box image.
