# S4 results: prerendered SvelteKit shell and Rust BFF

S4 serves a prerendered SvelteKit SPA from an axum binary that also acts as a BFF: it calls fleet-server over gRPC with a tonic client (h2c) and proxies the fleet-server web router. `PARITY.md` maps each parity row F1 to F25 to its test and status.

## Current suite

- Playwright, `tests/e2e`: `npm ci && npx playwright install chromium && npm test`. Global setup builds the debug binary and the `fake-fleet` example; each test starts the binary against the fake fleet-server (tonic upstream plus a recording web router). 33 tests: one per F row, a second test for F9, F13, F14, F18 and F19 with the deeper assertions listed in `PARITY.md`, two foreign-Origin tests (F16, F18) and a CSP control. Last recorded run (T31, ae9d543): 33 of 33 pass in about 30 s. Teardown greps every child log for the planted session id and CSRF token, with a planted sentinel as positive control.
- Rust: `mise exec protoc@36.0 -- cargo test`, 280 tests at ae9d543 (T29, T31).
- Web: `npx vitest run` in `web/`, 214 tests at ae9d543 (T30).

The live run against the dev instance is pending live (L0): T26 runs it once L0 is deployed.

## First run (V1 to V8)

V1 to V8 record the first spike run, before the parity work. That run used a Node driver in `tests/e2e` (9 tests, 9 pass), which T24 replaced with the Playwright suite above. It also served demo routes that the parity plan removed because fleet-ui has no counterpart: an echo socket route, a JSON user route under `/api` and two demo pages. All four answer 404 now (`removed_routes_are_404` in `tests/lookup.rs`). The rows below say "demo pages" for the two pages and name the current check that replaces each row.

| V | Result | Label | Current check |
| --- | --- | --- | --- |
| V1 | A JS-off context rendered the shell header and nav. On the user demo page, JS off showed a placeholder and JS on showed the fetched user. | verified, first run | F25 e2e test. |
| V2 | Zero console errors or warnings and no `pageerror` on `/` and both demo pages; hydration filled the demo pages. Svelte production builds strip the mismatch warning, so no deliberate-mismatch control was run. | verified, first run | The e2e `guard` fixture fails any test that uses `page` on a console error, page error or CSP violation; see the V2 history below. |
| V3 | `/` 200 (index); a demo page 200 with its own HTML file; `/no/such/route` 200 with the `200.html` body; `/missing.js` 404. | verified, first run | `/` is now 303 to `/jobs` (F1); fallback rules in `tests/lookup.rs`. |
| V4 | Immutable entry asset `public, max-age=31536000, immutable`; HTML pages and `200.html` `no-cache` with the meta policy plus `frame-ancestors 'none'`; the JSON route `no-store`. | verified, first run | F24 e2e test and `tests/cache.rs`. |
| V5 | Zero `securitypolicyviolation` events and zero console errors or warnings on `/` and both demo pages. The CSP carries `style-src-attr 'unsafe-hashes' 'sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo='`, no `unsafe-inline`. The hash is the sha256 of the `div#svelte-announcer` style attribute read from the DOM: `position: absolute; left: 0; top: 0; clip: rect(0 0 0 0); clip-path: inset(50%); overflow: hidden; white-space: nowrap; width: 1px; height: 1px`. | verified, first run | Controls: a different inline style attribute set by a page script (`color: rgb(255, 0, 0)`) fired `style-src-attr` violations and did not apply; an injected inline script produced `script-src-elem` violations and did not run; a `default-src 'none'` header produced script violations and blocked hydration (`#user` stayed `loading`). | The CSP control e2e test now proves the listener fires. |
| V6 | The stream demo page showed `heartbeat:1` to `heartbeat:4` at a 200 ms interval. An in-page `fetch` with `count: 3` got `tick`, `tick`, `tick`, `heartbeat`. | verified, first run | T36 removed `/s4.v1.StreamService/Watch`: it had no ui counterpart (parity spec section 1). Every method on that path is now 404 (`retired_watch_path_is_404` in `tests/log.rs`). The F16 log stream has its own heartbeat tests in `tests/log.rs`. |
| V7 | Heartbeat survival through a local Node proxy that modelled a gateway idle timeout. T24 deleted that proxy, so the numbers cannot be rerun and are no evidence for the current code. | superseded, unverified | The gateway idle timeout is unverified. T26 checks the 30 s heartbeat against the dev instance: pending live (L0). |
| V8 | Origin and cookie checks on the echo socket handshake. | route removed | None; the F16 Origin and cookie gate in `tests/log.rs` covers the stream that remains. |

