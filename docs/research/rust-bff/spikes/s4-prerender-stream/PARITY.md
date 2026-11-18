# S4 parity with fleet-ui

Each row F1 to F25 of the parity table in the PoC parity plan (section 1) against the s4 stack: the prerendered SvelteKit SPA in `web/` and the Rust BFF in `src/`. The e2e column quotes the title of each Playwright test in `tests/e2e/parity.spec.mjs` that drives the row in Chromium against the binary and the fake fleet-server (`examples/fake-fleet.rs`, built on `tests/fake/`). The unit column names the Rust or vitest files that cover the same row below the browser.

Status values:

- **pass (fake)**: the e2e test passes against the fake upstream. Last recorded full run: 37 of 37 at commit a0b028b.
- **pending live (L0)**: not yet run against the dev instance. The live smoke is T26 and waits on L0 being deployed.
- **known loss**: s4 cannot match fleet-ui by design.
- **not ported**: fleet-ui has it and s4 does not yet. See Open parity gaps.

Run the suite: `npm ci && npx playwright install chromium && npm test` in `tests/e2e`. Global setup builds the debug binary and the fake example with cargo, so `web/build` must exist first (`npm ci && npx vite build` in `web/`).

## Rows

| # | Item | Fake | Live | e2e test titles | Unit tests |
| --- | --- | --- | --- | --- | --- |
| F1 | `/` 303 to `/jobs` | pass (fake) | pending live (L0) | "F1 / answers 303 to /jobs and the browser lands on the jobs page"; "F1 the prerendered /index.html sends the browser on to /jobs" | `tests/health.rs` |
| F2 | `/healthz` | pass (fake) | pending live (L0) | "F2 /healthz answers 200 ok without an upstream call" | `tests/health.rs` |
| F3 | `/readyz` | pass (fake) | pending live (L0) | "F3 /readyz is 200 on any answer but Unavailable and 503 on Unavailable or a slow upstream" | `tests/health.rs` |
| F4 | `/tokens` 303 to `/account#tokens` | pass (fake) | pending live (L0) | "F4 /tokens answers 303 to /account#tokens" | `tests/health.rs` |
| F5 | Session resolve | pass (fake) | pending live (L0) | "F5 session resolves from the cookie; signed out goes to /login?next=, unavailable shows 503 copy" | `tests/session.rs`, `tests/f22.rs`, `web/src/lib/session.test.ts` |
| F6 | `(app)` layout and sidebar | pass (fake) | pending live (L0) | "F6 sidebar shows three groups, the user, a csrf sign-out form, Capabilities for admins only and no Catalog" | `tests/session.rs`, `web/src/routes/shell.test.ts`, `web/src/lib/nav.test.ts` |
| F7 | Unported nav links proxied | pass (fake) | pending live (L0) | "F7 unported nav links proxy to the web router with forwarding headers replaced" | `tests/proxy.rs` |
| F8 | `/login` | pass (fake) | pending live (L0) | "F8 /login renders the passkey form with passkey.js; signed in goes to /jobs; no-JS POST is 400" | `tests/login.rs` |
| F9 | Passkey ceremonies proxied | pass (fake) | pending live (L0) | "F9 passkey ceremonies proxy with Set-Cookie passed through and no CSRF header". `/passkey/add` is out of scope per plan F9. | `tests/proxy.rs` |
| F10 | Sign out `POST /logout` | pass (fake) | pending live (L0) | "F10 sign out posts the form csrf to the proxied /logout and lands on /login" | `tests/proxy.rs` |
| F11 | `/enroll/<code>` proxied | pass (fake) | pending live (L0) | "F11 /enroll/<code> proxies to the web router" | `tests/proxy.rs` |
| F12 | `/boxes` | pass (fake) | pending live (L0) | "F12 /boxes lists boxes by status rank then name with the needs-me count" | `tests/lists.rs`, `web/src/lib/lists.test.ts`, `web/src/routes/lists.test.ts` |
| F13 | `/jobs` with filters | pass (fake) | pending live (L0) | "F13 /jobs lists jobs and applies status, box, repo and since filters from the URL"; "F13 clicking the Archive tab loads the archived list"; "F13 /jobs caps at 100 rows, honours archived and flags filtered; refusals never call upstream" | `tests/lists.rs`, `web/src/lib/lists.test.ts` |
| F14 | `/jobs/<id>` detail | pass (fake) | pending live (L0) | "F14 /jobs/<id> shows meta, https PR link, transcript and the raw toggle"; "F14 transcript paging stops at MAX_PAGES and on a page that does not advance seq"; "F14 pretty mode renders the transcript view built by the BFF" | `tests/job.rs`, `src/transcript.rs`, `web/src/lib/job.test.ts`, `web/src/routes/jobs.test.ts` |
| F15 | `/jobs/<id>/timing` | pass (fake) | pending live (L0) | "F15 /jobs/<id>/timing shows the summary, command rows and the ?task= log" | `tests/timing.rs`, `web/src/lib/timing.test.ts` |
| F16 | Live shell log | pass (fake) | pending live (L0) | "F16 live log streams chunks of a running command and ends"; "F16 log endpoint refuses a foreign Origin in the browser and never calls upstream". The heartbeat is fixed at 30 s: the binary refuses `--heartbeat-ms` as an unknown flag, and `tests/log.rs` shrinks it through `LogLimits::with_heartbeat`. | `tests/log.rs`, `src/log.rs`, `src/config.rs`, `web/src/lib/follow.test.ts`, `web/src/lib/log-transport.test.ts` |
| F17 | `/account` lists | pass (fake) | pending live (L0) | "F17 /account lists tokens with state and passkeys" | `tests/account.rs`, `web/src/lib/account.test.ts` |
| F18 | Create token | pass (fake) | pending live (L0) | "F18 create token sends csrf, shows the secret once and drops it on Done"; "F18 csrf endpoint refuses a foreign Origin in the browser with no upstream write"; "F18 label is trimmed, 1 to 64 chars and plain text; refusals never call upstream"; "F9 /api writes without the x-csrf-token header are refused before any upstream call" | `tests/account_write.rs`, `tests/csrf.rs`, `web/src/lib/account.test.ts` |
| F19 | Revoke token | pass (fake) | pending live (L0) | "F19 revoke token posts with csrf and calls RevokeApiToken"; "F19 revoke id must match ^[1-9][0-9]{0,18}$ within i64; refusals never call upstream"; "F9 /api writes without the x-csrf-token header are refused before any upstream call" | `tests/account_write.rs`, `tests/csrf.rs` |
| F20 | Delete passkey | pass (fake) | pending live (L0) | "F20 delete passkey posts with csrf; only-passkey refusal shows the fixed message" | `tests/account_write.rs` |
| F21 | Device code | pass (fake) | pending live (L0) | "F21 device code shows <origin>/enroll/<code> and its minutes once" | `tests/account_write.rs` |
| F22 | gRPC error mapping | pass (fake) | pending live (L0) | "F22 gRPC codes map to fixed page copy and never leak upstream text" | `tests/f22.rs`, `tests/lists.rs` |
| F23 | Error pages | pass (fake) | pending live (L0) | "F23 unknown routes answer 404 and render the fixed not-found error page"; "F23 a 500 on a job read renders the (app) error page inside the shell" | none |
| F24 | Cache headers | pass (fake) | pending live (L0) | "F24 cache headers: shell no-cache, assets immutable, login and api no-store" | `tests/cache.rs`, `tests/lookup.rs` |
| F25 | No-JS behaviour | known loss | pending live (L0) | "F25 without JavaScript the shell renders the needs-JS notice on app pages and login" | `web/src/routes/shell.test.ts`, `web/src/csp.test.ts` |

