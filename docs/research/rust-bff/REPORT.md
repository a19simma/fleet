# Rust BFF framework for a Svelte SPA: research report

Date: 2026-11-13. Branch `research/rust-bff`. Scope: a standalone, crates.io-publishable BFF library that hosts a Svelte 5 SPA, with a Vite dev integration, optional server rendering, and plugins. The result is compared with SvelteKit option E from Fleet ADR 0072.

Source labels: **registry** (crates.io and GitHub API metadata), **source code**, **maintainer**, **official docs**, **blog**, **spike** (run in this branch, under `spikes/`). **Unverified** marks anything no researcher or spike confirmed. Several fetches went through a summarising tool, so quotes marked "summarised" need a check against the linked page before reuse.

## Summary and recommendation

- **Recommended architecture: embed-first.** A core crate serves the embedded SPA, proxies Vite in dev, and emits manifest-driven tags. Server rendering is an optional, separate-crate engine behind a trait. QuickJS is the first engine, V8 a separate crate. Sidecar SSR is a later second implementation of the same trait.
- **SSR works at a cost.** Spike S3 rendered Svelte 5 through V8 (`ssr_rs` 0.8.3) and QuickJS (`rquickjs` 0.14.0). Hydration raised no warning. V8 adds 48.1 MB to the binary. QuickJS adds 1.6 MB. Without SvelteKit, `load`, redirects, error pages, cookies, streaming and preload links all move into Rust. No Rust-native Svelte renderer was found (search not exhaustive, **unverified**).
- **Embed and dev proxy are proven.** S1 and S2 passed, including HMR through the Rust port.
- **Versus SvelteKit option E for Fleet.** ADR 0072 records that the user requires server rendering for Fleet (no-JS reads and forms). The architect consult assumed Fleet needs no SSR and recommended embed-only. That assumption conflicts with the ADR, so this report does not adopt it. Under the stated requirement, option E meets it today with maintained code. The Rust framework can meet it only by building the routing layer in Rust and shipping a QuickJS or V8 engine. Open decision 1 asks the user to confirm whether SSR is still required.
- **Do not publish before a second consumer exists.** Keep the first version in a Fleet-independent workspace and stay on 0.x.

## Spike results

All spikes live under `spikes/`, each with its own `[workspace]` table. Host: macOS, cargo 1.99.1, node 24.19.0.

| Spike | Result | Binary | Evidence |
|---|---|---|---|
| S1 embed | Pass: SPA fallback, immutable hashed assets, ETag with 304, 404 for missing assets. 5 of 5 tests | 1,702,576 B (1.6 MiB); dist 30,908 B | [spike](spikes/s1-embed/README.md) |
| S2 Vite proxy | Pass: HMR through the Rust port, no full reload. Component state resets on update. Prod manifest tags pass. Modulepreload untested | not measured | [spike](spikes/s2-vite-proxy/README.md) |
| S3 SSR | Pass on V8 and QuickJS. Hydration clean in Chromium | baseline 1,654,512 B; QuickJS 3,297,376 B (+1.6 MB); V8 49,800,400 B (+48.1 MB) | [spike](spikes/s3-ssr/README.md) |

S3 render latency, warm, 20 warmup and 500 measured renders, microseconds:

| Engine | Payload | p50 | p99 | max |
|---|---|---|---|---|
| V8 | 3 items | 3 | 43 | 1766 |
| V8 | 200 items | 18 | 148 | 1330 |
| QuickJS | 3 items | 9 | 40 | 66 |
| QuickJS | 200 items | 97 | 133 | 158 |

Engine init: V8 about 21 ms, QuickJS about 4 ms. The V8 cold build of 7.77 s excludes the static-library download, which was already cached, so the figure is optimistic. The QuickJS cold build with an empty target dir took 8.47 s.

S3 leak result: a reused engine instance keeps module-level state between renders on both engines (second render prints `renders:2`). A fresh instance per render does not leak. Two threads with one engine each are independent.