### V2 history

Before the fix each hydrated page logged the same `error` twice (`Applying inline style violates the following Content Security Policy directive 'default-src 'self''`, hash `sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo=`). Two sources: the `app.html` wrapper `<div style="display: contents">` (removed, `<div id="shell">` now) and the SvelteKit `div#svelte-announcer`, which `node_modules/@sveltejs/kit/src/runtime/components/root.svelte` renders after mount with an inline `style`. The fix is the `style-src-attr` directive above. It is set in the `csp.directives` of `web/vite.config.js`, which SvelteKit 3.2.0 accepts. SvelteKit writes it into the page `<meta>` policy and the server header mirrors the meta policy, so both agree and neither permits `unsafe-inline`. Test: `html_csp_permits_announcer_style_hash_without_unsafe_inline` in `tests/lookup.rs`.

### Request-driven stream parameters

T36 removed the `Watch` demo stream, its `s4.v1` proto and `tests/stream.rs`. It had no auth, no cap and no end when `duration_ms` was 0 (review SEC-001). The heartbeat default now lives in `LogLimits` (`HEARTBEAT_MS`, 30 s); the binary refuses `--heartbeat-ms` as an unknown flag and reads no environment variables.

## Pinned versions

Rust (`Cargo.lock`): axum 0.8.9, rust-embed 8.14.0, tokio 1.54.1, connectrpc 0.9.1, connectrpc-build 0.9.0, buffa 0.9.1, buffa-types 0.9.1, tonic 0.14.9, tonic-prost 0.14.9, tonic-prost-build 0.14.9, prost 0.14.6, hyper 1.12.0, hyper-util 0.1.21, futures 0.3.34, serde 1.0.229, serde_json 1.0.154, http-body-util 0.1.5, tower 0.5.3, url 2.5.8, sha2 0.10.9, base64 0.22.1. Build needs `protoc` (run as `mise exec protoc@36.0 -- cargo build --release`).

npm, `web/package-lock.json`: @sveltejs/kit 3.2.0, @sveltejs/adapter-static 4.0.1, @sveltejs/vite-plugin-svelte 7.3.1, svelte 5.57.3, vite 8.3.8, @connectrpc/connect 2.3.0, @connectrpc/connect-web 2.3.0, @bufbuild/protobuf 2.17.0, @bufbuild/protoc-gen-es 2.17.0, tailwindcss 4.3.5, @tailwindcss/vite 4.3.5, vitest 5.1.0.

npm, `tests/e2e/package-lock.json`: @playwright/test 1.65.1. Browser: Chromium headless shell 159.0.8154.6 (Playwright chromium-headless-shell v1255). Node v24.19.0.

## Binary size and build time

First run figures:

| Spike | Binary | Clean release build |
| --- | --- | --- |
| s4-prerender-stream | 4,986,736 B | 12.4 s |
| s1-embed | 1,703,504 B | 5.7 s |

The release binary rebuilt for this run is 4,986,736 B (same size); that rebuild took 11.8 s.

## Mutation summary

44 mutants: 40 of the lookup, header and CSP code in `src/lib.rs` and 4 of the `style-src-attr` line in `web/vite.config.js`. 42 killed first time, 2 survivors (`resolve:trim leading slash`, `resolve:trailing-slash branch off`), both fixed with new tests and then killed. Detail in `MUTATION.md`. The 4 `style-src-attr` mutants were all killed on first run. The stream and `--port` changes were mutated line by line in `MUTATION.md`. Later modules record their own mutation runs in the sections below.

## Wrong or unconfirmed claims in researcher findings

Confirmed from the real build in `web/build`:

