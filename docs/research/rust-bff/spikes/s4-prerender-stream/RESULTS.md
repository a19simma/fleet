# S4 results: prerendered SvelteKit shell, Connect stream, websocket

Run: `npm test` in `tests/e2e` against the release binary, one run, 8 tests, 7 pass, 1 `todo` test fails on purpose (V5-strict). Driver output is one JSON line per V result (`tests/e2e/out/results.jsonl`, gitignored).

## V1 to V8

| V | Result | Label | Evidence |
| --- | --- | --- | --- |
| V1 | JS-off context renders header `Fleet shell`, nav `Home`, `Me`, `Stream`. On `/me`, JS off shows `loading`; JS on shows `Ada`. | verified | Playwright `javaScriptEnabled: false`; positive control is the JS-on context. |
| V2 | No hydration mismatch warning, no `pageerror`, no non-CSP console message on `/`, `/me`, `/stream`. Hydration happened: `/me` `#user` became `Ada`, `/stream` list gained items. The only console output is 2 CSP errors per page (was 4 before `style="display: contents"` left `app.html`), listed below. | verified for hydration; 2 CSP style errors per page remain (see V5) | Svelte production builds strip the mismatch warning, so no deliberate-mismatch control was run. |
| V3 | `/` 200 (index); `/me` 200, body equals `/me.html`; `/me.html` 200; `/no/such/route` 200, body equals `200.html`; `/missing.js` 404. | verified | Fallback differs from index and from `me` (control). |
| V4 | `_app/immutable/entry/start.DnyD8izs.js`: `public, max-age=31536000, immutable`. `/`, `/me`, `/stream`, `/200.html`, `/no/such/route`: `no-cache`. HTML carries the meta policy plus `frame-ancestors 'none'`. `/api/me`: `no-store`. | verified | Asset and shell headers differ (control). |
| V5 | No script, connect or other non-style violations on the three pages. Each page fires 2 `style-src-attr` violations (`blocked: inline`, was 4 before the `app.html` fix), both from `chunks/DHP-FPEF.js` line 1 with an empty sample. The remaining source is the `div#svelte-announcer` that SvelteKit 3.2.0 `root.svelte` renders after mount with a long inline `style` attribute (`position: absolute; left: 0; ...`). Strict zero still fails. | script and connect verified; strict zero FAILED | Controls: an injected inline script produced `script-src-elem` violations and did not run; a `default-src 'none'` header produced script violations and blocked hydration (`#user` stayed `loading`). Strict test `V5-strict` stays marked `todo`. |
| V6 | `/stream` page showed `heartbeat:1` to `heartbeat:4` at a 200 ms interval. In-browser `fetch` with `count: 3` got `tick`, `tick`, `tick`, `heartbeat`. | verified | Real `/stream` page via connect-web, plus a raw Connect frame parse in the page. |
| V7 | Proxy idle timeout 3 s. Heartbeat 500 ms: alive at the 8 s limit, 15 frames, last frame at 7.5 s. Silent (heartbeat 10 s): reset at 3010 ms, 0 frames. Control: same silent server direct is still open at 5 s. | PROXY-SIMULATED, Envoy unverified | `tests/e2e/idle-proxy.mjs`. It models Envoy `stream_idle_timeout` as "no bytes either way". It is not Envoy. `tests/e2e/envoy.yaml` was written and not run. |
| V8 | Raw handshakes: allowed origin with cookie 101; foreign origin with cookie 403; allowed origin without cookie 401; wrong cookie 401; no Origin 403. Browser: same-origin with cookie echoes `ping-8`; same-origin without cookie rejected; page at a foreign origin rejected. | verified | Raw status codes isolate the cause. The browser foreign-origin case sets a `Lax` cookie, which the browser may withhold cross-site, so only the raw 403 proves the origin check. |

### V2 exact console output

Same message, once per hydrated page load, 2 times on each of `/`, `/me`, `/stream`, type `error`, hash `sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo=`:

```
Applying inline style violates the following Content Security Policy directive 'default-src 'self''. Either the 'unsafe-inline' keyword, a hash ('sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo='), or a nonce ('nonce-...') is required to enable inline execution. Note that hashes do not apply to event handlers, style attributes and javascript: navigations unless the 'unsafe-hashes' keyword is present. Note also that 'style-src' was not explicitly set, so 'default-src' is used as a fallback. The action has been blocked.
```

Cause: the page sets no `style-src`, so `default-src 'self'` blocks inline style attributes. The `app.html` wrapper `<div style="display: contents">` was one source and is removed (`<div id="app">`). The other is the SvelteKit announcer: `node_modules/@sveltejs/kit/src/runtime/components/root.svelte` renders `div#svelte-announcer` with an inline `style` once mounted, and the app has no switch for it. Found by dumping `[style]` elements after hydration. Visible effect not measured. Fix candidate (not tried, needs a decision): `style-src-attr 'unsafe-hashes' 'sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo='`, which is not `unsafe-inline`.

### V7 cut timings