S3 hydration result: no console message matched `hydration` or `mismatch`. Two deliberately mismatching inputs (changed props, and a flipped `{#if}` branch) also raised no console message, and the DOM took the client values. The positive control, an injected warning, was captured, so console capture works. Only Chromium ran. Firefox and WebKit are unverified.

## V1: asset embedding and serving

- **Versions.** `rust-embed` 8.14.0 (2026-11-11), `include_dir` 0.7.4 (2024-06-17), `tower-http` 0.7.1 (2026-08-31). [registry: rust-embed](https://crates.io/api/v1/crates/rust-embed), [registry: include_dir](https://crates.io/api/v1/crates/include_dir), [registry: tower-http](https://crates.io/api/v1/crates/tower-http).
- **Debug versus release.** rust-embed reads from disk in debug and embeds in release. `debug-embed` forces embedding. [official docs](https://docs.rs/crate/rust-embed/8.14.0) (summarised). `include_dir` always embeds. [official docs](https://docs.rs/include_dir/0.7.4/include_dir/)
- **`ServeDir` does not embed.** It serves from disk, supports `.br` and `.gz` sidecars, and a `fallback()` for SPA routing. [official docs](https://docs.rs/tower-http/0.7.1/tower_http/services/struct.ServeDir.html)
- **S1 finding.** rust-embed 8.14.0 needs its `mime-guess` feature for `metadata.mimetype()`. [spike](spikes/s1-embed/README.md)
- **Cache headers.** S1 serves hashed assets with `public, max-age=31536000, immutable`, `index.html` with `no-cache`, and an ETag from the rust-embed hash with 304 on match. [spike](spikes/s1-embed/README.md)
- **Precompressed assets.** Not built. rust-embed's `compression` feature gives no per-client negotiation. `axum-embed` advertises `br`, `gzip` and `deflate` sidecars with ETag and fallback. [official docs](https://docs.rs/axum-embed/latest/axum_embed/) Its version is **unverified**.
- **`tower-http` ETag.** `main` builds an ETag from file metadata. [source code](https://raw.githubusercontent.com/tower-rs/tower-http/main/tower-http/src/services/fs/serve_dir/open_file.rs) Whether 0.7.1 ships it is **unverified**.
- **Compile cost.** One data point from the `include_dir` docs: a 620-file, 64 MB tree took compile time from 1.5 s to 5 s and produced a 72 MB binary. [official docs](https://docs.rs/include_dir/0.7.4/include_dir/) Compile cost for rust-embed is **unverified**. S1 embeds 31 KB.
- **Publishing.** Quote: "crates.io currently has a 10MB size limit on the `.crate` file." [official docs](https://doc.rust-lang.org/cargo/reference/publishing.html) `cargo publish` verifies by compiling the extracted crate, so a `build.rs` that needs `pnpm` fails for consumers without Node. [official docs](https://doc.rust-lang.org/cargo/reference/publishing.html) Inferred, not part of the design: ship the built `dist/` in the crate, or have the framework take the app's `RustEmbed` type and ship no assets.
- **Build scripts.** Quote: "Scripts should not modify any files outside of that directory." [official docs](https://doc.rust-lang.org/cargo/reference/build-scripts.html) A `build.rs` must write `dist/` under `OUT_DIR`.
- **docs.rs.** Network is blocked and the filesystem is read-only apart from `OUT_DIR`. [official docs](https://docs.rs/about/builds) (summarised). A missing embed folder fails the derive at compile time, so detect `DOCS_RS` or ship `dist/`. The stub approach is **unverified**.
- **Gitignored `dist/` with `include`.** Whether `include` ships a gitignored directory is **unverified**. Run `cargo package --list`.

## V2: Vite dev server integration

- **Two models.** (a) The Rust server proxies Vite, HMR websocket included. (b) The backend renders HTML, emits `@vite/client` and the entry in dev, and reads `manifest.json` in prod. Vite documents (b). [official docs](https://vite.dev/guide/backend-integration)
- **Websocket fallback hazard.** Quote: "If the Vite HMR client fails to connect WebSocket, the client will fall back to connecting the WebSocket directly to the Vite HMR server bypassing the reverse proxies." [official docs](https://vite.dev/config/server-options) A proxy that drops the upgrade can look healthy. S2 confirmed the socket opened on the Rust port (`ws://127.0.0.1:3100/`), so HMR went through the proxy. [spike](spikes/s2-vite-proxy/README.md)
- **S2 configuration.** `server.hmr.clientPort` set to the Rust port routed the client socket through the proxy. No Host, Origin or subprotocol fix was needed. Removing `clientPort`, dropping the `vite-hmr` subprotocol echo and a Host mismatch were not tested and are **unverified**. axum 0.8.9 pulls tungstenite 0.29 and tokio-tungstenite 0.30.0 pulls another, so the proxy converts frames per variant. [spike](spikes/s2-vite-proxy/README.md)
- **Prior art in Rust.**
  - `vite-rs` 0.3.0 (2026-06-18): debug builds fetch from the dev server, and it does not proxy the websocket, so you pin an HMR port the browser reaches directly. Quote: "We've written tests for Unix operating systems. Windows support is still a work-in-progress." [maintainer](https://raw.githubusercontent.com/Wulf/vite-rs/main/README.md)
  - `axum-vite` 0.3.4 (2026-06-27): the only Rust crate with a manifest helper (`entry_assets()`). It hardcodes framework HMR preambles. [maintainer](https://github.com/gko/axum-vite) Its `base` and CSS-chunk handling is **unverified**.
  - `tuono` 0.19.7 (2025-05-25): proxies HTTP and the websocket to Vite on `port + 1` under a hardcoded `/vite-server` base. [source code](https://raw.githubusercontent.com/tuono-labs/tuono/main/crates/tuono_lib/src/vite_websocket_proxy.rs) Its dev detection is **unverified**.
  - `axum-frontend` 0.2.0 (2026-11-07): spawns the dev server behind a `dev` feature. [official docs](https://docs.rs/axum-frontend/latest/axum_frontend/) Its websocket handling is **unverified**.
  - Loco 1.3.1 proxies `/api` from a Vite starter and serves `frontend/dist` in prod. [official docs](https://loco.rs/docs/how-to/build-a-spa/)
  - `cargo-leptos` and Dioxus are not Vite integrations. They run their own build tools and reload websockets, and base-path handling in the dev websocket was a Dioxus bug. [maintainer](https://github.com/DioxusLabs/dioxus/pull/5594) (search snippet, **unverified** in detail).
- **Dev detection.** `vite-rs` and `axum-vite` key off debug versus release (links above). `cargo run --release` against a dev server would break under that scheme (inferred, **unverified**). No crate read exposes a runtime switch, and its absence is **unverified**.
- **Model (b) tags.** Production order: entry CSS, imported-chunk CSS, entry script, then modulepreload tags. [official docs](https://vite.dev/guide/backend-integration) S2 emitted the stylesheet link and hashed script from the manifest. The sample has no shared imports, so modulepreload is **unverified**.
- **Base path.** `base` applies in dev and prod, so a proxy at a sub-path must match it. [official docs](https://vite.dev/config/shared-options) django-vite says: "Set the base options the same as your STATIC_URL Django setting." [maintainer](https://github.com/MrBin99/django-vite)
- **Vite version.** Spikes used Vite 8.3.8. The release date is **unverified**.

## V3: SSR and hydration of Svelte 5 from Rust

Pinned versions: svelte 5.57.3 (2026-10-26), `@sveltejs/kit` 3.2.0 (2026-11-10), `ssr_rs` 0.8.3 (2025-05-09), `deno_core` 0.413.0 (2026-10-21), `v8` 152.2.0 (2026-08-20), `rquickjs` 0.14.0 (2026-09-18), `boa_engine` 0.22.0 (2026-08-28). [registry: svelte](https://api.github.com/repos/sveltejs/svelte/releases/latest), [registry: kit](https://api.github.com/repos/sveltejs/kit/releases?per_page=8), [registry: ssr_rs](https://crates.io/api/v1/crates/ssr_rs), [registry: deno_core](https://crates.io/api/v1/crates/deno_core), [registry: v8](https://crates.io/api/v1/crates/v8), [registry: rquickjs](https://crates.io/api/v1/crates/rquickjs), [registry: boa](https://crates.io/api/v1/crates/boa_engine). The spike pinned `ssr_rs` to v8 135.1.1.

| Candidate | Verdict | Evidence |
|---|---|---|
| `ssr_rs` (V8) | Runs Svelte 5 `render()`. Last release 2025-05-09. `Ssr` is `!Send`, one instance per thread. Iterates only the first exported property, so export one function | [spike](spikes/s3-ssr/README.md), [maintainer](https://raw.githubusercontent.com/Valerioageno/ssr-rs/main/README.md) |
| `deno_core` | Not spiked. No Web APIs, `JsRuntime` is not `Send`. Verdict **unverified** for Svelte 5 | [official docs](https://docs.rs/deno_core/latest/deno_core/) |
| `rquickjs` (QuickJS) | Runs Svelte 5 `render()` with no missing API. The bundle holds `import("node:async_hooks")`, reached only for async SSR | [spike](spikes/s3-ssr/README.md) |
| `boa` | Not spiked. No Svelte SSR example found. **Unverified** | [official docs](https://docs.rs/boa_runtime/latest/boa_runtime/) |
| Node or Deno sidecar | Runs full SvelteKit unchanged. Rust becomes a proxy and supervisor. Inferred, not part of the design: a Rust framework adds little over `adapter-node` for this case | [official docs](https://svelte.dev/docs/kit/adapter-node) |
| Build-time prerender plus SPA | Works for pages identical for every user. Cannot render per-user data | [official docs](https://svelte.dev/docs/kit/page-options) |
| SPA shell with first-route JSON | Cheapest. Keeps the saved data round trip, loses first-paint HTML and no-JS use | [official docs](https://svelte.dev/docs/kit/single-page-apps) |
| Rust-native renderer | None found. The search was not exhaustive, so this is **unverified** as a universal claim | [source code](https://github.com/sunnyone/rust-js-ssr-exp) |

**What a Rust framework adds over `adapter-node`.** Single binary and no Node at runtime when an embedded engine is used. `adapter-node` already supplies routing, `load`, hooks, cookies, redirects, error pages, streaming and manifest preloads. [official docs](https://svelte.dev/docs/kit/adapter-node)

**Hydration.** Svelte reuses server HTML on `hydrate()`. Quote (summarised): "will reuse up any HTML rendered by Svelte's SSR output (from the render function) inside the target and make it interactive". [official docs](https://svelte.dev/docs/svelte/imperative-component-api) Warning text: "Hydration failed because the initial UI does not match what was rendered on the server". [official docs](https://svelte.dev/docs/svelte/runtime-warnings) The recovery claim (clear and re-mount) comes from a researcher's source read and search summaries, and is **unverified**. S3 saw clean recovery without a warning. A dev-mode client build also logged nothing, and no input triggered a hydration warning.

## V4: plugin architecture and publishing

- **Seam.** The axum docs give published middleware the shape of a `tower::Service` plus a `Layer`. [official docs](https://docs.rs/axum/latest/axum/middleware/index.html) (summarised). Route-owning plugins return a `Router` to merge or nest. Quote: "Merge the paths and fallbacks of two routers into a single Router. This is useful for breaking apps into smaller pieces and combining them into one." [official docs](https://docs.rs/axum/latest/axum/struct.Router.html) Only one router may hold a fallback, so a plugin must not set one. Use `route_layer` so an auth layer does not turn 404 into 401.
- **Plugin trait prior art.** Loco's `Initializer` has `before_run`, `after_routes(router, ctx) -> Router` and `check`. [source code](https://raw.githubusercontent.com/loco-rs/loco/master/src/app.rs)
- **Features versus crates.** Quote: "features should be _additive_." [official docs](https://doc.rust-lang.org/cargo/reference/features.html) Cargo unions features across the graph, so two implementations of one role belong in separate crates.
- **Semver.** Adding a required trait method is major. Use defaulted methods, sealed traits and `#[non_exhaustive]`. [official docs](https://doc.rust-lang.org/cargo/reference/semver.html) (summarised). axum 0.8.9 is pre-1.0, so axum types in a public API tie the crate's major version to axum's. [registry](https://crates.io/api/v1/crates/axum)
- **Sessions and auth.** `tower-sessions` 0.15.0 (2026-02-01) and `axum-login` 0.18.0 (2025-07-20). [registry](https://crates.io/api/v1/crates/tower-sessions), [registry](https://crates.io/api/v1/crates/axum-login) Cookie defaults and the `axum-login` to `tower-sessions` version match are **unverified**. Fleet already owns its session store (see Fleet fit).
- **WebAuthn.** `webauthn-rs` 0.6.2. [registry](https://crates.io/api/v1/crates/webauthn-rs) Its release dates and API are **unverified**.
- **OAuth BFF.** The RFC Editor lists "OAuth 2.0 for Browser-Based Applications" as RFC 10017, BCP 212, August 2026. [official docs](https://www.rfc-editor.org/info/rfc10017) The datatracker API still shows draft revision 27 with no RFC number. [official docs](https://datatracker.ietf.org/api/v1/doc/document/draft-ietf-oauth-browser-based-apps/) The sources conflict, and the date and BCP number are **unverified**. Quote (summarised): "This architecture is strongly recommended for business applications, sensitive applications, and applications that handle personal data." [official docs](https://datatracker.ietf.org/doc/draft-ietf-oauth-browser-based-apps/) Which OAuth client crate to use is **unverified**.
- **CSRF and websockets.** `axum_csrf` 0.12.0 (2026-10-22) exists. [registry](https://crates.io/api/v1/crates/axum_csrf) Its design is **unverified**. The axum websocket docs say nothing about Origin checks, so the plugin must check `Origin` itself. [official docs](https://docs.rs/axum/latest/axum/extract/ws/index.html) That requirement is inference.
- **Typed contract.** `specta` 2.0.0-rc.28 (stable line 1.0.5), `ts-rs` 12.0.1, `utoipa` 6.0.0, `tonic-web` 0.14.9, `connectrpc` 0.9.1. [registry](https://crates.io/api/v1/crates/specta), [registry](https://crates.io/api/v1/crates/ts-rs), [registry](https://crates.io/api/v1/crates/utoipa), [registry](https://crates.io/api/v1/crates/tonic-web), [registry](https://crates.io/api/v1/crates/connectrpc) None was spiked and their API surfaces are **unverified**. Keep their types out of the core public API.
- **Other prior art.** `leptos_axum` 0.8.10 exposes an extension trait on `Router`. [official docs](https://docs.rs/leptos_axum/latest/leptos_axum/) `dioxus-fullstack` 0.7.10 and Tuono's axum integration were not read and are **unverified**. Config crates were not researched.
- **Architect layout.** Inferred, not part of the design: from the architect consult.
  - `bff-core`: the `Renderer` trait, request and output types, manifest types, no axum in the API.
  - `bff-axum`: embedded SPA service, dev proxy, CSP nonce layer, manifest tag injector. It re-exports axum and bumps its minor version with axum.
  - `bff-ssr-quickjs` and `bff-ssr-v8`: separate crates implementing `Renderer`.
  - `bff-auth`, `bff-ws`, `bff-csrf`: plugins.
  - `bff-contract`: deferred until specta 2 and its peers stabilise.
  - The framework crate takes the app's `RustEmbed` type and ships no assets.

## SSR pitfalls

| # | Challenge | Finding | Severity | Evidence |
|---|---|---|---|---|
| 1 | Compile outputs, `hydrate()` and mismatch | Two compiles (server and client). Mismatch recovery by re-mount is claimed in docs and search summaries. S3 produced no warning on forced mismatches and the DOM took client values | Medium | [spike](spikes/s3-ssr/README.md), [official docs](https://svelte.dev/docs/svelte/runtime-warnings) |
| 2 | Data transfer and XSS | `JSON.stringify` inside a `<script>` allows `</script>` breakout. S3 escapes `<`, U+2028 and U+2029 in Rust, and a test with `</script><img onerror=1>` passes. SvelteKit's own escaping is **unverified** | High if hand-rolled | [spike](spikes/s3-ssr/README.md), [official docs](https://svelte.dev/docs/svelte/hydratable) |
| 3 | Per-request state isolation | Reused engine leaks module-level state on V8 and QuickJS. Fresh instance fixes it at 21 ms (V8) or 4 ms (QuickJS) | High | [spike](spikes/s3-ssr/README.md), [official docs](https://svelte.dev/docs/kit/state-management) |
| 4 | Concurrency | `Ssr` is `!Send`, so one engine per thread with channels. Warm latency is microseconds. Pool sizing, queueing, backpressure and memory per isolate are **unverified** | Medium | [spike](spikes/s3-ssr/README.md), [maintainer](https://raw.githubusercontent.com/Valerioageno/ssr-rs/main/README.md) |
| 5 | Missing Web APIs | Svelte 5 `render()` ran on QuickJS with no polyfill. Only the sync path was tested. Async SSR reaches `import("node:async_hooks")` and is **unverified** | Medium | [spike](spikes/s3-ssr/README.md) |
| 6 | Build and distribution | V8 adds 48.1 MB and a prebuilt static library. The `v8` crate's own README says: "the crate size must be kept under 10 MiB in order to publish", yet crates.io reports 36.6 MB for 152.2.0, an unreconciled conflict. musl and arm64 builds were not run and are **unverified** | High for V8, low for QuickJS | [source code](https://raw.githubusercontent.com/denoland/rusty_v8/main/README.md), [registry](https://crates.io/api/v1/crates/v8/152.2.0) |
| 7 | Routing parity | Without SvelteKit, `load`, redirects, 404 and error pages, cookies and auth in the render path, streaming and modulepreload move into Rust. No spike covered any of them | High | [official docs](https://svelte.dev/docs/kit/adapter-node), [official docs](https://vite.dev/guide/backend-integration) |
| 8 | Maintenance | `ssr_rs` has no release since 2025-05-09. `rusty_v8` cadence is **unverified** (one release data point). Server and client bundles must come from the same Svelte version (**unverified**) | Medium | [registry](https://crates.io/api/v1/crates/ssr_rs), [registry](https://api.github.com/repos/denoland/rusty_v8/releases/latest) |

Added by the architect, not covered by a spike: no render timeout or memory limit for a runaway script, and no CSP-nonce run of SSR output under `script-src` without `unsafe-inline`.

## Comparison with SvelteKit option E

Option E facts come from `docs/design/ui-rewrite.md` and ADR 0072 on branch `feat/ui-sveltekit`, which is not merged into this branch. They were read at that branch's HEAD, commit c0682b4, on 2026-11-13.

| Axis | Rust framework (embed plus engine SSR) | SvelteKit option E |
|---|---|---|
| Artifacts | One binary. The server image gains the engine and the built bundle | Two images, `fleet-server` and `fleet-ui`. Distroless Node runtime |
| SSR cost | You build `load`, redirects, error pages, cookies, streaming and preload links in Rust. Engine adds 1.6 MB (QuickJS) or 48.1 MB (V8) | SvelteKit supplies them. Cost is the Node runtime and a per-request nonce CSP |
| Auth fit | Session, passkeys and own-only checks stay in Rust in the same process. No identity bridge | Session arm in `BearerAuth` is built on `feat/ui-sveltekit` and still needs a security review. About a dozen new RPCs (ADR 0072) |
| Build and CI | A Node step builds the client and SSR bundles. The Rust image build needs the built output (see decision 3) | A Node CI job and a second Dockerfile. `Dockerfile.fleet-server` unchanged |
| Maintenance | You maintain a framework and an engine binding. `ssr_rs` is stale, QuickJS is current | SvelteKit maintains the stack. You track kit 3.x and adapter-node |
| CSP | Nonce plumbing in Rust. SSR plus nonce was not run | Spike b in the design doc passed on a production build, with one tolerated `style-src-attr` report |
| Gains | One deployable, no gRPC-from-Node hop, no Node in production | Mature SSR, JS ecosystem, no-JS forms through form actions |
| Loses | Form actions and `use:enhance` equivalents, the SvelteKit ecosystem, maintained SSR routing | Single binary and one image |

Option E is built and spiked in its lane: the session arm is built, and the Connect-ES, nonce CSP and `Set-Cookie` pass-through spikes passed. The Rust framework has embed, proxy and render spikes only. Form handling for no-JS posts is **unverified** in the framework, and ADR 0072 states no-JS reads and forms as a reason for SSR.

## Fleet fit

Read from `CLAUDE.md`, `infra/`, ADRs 0069, 0071 and 0072, and `docs/design/ui-rewrite.md`. A framework would have to meet each requirement to replace `fleet-ui`.

| Requirement | Source | Framework status |
|---|---|---|
| Rust owns passkeys, `__Host-fleet_session` cookie (`Secure; HttpOnly; SameSite=Strict`), server-side session row, CSRF token | design doc, facts section | Met if the framework runs in `fleet-server`. It needs an auth plugin that wraps Fleet's existing store, not `tower-sessions` |
| Own-only checks per RPC (ADR 0071), `CLASSIFIED` table | ADR 0071, design doc | Unchanged if handlers stay in Rust |
| CSP `script-src 'self'`, no `unsafe-inline` or `unsafe-eval`, `no-store` on HTML | design doc | Needs the nonce layer and a browser test with SSR output. **Unverified** |
| Server rendering for no-JS reads and forms | ADR 0072 decision 1 | Needs the Rust-side routing, `load` and form handling. **Unverified** |
| tonic gRPC with bearer, internal listener 7071 session arm | design doc | The framework would share the process, so it needs no session arm |
| Distroless musl `fleet-server` image, no Node in the Rust build | design doc, `Dockerfile.fleet-server` | Needs a prebuilt `dist/` input and a musl-clean engine. V8 on musl is **unverified** |
| amd64 and arm64 images, Forgejo builds | design doc | `ssr_rs` and `rquickjs` cross-builds **unverified** |
| WebAuthn `rp_id` and origin stay the public host | design doc | Unchanged |
| 308 `#[sqlx::test]` page tests and 17 `tests/web_*.rs` files | design doc | Move with each port, as under option E |
| Private-pattern scan on tracked files | `CLAUDE.md` | Applies to any new crate |

## Open decisions

1. **Is server rendering still a Fleet requirement?**
   - Why now: ADR 0072 decision 1 records that the user requires SSR. The task brief for this lane calls SSR optional for the framework (not linked, **unverified**). The architect advised dropping SSR for Fleet and did not see the ADR.
   - Option A, SSR required: build the Rust routing layer and a QuickJS engine, or stay on option E. Cost: the Rust routing layer (no spike covered it, size **unverified**), or two images. Users keep no-JS reads and forms.
   - Option B, SSR dropped for Fleet: embed-only SPA from Rust. Cost: no-JS use ends, and ADR 0072 decision 1 is reopened. Gain: one image, no Node, smallest build.
   - Recommendation: keep SSR required for Fleet and keep option E, since no spike covered the routing layer SSR needs.
   - Blocked until answered: the architecture choice and every decision below.
2. **Build the framework as a standalone library at all?**
   - Why now: the user wants a publishable library, independent of Fleet.
   - Option A, build `bff-core` and `bff-axum` (embed, dev proxy, manifest, nonce layer, `Renderer` trait): spikes S1 and S2 cover embed, proxy and manifest tags. The nonce layer and `Renderer` trait are **unverified**. Cost: a pre-1.0 crate tied to axum 0.x.
   - Option B, do not build: use option E and publish nothing. Cost: the user's library goal is dropped.
   - Recommendation: A, in a separate workspace, on 0.x, with no Fleet dependency until a second consumer exists.
   - Blocked: crate creation and any ADR.
3. **How does the built frontend reach a Rust build with no Node?**
   - Why now: the 10 MB crate cap and docs.rs block a `build.rs` that runs `pnpm`, and `Dockerfile.fleet-server` has no Node stage.
   - Option A, the app embeds its own `dist/` and the framework ships none: framework stays small, apps carry a Node build step.
   - Option B, ship built `dist/` in the crate: consumers need no Node, the 10 MB cap binds.
   - Recommendation: A.
   - Blocked: the `Dockerfile.fleet-server` change and the framework's embed API.
4. **First SSR engine.**
   - Why now: S3 ran both.
   - Option A, QuickJS: +1.6 MB, 4 ms init, p99 133 µs at 200 items, pure-C bindings; musl and arm64 builds **unverified**. Cost: p50 is about 5x slower than V8 at 200 items (97 µs against 18 µs).
   - Option B, V8: +48.1 MB, 21 ms init, `ssr_rs` stale since 2025-05-09, musl and arm64 unverified.
   - Recommendation: A. Blocked: the `bff-ssr-*` crate and the musl image check.
5. **Engine isolation policy.**
   - Why now: S3 shows module-level state leaks on a reused engine.
   - Option A, fresh engine per render: no leak. Cost: 4 ms (QuickJS) or 21 ms (V8) per request.
   - Option B, reuse and ban module-level mutable state with a lint: lowest latency, relies on app discipline.
   - Recommendation: A for the first release.
   - Blocked: the `Renderer` implementation.

## Candidate ADRs

Not written. Listed from the architect consult:

1. Embed-first, with SSR as an optional separate crate.
2. QuickJS as the first SSR engine, V8 separate.
3. Fresh engine per render and a worker-thread model for `!Send`.
4. The `Renderer` trait as the SSR seam, in an axum-free crate.
5. Crate split and semver policy, including the axum coupling.
6. Assets live in the app, not in the framework crate.
7. Plugins own security-sensitive behaviour, the core owns none.
8. Deferring the typed contract.
9. Fleet adoption versus option E, as an amendment to or supersession of ADR 0072.

## Read more

- V1 embedding: [official docs, Cargo Book build scripts](https://doc.rust-lang.org/cargo/reference/build-scripts.html)
- V2 Vite: [official docs, Vite backend integration](https://vite.dev/guide/backend-integration)
- V3 SSR: [official docs, SvelteKit adapter-node](https://svelte.dev/docs/kit/adapter-node)
- V4 plugins: [official docs, axum Router](https://docs.rs/axum/latest/axum/struct.Router.html)
- V4 OAuth BFF: [official docs, RFC 10017](https://www.rfc-editor.org/info/rfc10017)