- Confirmed: hashed assets live under `_app/immutable/`, split into `entry/` (`start.*.js`, `app.*.js`, `payload.*.js`), `chunks/` and `nodes/` (`0.*.js` to `4.*.js`). `_app/version.json` sits beside it.
- Confirmed: each prerendered route becomes `<name>.html` and the SPA fallback is `200.html`.
- Confirmed: the hash CSP is `<meta http-equiv="content-security-policy" content="...">` with one `sha256-` hash per page for its inline bootstrap script. Hashes differ per page. Browsers ignore `frame-ancestors` in a meta policy, so the server sends it in the header.
- Hydration markers in a prerendered page: Svelte comment anchors `<!--[-->`, `<!--[0-->`, `<!--[-1-->`, `<!--]-->`, `<!---->`, all inside the `app.html` wrapper div (`<div id="shell">` now, so the login `main#app` is the only `#app`; the default `<div style="display: contents">` was removed). The inline script calls `kit.start(app, element, {...})`.
- Confirmed: connect-rust 0.9.1 worked. The Connect stream is not hand-rolled. `connectrpc-build` is 0.9.0, not 0.9.1, and needs `protoc` on the build machine.
- Confirmed: SvelteKit 3.2.0 project has no `svelte.config.js`. Kit options (adapter, `csp`) go into the `sveltekit()` vite plugin call in `vite.config.js`. Any instruction that says to put `adapter-static` or `csp` in `svelte.config.js` is wrong for Kit 3.

Wrong or incomplete:

- The researcher's hash-CSP claim missed that `default-src 'self'` without `style-src` blocks the inline `style` attributes SvelteKit and Svelte emit. The SvelteKit default `app.html` wrapper div style attribute is blocked by hash CSP: hashes do not cover style attributes. Removing it cut the violations from 4 to 2 per page. The SvelteKit announcer div style attribute still fired 2 `style-src-attr` violations per page until the `style-src-attr` hash directive was added; both pages now report zero (V2, V5).
- Playwright version: the findings said 1.65.0. `npm view playwright version` returned 1.65.1, which is the pinned version.

Unconfirmed:

- The gateway stream idle timeout (5 minutes in the researcher findings) was not rechecked, and the cluster gateway's setting is unverified. T26 checks the heartbeat against the dev instance.
- The advice that effects do not run during hydrate was not tested separately; `onMount` ran after hydration and the user demo page updated.

## Path proxy (F7, F9, F10, F11)

`src/proxy.rs` forwards an allowlist to `--web-url` with a hyper-util client: the ten nav roots and every path under them (F7), `/passkey/{login,setup,enroll}/{start,finish}` and `/static/passkey.js` (F9), `/logout` (F10) and `/enroll/<code>` (F11). Matching is exact and case-sensitive per segment. Every fallback path is validated first and a hostile one is 400 `Bad request` with no upstream request. The client's `X-Forwarded-For` is replaced with the peer address, never appended to, as `proxy.ts` does (decision 1). A request with `Transfer-Encoding` is 411, a `Content-Length` over 64 KiB (`MAX_PROXY_BODY`) is 413, and an HTTP/2 body with no length is buffered up to 64 KiB, then 413 (T29). An HTTP/1 request in absolute form is 400; an HTTP/2 request passes when its authority is absent or equals the `--origin` host and port. The upstream gets 30 s (`RESPONSE_HEAD_TIMEOUT`) to send its response head. Every request body, proxied or on `/api/*` and the log route, is read whole within 10 s (`BODY_READ_TIMEOUT`) or answered 408 `request timeout`; the proxy reads a lengthed body before the head timer starts, so a slow upload is 408 and not 503. A proxied response body ends in an error after 30 s with no frame (`RESPONSE_IDLE_TIMEOUT`); `Follow` is not proxied, so its heartbeat does not bear on that value. Data calls get 10 s (`CALL_TIMEOUT`); only `/readyz` keeps 2 s (`READY_TIMEOUT`) (T37, `tests/deadlines.rs`). `/passkey/add/{start,finish}` stays off the allowlist (F9 scope; see `PARITY.md` Open parity gaps). `tests/proxy.rs` drives a real socket against the recording fake in `tests/fake/web.rs`. Unverified, no artifact: the T7 worker recorded that 15 of its 17 tests fail on the pre-proxy fallback and that one mutation per guard turns a test red, except `insert` versus `append` on `X-Forwarded-For`, which is equivalent after the strip. The gate did not re-run either claim.

