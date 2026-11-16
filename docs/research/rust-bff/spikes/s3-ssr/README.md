# S3: Svelte 5 SSR through an embedded JS engine

Svelte 5 `App.svelte` rendered in Rust through an embedded engine, served by axum, hydrated in Chromium.

## Versions

| Item | Version |
|---|---|
| svelte | 5.57.3 |
| vite | 8.3.8 (rolldown) |
| @sveltejs/vite-plugin-svelte | 7.3.1 |
| playwright | 1.65.0 (chromium 1254 from cache) |
| ssr_rs | =0.8.3 (v8 crate 135.1.1) |
| rquickjs | 0.14.0 |
| axum | 0.8.9 |
| rustc/cargo | 1.99.1 |

## Layout

- `web/src/App.svelte`, `entry-client.js`, `entry-server.js`, `Leak.svelte`, `entry-leak.js`
- `web/vite.config.js` (client, manifest on), `web/vite.ssr.config.js` (SSR IIFE `var SSR`, `noExternal`, `target: 'webworker'`)
- `src/engine.rs` (feature `v8` default, feature `quickjs`), `src/page.rs` (escape, manifest, document)
- `src/bin/server.rs`, `bench.rs`, `baseline.rs`; tests in `tests/escape.rs`, `tests/engine.rs`
- `web/check.mjs`: Playwright check

Build: `cd web; npm i; npm run build` then `cargo build --release`. QuickJS: `cargo build --release --no-default-features --features quickjs --target-dir target-qjs`.

## ssr_rs 0.8.3 notes

- 0.8.3 builds and runs on this host. No build failure, no fallback to `deno_core` needed.
- `Ssr::from(source, "SSR")` takes the IIFE global. `render_to_string` calls the exported functions with the props string and expects a string back, so `entry-server.js` exports one `render(propsJson) -> JSON string {head, body}` and Rust parses it.
- Source reading: `Ssr::from` builds its function map from `Some(props).iter().enumerate()`, which iterates once, so only the first exported property is registered. Export exactly one function. `render_to_string` also calls every registered function and concatenates results.
- `Ssr` is `!Send`. Server keeps it in a `thread_local!`, built lazily per tokio worker thread. Handlers render synchronously, so the engine is never held across an await.

## Results

### Render latency (warm, 20 warmup, 500 measured, `Instant`, bench binary, release)

| Engine | Payload | p50 us | p99 us | max us |
|---|---|---|---|---|
| ssr_rs (V8) | 3 items | 3 | 43 | 1766 |
| ssr_rs (V8) | 200 items | 18 | 148 | 1330 |
| rquickjs (QuickJS) | 3 items | 9 | 40 | 66 |
| rquickjs (QuickJS) | 200 items | 97 | 133 | 158 |

Engine init: V8 about 21 ms, QuickJS about 4 ms. V8 max values are JIT warm-up outliers.

### Release binary size (`ls -l`)

| Binary | Bytes | Delta vs baseline |
|---|---|---|
| baseline axum, no engine | 1,654,512 | 0 |
| s3-ssr, QuickJS | 3,297,376 | +1,642,864 (1.6 MB) |
| s3-ssr, V8 | 49,800,400 | +48,145,888 (48.1 MB) |

Web assets: client JS 31.2 KB (prod), SSR bundle about 62 KB.

### Cold build, V8 variant

`cargo build --release` with empty `target/`: 7.77 s (pueue job). Caveat: the `v8` crate's prebuilt static library was already downloaded to the cargo cache by an earlier `cargo fetch`/build step in this session, so the number excludes the library download. QuickJS variant with empty target dir: 8.47 s.

### QuickJS

Svelte 5 server render runs under rquickjs 0.14.0 with no missing API. Render test, leak tests and bench pass. The bundle holds a dynamic `import("node:async_hooks")` that only runs for async SSR; never reached.

### Module-state leak

Test component `Leak.svelte` has `<script module> let renders = 0 </script>`.

| Case | Result |
|---|---|
| Reused engine instance, two renders | LEAKS: second render prints `renders:2` (both engines) |
| New engine instance per render | no leak: both print `renders:1` |
| Two threads, one engine each | independent: each reaches `renders:2` on its own |

So per-thread engine reuse does not isolate module-level state between requests. The server reuses the instance, so module-level mutable state in a component would leak across requests on that thread. Isolation needs a fresh instance per render (about 21 ms V8, 4 ms QuickJS), or a ban on module-level mutable state. Tests `reused_instance_keeps_module_state` and `fresh_instance_per_render_does_not_leak` pin both behaviours.

### Props escaping

`escape_json_for_script` (Rust, `src/page.rs`) replaces `<`, U+2028, U+2029 with `\u` escapes. Test `script_close_in_prop_does_not_break_out` puts `</script><img onerror=1>` in a prop: the document contains no raw `<img onerror=1>`, exactly two `</script>` tags, and the JSON round-trips.

### Browser check (Chromium via Playwright, release server as pueue job)

- SSR before JS: `curl localhost:3300/` returns `<h1>Hello SSR</h1><li>alpha</li>...` and `<button id="counter">count is 0</button>` in the HTML body. PASS.
- Hydration: click `#counter` changes text to `count is 1`. PASS. Console: only the injected `[warning] positive-control` (proves capture works); no message matching `hydration` or `mismatch`. PASS.
- Same on a dev-mode client build (`npm run build:dev`, `NODE_ENV=development`, bundle contains Svelte dev warnings): no console output.

Mismatch cases (client props differ from SSR props):

| URL | Client props change | Console | DOM after hydrate |
|---|---|---|---|
| `/?mismatch=1` | title `Client Title`, items `alpha, other` | nothing (prod and dev) | recovers: h1 `Client Title`, 2 `li`, button works |
| `/?struct=1` | items `[]`, flips `{#if items.length === 0}` | nothing (prod and dev) | recovers: `<p id="empty">no items</p>` rendered, 0 `li`, button works |

Svelte 5.57.3 repaired text, list-length and `{#if}` branch differences silently. It adopts the client props as truth. No `hydration_mismatch` warning appeared; I did not find an input that triggers one with this component.

## Failures

None blocking. Test-side: first run of `renders_props_into_body` failed with `<h1>T&lt;x></h1>` because Svelte escapes `<` and `&` but not `>` in text; the assertion was wrong, fixed.