| Case | Outcome | Time |
| --- | --- | --- |
| Heartbeat 500 ms through proxy | alive at limit, 15 frames | 8003 ms run, last frame 7543 ms |
| Silent, heartbeat 10 s, through proxy | reset, 0 frames | cut at 3010 ms (band 2500 to 5000 ms) |
| Silent direct, no proxy (control) | alive at limit | 5003 ms |

## Pinned versions

Rust (`Cargo.lock`, rustc 1.99.1): axum 0.8.9, rust-embed 8.14.0, tokio 1.54.1, connectrpc 0.9.1, connectrpc-build 0.9.0, buffa 0.9.1, buffa-types 0.9.1, tokio-tungstenite 0.30.0 (0.29.0 also locked, transitive), tungstenite 0.30.0, hyper 1.12.0, futures 0.3.34, serde 1.0.229, serde_json 1.0.154, http-body-util 0.1.5, tower 0.5.3, sha2 0.10.9, base64 0.22.1. Build needs `protoc` (run as `mise exec protoc@36.0 -- cargo build --release`).

npm, `web/package-lock.json`: @sveltejs/kit 3.2.0, @sveltejs/adapter-static 4.0.1, @sveltejs/vite-plugin-svelte 7.3.1, svelte 5.57.3, vite 8.3.8, @connectrpc/connect 2.3.0, @connectrpc/connect-web 2.3.0, @bufbuild/protobuf 2.17.0, @bufbuild/protoc-gen-es 2.17.0.

npm, `tests/e2e/package-lock.json`: playwright 1.65.1, playwright-core 1.65.1. Browser: Chromium headless shell 159.0.8154.6 (Playwright chromium-headless-shell v1255). Node v24.19.0.

## Binary size and build time

| Spike | Binary | Clean release build |
| --- | --- | --- |
| s4-prerender-stream | 4,986,736 B | 12.4 s |
| s1-embed | 1,703,504 B | 5.7 s |

The release binary rebuilt for this run is 4,986,736 B (same size); that rebuild took 11.8 s.

## Mutation summary

40 mutants of the lookup, header and CSP code in `src/lib.rs`. 38 killed first time, 2 survivors (`resolve:trim leading slash`, `resolve:trailing-slash branch off`), both fixed with new tests and then killed. Detail in `MUTATION.md`. `stream.rs` and `ws.rs` were not mutated.

## Wrong or unconfirmed claims in researcher findings

Confirmed from the real build in `web/build`:

- Confirmed: hashed assets live under `_app/immutable/`, split into `entry/` (`start.*.js`, `app.*.js`, `payload.*.js`), `chunks/` and `nodes/` (`0.*.js` to `4.*.js`). `_app/version.json` sits beside it.
- Confirmed: each route becomes `<name>.html` (`index.html`, `me.html`, `stream.html`) and the SPA fallback is `200.html`.
- Confirmed: the hash CSP is `<meta http-equiv="content-security-policy" content="...">` with one `sha256-` hash per page for its inline bootstrap script. Hashes differ per page (`/me` `S1/M1kv...`, `/` `aJ5F33G0...`). The meta policy cannot carry `frame-ancestors`, so the server adds it as a header.
- Hydration markers in `me.html`: Svelte comment anchors `<!--[-->`, `<!--[0-->`, `<!--[-1-->`, `<!--]-->`, `<!---->`, all inside the `app.html` wrapper div (`<div id="app">` now; the default `<div style="display: contents">` was removed). The inline script calls `kit.start(app, element, { node_ids: [0, 3], data: [null,null], form: null, error: null })`.
- Confirmed: connect-rust 0.9.1 worked. The Connect stream is not hand-rolled. `connectrpc-build` is 0.9.0, not 0.9.1, and needs `protoc` on the build machine.
- Confirmed: SvelteKit 3.2.0 project has no `svelte.config.js`. Kit options (adapter, `csp`) go into the `sveltekit()` vite plugin call in `vite.config.js`. Any instruction that says to put `adapter-static` or `csp` in `svelte.config.js` is wrong for Kit 3.

Wrong or incomplete:

- The researcher's hash-CSP claim missed that `default-src 'self'` without `style-src` blocks the inline `style` attributes SvelteKit and Svelte emit. The SvelteKit default `app.html` wrapper div style attribute is blocked by hash CSP: hashes do not cover style attributes. Removing it cut the violations from 4 to 2 per page. The SvelteKit announcer div style attribute still fires 2 `style-src-attr` violations per page (V2, V5).
- Playwright version: the findings said 1.65.0. `npm view playwright version` returned 1.65.1, which is the pinned version.

Unconfirmed:

- Envoy `stream_idle_timeout` default of 5 minutes comes from Envoy docs and was not rechecked here. Cilium's actual setting is unverified. Envoy is not installed; V7 uses a Node proxy that mimics the idle semantics, and `tests/e2e/envoy.yaml` was not run.
- The advice that effects do not run during hydrate was not tested separately; `onMount` ran after hydration and `/me` updated.