## Boxes and Jobs lists (F12, F13) and the error mapping (F22)

`src/pages.rs` serves `GET /api/boxes` from `FleetBoxes.ListBoxesPage` and `GET /api/jobs` from `FleetJobs.ListJobsPage` behind the session middleware. Row mapping, the status rank order (needs-me, failed, lost, running, queued, done, inactive), the `needsMe` count and the 100-job cap copy the fleet-ui loads. Ties sort by byte order of the name; fleet-ui uses `localeCompare`. The Jobs filters run in a layer outside the session middleware: a value outside its closed list (`status`, `since`, `archived` of `0` or `1`), a `box` or `repo` value that is not printable ASCII without surrounding spaces or is over 200 bytes, an unknown or repeated key, or a query over 2048 bytes is 400 `{"error":"bad request"}` with no upstream call. fleet-ui instead falls back to the default value. An empty `box` or `repo` means no filter. `src/page_error.rs` holds `PageError`, the F22 table from fleet-ui `raise()`: 401, 403, 404, 503 for Unavailable, DeadlineExceeded and a call past the upstream call timeout, 500 for every other code including FailedPrecondition (decision 3). `tests/lists.rs` (15 tests) drives the fake upstream; all 15 fail on the code before this change, and 50 single-line mutations each turn at least one test red.

## Job detail (F14)

`src/job.rs` serves `GET /api/jobs/{id}` behind the session middleware: `FleetJobs.GetJob`, then `ReadTranscript` pages of 500 chunks (`PAGE_LIMIT`) for at most 20 calls (`MAX_PAGES`), both copied from fleet-ui. The loop stops on a done reply, an empty page, or a page whose last `seq` is not above the last `seq` of the page before; a stop before done marks the transcript cut. The guard reads only the last chunk of each page, so a regression inside one page (seqs 5, 3, 6) passes.

The id must match `^[1-9][0-9]{0,18}$` and fit an i64, and the only query key is `raw` with `0` or `1`, once, in a query of at most 64 bytes. Both checks run in a layer outside the session middleware, so a hostile request is 400 `{"error":"bad request"}` with no upstream call; fleet-ui checks neither.

`prLink` is true only for a URL that starts with `https://`, holds only visible ASCII without a backslash, is at most 2048 bytes, parses with the `url` crate and has no userinfo. fleet-ui accepts any URL whose parsed protocol is `https:`, so it also links `HTTPS://` and a URL with leading whitespace. The transcript goes out as plain lines capped at 2000 lines and 256 KiB counted in bytes; fleet-ui counts UTF-16 units and also builds the pretty entry view, which this endpoint does not. Empty-state and cut texts copy fleet-ui. `tests/job.rs` (21 tests) drives the fake upstream, which gained `script_queue` for per-call replies; the test binary fails to compile on the code before this change, and 31 single-line mutations each turn at least one test red.

## Job timing (F15)

`src/timing.rs` serves `GET /api/jobs/{id}/timing` behind the session middleware with one `FleetJobs.GetJobTiming` call. It copies the fleet-ui timing load: the six summary figures (wall, API wait, tools, shell, idle, overhead) or `null` when the reply has no summary, one row per shell command with status `running` when it has no end, `done` on exit 0 and `failed` otherwise, and the log, cut flag and live flag of the command named by `?task=`. The job id uses the F14 rule. The task id must be 1 to 64 bytes of `[A-Za-z0-9_.:-]` (fleet-ui `parseTaskId`), and `task` is the only query key, once, in a query of at most 69 bytes. The value is matched raw, so a percent-encoded value is refused: the SPA sends the task id as is, never through `encodeURIComponent`. Both checks run in a layer outside the session middleware, so a hostile request is 400 `{"error":"bad request"}` with no upstream call. fleet-ui drops an invalid task id to no selection instead. A valid task id that matches no command selects nothing. Spans are not sent; fleet-ui does not show them. `tests/timing.rs` (10 tests, 31 hostile query rows) drives the fake upstream; all 10 fail on the code before this change with 404, and 19 single-line mutations each turn at least one test red. The 65-byte id bound is reachable only through the unit test, because the query cap refuses it first over HTTP.

