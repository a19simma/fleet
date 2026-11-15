# S4 parity with fleet-ui

Each row F1 to F25 of the parity table in the PoC parity plan (section 1) against the s4 stack: the prerendered SvelteKit SPA in `web/` and the Rust BFF in `src/`. The e2e column links the Playwright test in `tests/e2e/parity.spec.mjs` that drives the row in Chromium against the binary and the fake fleet-server (`examples/fake-fleet.rs`, built on `tests/fake/`). The unit column names the Rust or vitest files that cover the same row below the browser.

Status values:

- **pass (fake)**: the e2e test passes against the fake upstream. Last recorded run: T24 at 008c69c, 28 of 28 tests in 25 s.
- **pending live (L0)**: not yet run against the dev instance. The live smoke is T26 and waits on L0 being deployed.
- **known loss**: s4 cannot match fleet-ui by design.

Run the suite: `npm ci && npx playwright install chromium && npm test` in `tests/e2e`. Global setup builds the debug binary and the fake example with cargo, so `web/build` must exist first (`npm ci && npx vite build` in `web/`).

## Rows

| # | Item | Fake | Live | e2e test | Unit tests |
| --- | --- | --- | --- | --- | --- |
| F1 | `/` 303 to `/jobs` | pass (fake) | pending live (L0) | [F1 / answers 303 to /jobs and the browser lands on the jobs page](tests/e2e/parity.spec.mjs#L23) | `tests/health.rs` |
| F2 | `/healthz` | pass (fake) | pending live (L0) | [F2 /healthz answers 200 ok without an upstream call](tests/e2e/parity.spec.mjs#L33) | `tests/health.rs` |
| F3 | `/readyz` | pass (fake) | pending live (L0) | [F3 /readyz is 200 on any answer but Unavailable and 503 on Unavailable or a slow upstream](tests/e2e/parity.spec.mjs#L41) | `tests/health.rs` |
| F4 | `/tokens` 303 to `/account#tokens` | pass (fake) | pending live (L0) | [F4 /tokens answers 303 to /account#tokens](tests/e2e/parity.spec.mjs#L58) | `tests/health.rs` |
| F5 | Session resolve | pass (fake) | pending live (L0) | [F5 session resolves from the cookie; signed out goes to /login?next=, unavailable shows 503 copy](tests/e2e/parity.spec.mjs#L68) | `tests/session.rs`, `tests/f22.rs`, `web/src/lib/session.test.ts` |
| F6 | `(app)` layout and sidebar | pass (fake) | pending live (L0) | [F6 sidebar shows three groups, the user, a csrf sign-out form, Catalog for admins only](tests/e2e/parity.spec.mjs#L94) | `tests/session.rs`, `web/src/routes/shell.test.ts` |
| F7 | Unported nav links proxied | pass (fake) | pending live (L0) | [F7 unported nav links proxy to the web router with forwarding headers replaced](tests/e2e/parity.spec.mjs#L109) | `tests/proxy.rs` |
| F8 | `/login` | pass (fake) | pending live (L0) | [F8 /login renders the passkey form with passkey.js; signed in goes to /jobs; no-JS POST is 400](tests/e2e/parity.spec.mjs#L126) | `tests/login.rs` |
| F9 | Passkey ceremonies proxied | pass (fake) | pending live (L0) | [F9 passkey ceremonies proxy with Set-Cookie passed through and no CSRF header](tests/e2e/parity.spec.mjs#L150) | `tests/proxy.rs` |
| F10 | Sign out `POST /logout` | pass (fake) | pending live (L0) | [F10 sign out posts the form csrf to the proxied /logout and lands on /login](tests/e2e/parity.spec.mjs#L168) | `tests/proxy.rs` |
| F11 | `/enroll/<code>` proxied | pass (fake) | pending live (L0) | [F11 /enroll/<code> proxies to the web router](tests/e2e/parity.spec.mjs#L185) | `tests/proxy.rs` |
| F12 | `/boxes` | pass (fake) | pending live (L0) | [F12 /boxes lists boxes by status rank then name with the needs-me count](tests/e2e/parity.spec.mjs#L193) | `tests/lists.rs`, `web/src/lib/lists.test.ts`, `web/src/routes/lists.test.ts` |
| F13 | `/jobs` with filters | pass (fake) | pending live (L0) | [F13 /jobs lists jobs and applies status, box, repo and since filters from the URL](tests/e2e/parity.spec.mjs#L209) | `tests/lists.rs`, `web/src/lib/lists.test.ts` |
| F14 | `/jobs/<id>` detail | pass (fake) | pending live (L0) | [F14 /jobs/<id> shows meta, https PR link, transcript and the raw toggle](tests/e2e/parity.spec.mjs#L234) | `tests/job.rs`, `web/src/lib/job.test.ts`, `web/src/routes/jobs.test.ts` |
| F15 | `/jobs/<id>/timing` | pass (fake) | pending live (L0) | [F15 /jobs/<id>/timing shows the summary, command rows and the ?task= log](tests/e2e/parity.spec.mjs#L253) | `tests/timing.rs`, `web/src/lib/timing.test.ts` |
| F16 | Live shell log | pass (fake) | pending live (L0) | [F16 live log streams chunks of a running command and ends](tests/e2e/parity.spec.mjs#L264); [F16 log endpoint refuses a foreign Origin in the browser and never calls upstream](tests/e2e/parity.spec.mjs#L286) | `tests/log.rs`, `src/log.rs`, `web/src/lib/follow.test.ts`, `web/src/lib/log-transport.test.ts` |
| F17 | `/account` lists | pass (fake) | pending live (L0) | [F17 /account lists tokens with state and passkeys](tests/e2e/parity.spec.mjs#L299) | `tests/account.rs`, `web/src/lib/account.test.ts` |
| F18 | Create token | pass (fake) | pending live (L0) | [F18 create token sends csrf, shows the secret once and drops it on Done](tests/e2e/parity.spec.mjs#L325); [F18 csrf endpoint refuses a foreign Origin in the browser with no upstream write](tests/e2e/parity.spec.mjs#L342) | `tests/account_write.rs`, `tests/csrf.rs`, `web/src/lib/account.test.ts` |
| F19 | Revoke token | pass (fake) | pending live (L0) | [F19 revoke token posts with csrf and calls RevokeApiToken](tests/e2e/parity.spec.mjs#L356) | `tests/account_write.rs`, `tests/csrf.rs` |
| F20 | Delete passkey | pass (fake) | pending live (L0) | [F20 delete passkey posts with csrf; only-passkey refusal shows the fixed message](tests/e2e/parity.spec.mjs#L368) | `tests/account_write.rs` |
| F21 | Device code | pass (fake) | pending live (L0) | [F21 device code shows <origin>/enroll/<code> and its minutes once](tests/e2e/parity.spec.mjs#L387) | `tests/account_write.rs` |
| F22 | gRPC error mapping | pass (fake) | pending live (L0) | [F22 gRPC codes map to fixed page copy and never leak upstream text](tests/e2e/parity.spec.mjs#L400) | `tests/f22.rs`, `tests/lists.rs` |
| F23 | Error pages | pass (fake) | pending live (L0) | [F23 unknown routes render the fixed not-found error page](tests/e2e/parity.spec.mjs#L429) | none |
| F24 | Cache headers | pass (fake) | pending live (L0) | [F24 cache headers: shell no-cache, assets immutable, login and api no-store](tests/e2e/parity.spec.mjs#L436) | `tests/cache.rs`, `tests/lookup.rs` |
| F25 | No-JS behaviour | known loss: notice only, notice test pass (fake) | pending live (L0) | [F25 without JavaScript the shell renders the needs-JS notice on app pages and login](tests/e2e/parity.spec.mjs#L458) | `web/src/routes/shell.test.ts` |

One more e2e test sits outside the rows: [CSP control: the violation listener sees an injected inline script](tests/e2e/parity.spec.mjs#L474). It proves the CSP violation listener used by every row fires, so a row with zero violations means something.

## F25 known loss

fleet-ui renders every read page on the server and its forms work without JavaScript. s4 serves one prerendered shell per route and loads the data with JavaScript. With JavaScript off, `/boxes`, `/jobs` and `/account` show the notice `Fleet needs JavaScript in this browser to load this page.` and no rows, and `/login` shows `Passkey sign-in needs JavaScript in this browser.` A no-JS `POST /login` answers 400 (F8). Passkey sign-in needs JavaScript in fleet-ui too, so only the read pages and the account forms lose ground.

## Partial rows

The T24 gate passed every row and listed what the e2e tests leave to the Rust tests or leave open:

- F3: no `DeadlineExceeded` script; the slow upstream case covers the timeout.
- F7: no off-allowlist path.
- F8: the no-JS POST asserts the status only.
- F9: no missing-CSRF-header case.
- F12: the as-of time is not asserted.
- F13: the 100-job cap, archived, the filtered flag, the 200-byte limit and the closed lists stay in `tests/lists.rs`.
- F14: `MAX_PAGES` and the seq guard stay in `tests/job.rs`.
- F15: the six summary fields are not each asserted.
- F18: the label length and plain-text rules stay in `tests/account_write.rs`.
- F19: the id rule and the i64 bound stay in `tests/account_write.rs`.
- The two foreign-Origin tests assert the status only.

## Known differences from fleet-ui

These rows pass, and s4 still differs from fleet-ui in the details below. Each is recorded in `RESULTS.md`.

- F12: ties sort by the byte order of the box name; fleet-ui uses `localeCompare`.
- F13: a filter value outside its closed list, an unknown or repeated key, or an over-long query is 400 with no upstream call; fleet-ui falls back to the default value.
- F14: the transcript goes out as plain lines; the `buildTranscript` pretty entry view is not ported. Lines cap at 256 KiB counted in bytes; fleet-ui counts UTF-16 units.
- F15: an invalid `?task=` is 400; fleet-ui drops it to no selection. The SPA sends the task id raw, never through `encodeURIComponent`.
- F16: the BFF sends a heartbeat frame after 30 s of silence. fleet-ui streams plain text with no heartbeat.
- F25: see above.

Inferred, not part of the design: the live run in T26 reuses the same test names with a stack fixture pointed at the dev instance and skips the steps that script the fake, so rows that need a scripted upstream code (F3 Unavailable, F5 unavailable, F20 only passkey, F22) get their live check from a narrower case or stay fake-only.