One more e2e test sits outside the rows: "CSP control: the violation listener sees an injected inline script". It proves the CSP violation listener used by every row fires, so a row with zero violations means something.

## F25 known loss

The F25 e2e test passes against the fake. It checks the notice; the loss is the missing rows behind it. `web/src/csp.test.ts` checks that the built fallback shell carries the needs-JS notice with the shared copy.

fleet-ui renders every read page on the server and its forms work without JavaScript. s4 serves one prerendered shell per route and loads the data with JavaScript. With JavaScript off, `/boxes`, `/jobs` and `/account` show the notice `Fleet needs JavaScript in this browser to load this page.` and no rows, and `/login` shows `Passkey sign-in needs JavaScript in this browser.` A no-JS `POST /login` answers 400 (F8). Passkey sign-in needs JavaScript in fleet-ui too, so only the read pages and the account forms lose ground.

## Deeper row assertions (T31)

The T24 gate listed eleven partial rows. T31 closed each in the browser suite:

- F3: a `DeadlineExceeded` reply is 503 and an `Internal` reply is 200; the slow upstream answers 503 between 1 s and 20 s; a cookie on `/readyz` is never forwarded.
- F7: an off-allowlist root (`/settings`) gets the shell with status 404, an unknown ceremony path is 405 `Allow: GET,HEAD`, a hostile path is 400 `Bad request`, and the web router records none of them.
- F8: the no-JS `POST /login` asserts the 400 status and the fixed body.
- F9: a new test sends an `/api` write without `x-csrf-token` and gets 403 with the fixed forbidden body before any upstream call. It guards the F18 and F19 writes and is listed under those rows.
- F12: the `asOfMs` value from upstream reaches `/api/boxes` unchanged.
- F13: a new test covers the 100-row cap note, `archived`, the `filtered` flag and the closed-list and 200-byte refusals, each with no upstream call.
- F14: a new test stops paging at `MAX_PAGES` and on a page whose last seq does not advance, and marks the transcript cut.
- F15: all six summary labels and values are asserted, and `/api/jobs/42/timing` returns the scripted summary unchanged.
- F18: a new test covers trimming, the 1 to 64 character bound and the plain-text rule, with no upstream call on a refusal.
- F19: a new test covers the `^[1-9][0-9]{0,18}$` rule and the i64 bound, with no upstream call on a refusal.
- F16 and F18 foreign-Origin tests assert the fixed forbidden body, the Origin header sent, and no upstream stream or write.