## Account (F17)

`src/account.rs` serves `GET /api/account` behind the session middleware. It copies the fleet-ui account load: `FleetAccount.ListApiTokens` and `ListPasskeys` run at once under `tokio::try_join!`, and the first failure fails the whole page through the F22 table, as `Promise.all` does in fleet-ui. A slow call past the upstream call timeout is 503. A token row carries its id, label, creation time and revoked flag; the proto has no secret or hash on `ApiTokenInfo`, and a test pins the row keys. A passkey row carries its id, creation time and last use or `null`. Status labels, `Passkey N` names and "Never" stay SPA side.

`tests/account.rs` (8 tests) drives the fake upstream: all 8 fail on the code before this change with 404, and replacing `try_join!` with two sequential awaits turns the concurrency test red (both `Reply::Slow(3 s)` calls must be recorded within 1.5 s; sequential code records the second at 3 s).

## Error mapping table (F22) and the 4 KiB body cap

`tests/f22.rs` drives all 17 tonic codes, generated with `Code::from_i32(0..=16)`, through two real paths: a `ListBoxesPage` failure on `GET /api/boxes` and a `GetSession` failure in the session middleware. The page path follows fleet-ui `raise()`: 401, 403, 404, 503 for Unavailable and DeadlineExceeded, 500 for the rest. The session path follows fleet-ui `getSession`: Unauthenticated, PermissionDenied and NotFound are 401 (signed out), and every other code is 503 with the same `{"error":"unavailable","message":...}` body. The session middleware used to answer 502 `{"error":"upstream error"}`; that shape is gone. Each row asserts the fixed body, `no-store`, and that the fake's error message marker appears in no body and no header. On the code before this change the session table fails at code Ok with 502.

`src/body_cap.rs` reads request bodies on `/api/*` and `/poc.v1.LogService/*` up to `MAX_API_BODY` (4096 bytes) before routing. A declared `Content-Length` over the cap is 413 without reading the body. A body with no declared length that grows past the cap is also 413. Exactly 4096 bytes is accepted. The cap counts bytes: 2049 copies of a two-byte character are 413. Proxied paths keep the 64 KiB `MAX_PROXY_BODY`. `tests/body_cap.rs` (6 tests) asserts zero fake calls on every 413; T36 dropped its two `Watch` tests with the route, and `follow_body_over_4_kib_is_413` in `tests/log.rs` covers the stream route. Unverified, no artifact: the T13 worker recorded that most of the original 8 tests failed on the code before that change; the gate did not re-run it.

## CSRF guard on mutating `/api/*`

`src/csrf.rs` guards every `/api/*` request whose method is not `GET`, `HEAD` or `OPTIONS`, inside the body cap and before the session lookup and routing. It needs exactly one `Origin` byte-equal to the `--origin` ASCII serialisation (`https://host[:port]`, no trailing slash, default port dropped), exactly one `Content-Type` byte-equal to `application/json`, and exactly one `x-csrf-token` that passes `Csrf::new`. Any failure is 403 with the F22 forbidden body and `no-store`, and the fake sees no call, `GetSession` included. The token rides the request as a `Csrf` extractor; `Session::mutation(sent)` forwards it as `x-fleet-csrf` and fleet-server stays the authority. `tests/csrf.rs` drives the shipped `POST /api/tokens/7/revoke` route through `app`; the `app_with` test seam is gone. The content-type rule is the stricter reading: parameters such as `; charset=utf-8` and case variants are 403. Deleting the origin, content-type or token check turns only its own table red (the origin check also reds the `--origin` parse test in `src/main.rs`); deleting the safe-method or `/api/` scope check reds only its control.

## Account writes (F18 to F21)

`src/account_write.rs` adds four routes inside `session::routes`, behind the CSRF guard and the session middleware. Each handler extracts `Session` and `Csrf`, calls `FleetAccount` with `session.mutation(sent)`, and answers JSON with `Cache-Control: no-store`.

| Route | Input check | Success |
| --- | --- | --- |
| `POST /api/tokens` | body is a JSON object with exactly one string `label`; label trimmed with the ECMA-262 `String.prototype.trim` set, 1 to `MAX_LABEL` (64) characters, no C0, DEL, C1, U+2028 or U+2029 | 200 `{"label","secret"}` |
| `POST /api/tokens/{id}/revoke` | id is ASCII digits, no leading zero, at most 19 digits, fits `i64` | 200 `{"revoked":true}` |
| `POST /api/passkeys/{id}/delete` | same id rule | 200 `{"deleted":true}` |
| `POST /api/device-codes` | no input | 200 `{"url":"<--origin>/enroll/<code>","minutes":n}` |

A refused input is 400 `{"error":"bad request","message":...}` with a fixed message and no RPC. Upstream failures map through `PageError::from_code` with the route's fixed message. `InvalidArgument` is 400 as in fleet-ui. `FailedPrecondition` on a passkey delete is 500 with `You cannot delete your only passkey.` (decision 3 = A, copying fleet-ui). `Unauthenticated` is 401 `{"error":"unauthenticated"}`. A call past `call_timeout` is 503. An empty secret from upstream is 500. `MAX_LABEL` equals fleet-server `web::tokens::MAX_LABEL_CHARS`; that constant is private, so the spike repeats the value. The device-code `code` is percent-encoded like JS `encodeURIComponent`.

`tests/account_write.rs` (16 tests) covers hostile labels (CR, LF, CRLF, NUL, DEL, C1, NEL inner and at either end, U+2028, U+2029, ANSI escape, over the cap in ASCII and in two-byte characters), labels at the cap in characters and bytes, malformed bodies (missing, null, number, array, unknown field, duplicate key, lone surrogate, form encoding, empty, array body, trailing data, invalid UTF-8), hostile ids (0, leading zero, `+`, `-`, i64 max plus one, u64 max, hex, decimal, encoded space, CR, CRLF, NEL, U+2028, Arabic-Indic and fullwidth digits) and accepted ids up to `i64::MAX`. Every upstream code runs on every route against the fake, as do a slow upstream, a missing session and a failed CSRF check. No reply echoes the label, id or upstream message. On base 515d5ba the test file does not compile: `E0432 unresolved imports s4_prerender_stream::MAX_LABEL ...`. The array body `["laptop"]` was accepted by the serde struct derive until the handler required a leading `{`.

## Live shell log (F16)

`src/log.rs` serves `poc.v1.LogService/Follow` as a Connect server stream bridged to `FleetJobs.StreamShellLog`. An axum gate on `/poc.v1.LogService/*` runs first, inside the 4 KiB body cap, and checks in order: exactly one `Origin` byte-equal to the `--origin` serialisation (else 403 with the F22 forbidden body), the `__Host-fleet_session` cookie (else 401 `{"error":"unauthenticated"}`), a free slot under `MAX_LOG_STREAMS` (16, decision 4; else 503 with the F22 unavailable body), and a free slot under `MAX_SESSION_LOG_STREAMS` (4 per session; else 503 `{"error":"unavailable","message":"Too many live logs are open. Close one and try again."}`, `MESSAGE_SESSION_STREAMS`). Sessions are counted by a `RandomState` hash of the validated cookie, kept only in memory and never logged. Both slots are held by the response body and freed when it drops, so a stream the upstream refuses frees its slots when it ends. Every stream ends cleanly after `MAX_LOG_LIFETIME` (1 h), and the upstream task runs under the same deadline (review SEC-002). These refusals are plain HTTP statuses because a Connect stream error always goes out as HTTP 200 with an end-stream message.

The handler checks the job id with the F14 rule and the command id with the F15 task rule (else Connect `invalid_argument` with `Bad request.`), then answers at once, so the response headers go out before the first chunk. A spawned task opens `StreamShellLog` with the session's read credentials and feeds every upstream item into an mpsc channel. The reply stream `select!`s over `recv()` and a fresh `sleep_until(now + heartbeat)`, both cancel-safe, so a `Heartbeat` frame goes out after each heartbeat interval of silence and the timer restarts after every frame. The interval is the `LogLimits` heartbeat, `HEARTBEAT_MS` (30 s) by default. A chunk passes through with its `command_id`, `seq`, `bytes` and `status` unchanged. A clean upstream end ends the stream cleanly; an upstream error ends it with a Connect error from the F22 table and a fixed message, never the upstream text. Dropping the reply stream, as a client disconnect does, aborts the task and cancels the upstream call. Resume is the client's job: it sends `from_seq = last seq + 1`, which the BFF forwards unchanged.