Closed in T43: the F3 `DeadlineExceeded` step asserts one `GetSession` call; the F9 ceremony check has a positive control that sends `x-csrf-token` and sees it forwarded, and the F9 `/api` write check has one that sends it and gets 200 with one `CreateApiToken`; the F14 test reads `MAX_PAGES` from `src/job.rs`. New e2e tests cover the F14 pretty view, an F23 500 on the `(app)` error page, the F1 `/index.html` redirect to `/jobs` and a click on the F13 Archive tab.

## Open parity gaps

- F9 and F17: fleet-ui shows an Add passkey button that runs the `/passkey/add/{start,finish}` ceremony. Plan F9 puts it out of scope: s4 does not port the button, and `/passkey/add` stays off the proxy allowlist, so a direct request gets the shell with status 404.

## Known differences from fleet-ui

These rows pass, and s4 still differs from fleet-ui in the details below. Each is recorded in `RESULTS.md`.

- F12: ties sort by the byte order of the box name; fleet-ui uses `localeCompare`.
- F13: a filter value outside its closed list, an unknown or repeated key, or an over-long query is 400 with no upstream call; fleet-ui falls back to the default value.
- F14: `src/transcript.rs` ports `buildTranscript`; the endpoint returns the built entries, the raw text, the cut flag and text, and the failure entry id. Caps count bytes (256 KiB raw, 160-byte titles, 16 KiB bodies); fleet-ui counts UTF-16 units. Every title is cut at its first line break (LF, CR, NEL, U+2028, U+2029) and has control characters replaced. A line with a lone surrogate escape or JSON nested deeper than 128 levels shows as a Raw entry. The cut notice states only the cut and no longer points at Raw mode.
- F15: an invalid `?task=` is 400; fleet-ui drops it to no selection. The SPA sends the task id raw, never through `encodeURIComponent`.
- F16: the BFF sends a heartbeat frame after 30 s of silence. fleet-ui streams plain text with no heartbeat. No flag or request field changes the interval.
- F25: see above.
- F6: fleet-server has no catalog page, so the sidebar has no Catalog link and `/catalog` is off the proxy allowlist. fleet-server's only capabilities page is the admin-gated `/users/{user_id}/capabilities`, so Capabilities shows for admins only and links to the signed-in user's own page; `GET /api/session` carries that id as the decimal string `user.id` (T50).

Inferred, not part of the design: the live run in T26 reuses the same test names with a stack fixture pointed at the dev instance and skips the steps that script the fake, so rows that need a scripted upstream code (F3 Unavailable, F5 unavailable, F20 only passkey, F22) get their live check from a narrower case or stay fake-only.