`tests/log.rs` (17 tests) drives a real socket against the fake upstream with real time and a 10 s outer timeout: heartbeats under silence at a shrunk 100 ms interval, no frame before a 3600 s interval while headers have arrived, chunks with seq, status, session metadata and `from_seq`, no heartbeat while chunks arrive every 200 ms under a 2000 s interval, mid-stream and open-time upstream errors, the fake observing the cancel after the client drops, the Origin and cookie table with no upstream call, malformed ids with no upstream call, exactly the shrunk cap of 2 admitted and the third refused 503 until one closes, a fifth stream on one session refused 503 with `MESSAGE_SESSION_STREAMS` while another session still opens one and the dropped slot frees, a heartbeat-only stream ended cleanly by a shrunk 450 ms lifetime with the upstream call cancelled, the retired `Watch` path 404, the default limits, and a 4097-byte body 413. `src/log.rs` adds one unit test, `origin_must_be_one_exact_value`, holding the Origin hostile-input table (19 rows: empty, `null`, trailing slash, case, port, scheme, whitespace, suffix domain, userinfo, backslash, IPv6, NEL, U+2028, duplicates). On base 25497fc the test binary does not compile: `E0432 unresolved imports s4_prerender_stream::MAX_LOG_STREAMS, s4_prerender_stream::MESSAGE_BAD_FOLLOW` and `E0599 no method named with_max_log_streams`. 15 single-line mutations (heartbeat interval, abort on drop, Origin check, cap size, slot held by the body, both id checks, both error mappings, the body-cap path, forwarded session, `from_seq` and `seq`, the cap value) each turn at least one test red. A 16th, a `done` flag after an upstream error, survived and was removed: the task drops the sender after its error, so the stream already ends.

## CSP directive set (T18)

`csp_for` in `src/lib.rs` builds the HTML response header from the page's `<meta>` policy and appends `object-src 'none'`, `base-uri 'none'`, `form-action 'self'`, and `img-src 'self'`, each only when the meta policy has no directive of that name (names compared ASCII case-insensitively). It always sets `frame-ancestors 'none'` itself and never takes it from the meta policy. CSP3 tells browsers to ignore `frame-ancestors`, `report-uri` and `sandbox` in a meta policy, so `csp_for` strips all three from the meta copy, in any case, before building the header. This matches the directive set in fleet-server's `crates/fleet-server/src/web/dispatch.rs`. `style-src-attr` passes through from the meta policy unchanged: the announcer hash with `'unsafe-hashes'`, no `'unsafe-inline'`. Since T28 the meta policy names all four appended directives, so the header on a built page is the meta policy followed by `frame-ancestors 'none'`, with no duplicates.

The meta policy comes from `kit.csp` in `web/vite.config.js`. T28 added `object-src 'none'`, `base-uri 'none'`, `form-action 'self'` and `img-src 'self'` there, so meta and header both enforce them. Browsers ignore `frame-ancestors` in a meta policy, so it stays header-only and `kit.csp` does not name it.

Tests in `tests/lookup.rs`: `csp_for_adds_object_src_none`, `csp_for_adds_base_uri_none`, `csp_for_adds_form_action_self`, `csp_for_adds_img_src_self` and `csp_for_adds_frame_ancestors_none`, one per directive. `csp_for_overrides_meta_frame_ancestors` feeds a meta `FRAME-ANCESTORS *` and requires exactly one `frame-ancestors 'none'`; `csp_for_strips_meta_report_uri` and `csp_for_strips_meta_sandbox` cover the other two ignored names. `csp_for_keeps_meta_directive_without_duplicate` and `csp_for_keeps_announcer_hash_only_in_style_src_attr` guard the skip branch and the `style-src-attr` pass-through. A removed directive turns only its own test red. The 9-mutant run recorded for the first T18 attempt predates the strip rule and is not repeated here.
