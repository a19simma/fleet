# Web UI rewrite: stack options

Status: design for decision. Draft ADR: `docs/adr/0072-web-ui-stack.md`. No code is written.

The user wants the Topcoat UI replaced by a SvelteKit frontend or by a BFF with a Rust backend. This document compares four options, lists what the codebase forces on each, and recommends one.

## Facts that constrain every option

Source for each: local code, read 2026-11-12 at commit 8c493c7.

- **No JSON or gRPC-web API exists.** `fleet.proto` has 17 services and about 113 RPCs. They use bearer-token gRPC only. `BearerAuth` reads the `authorization` header and never the cookie (`src/auth.rs`). `Dispatch` sends a request to gRPC only for `application/grpc` on a `/fleet.v1.` path (`src/web/dispatch.rs`).
- **Web pages call the Store, services or raw SQL in process.** They never call gRPC. Tokens, passkeys and most Work, Catalog, Capability and Box token reads have no RPC.
- **The only JSON routes are the passkey ceremony routes** (`/passkey/*`). The add flow already sends `x-csrf-token`.
- **`store::boxes_page` and `store::jobs_page` are called by no page.** Only `tests/store_pages.rs` uses them. They are ready read models for a JSON API under any option.
- **Session.** Cookie `__Host-fleet_session`, `Secure; HttpOnly; SameSite=Strict`, SHA-256 of the id in `web_sessions`, with a per-session CSRF token compared in constant time. The router pins the origin.
- **CSP.** `default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'`, plus `no-store` on every web response. A unit test forbids `'unsafe-inline'` and `'unsafe-eval'`.
- **Release.** `release.yml` ships `fleetd` and CLI tarballs and `install.sh` (box side). The server ships as a distroless musl image from `Dockerfile.fleet-server` through `image.yml`. That Dockerfile copies only `Cargo.toml`, `Cargo.lock` and `crates/` and has no Node stage. `ui.css` is a committed build output checked by `mise run css:check`.
- **Tests.** 17 `tests/web_*.rs` files hold 308 `#[sqlx::test]` cases. They bind a socket, seed `web_sessions` rows in SQL, send raw HTTP and assert on HTML, status, `Location` and database state. `tests/owner_reads.rs` holds the `CLASSIFIED` table that every RPC must appear in.

## Research findings

### SvelteKit (3.2.0, Svelte 5)

All items are labelled by kind. "Relayed" means the fetch tool summarised the page, so spot-check before relying on it.

- adapter-static emits static files and needs no runtime. [official docs](https://svelte.dev/docs/kit/adapter-static)
- An SPA is adapter-static with a `fallback` page plus `ssr = false`. [official docs](https://svelte.dev/docs/kit/single-page-apps)
- adapter-node emits a standalone server. [official docs](https://svelte.dev/docs/kit/adapter-node)
- Form actions need a server. Quote: "Pages with [actions](form-actions) cannot be prerendered, because a server must be able to handle the action `POST` requests." [official docs, relayed](https://svelte.dev/docs/kit/page-options)
- The CSP bootstrap is the hard part. `csp.js` has `this.#use_hashes = mode === 'hash' || (mode === 'auto' && prerender)`. [source code, relayed](https://raw.githubusercontent.com/sveltejs/kit/main/packages/kit/src/runtime/server/page/csp.js) Nonces on prerendered pages are refused: "using nonces with prerendered pages is insecure and therefore forbidden." [official docs, relayed](https://svelte.dev/docs/kit/configuration#csp)
- A static build cannot satisfy plain `script-src 'self'`, because the inline bootstrap script is present. `csr: false` removes it and also removes all JS. [source code, relayed](https://raw.githubusercontent.com/sveltejs/kit/main/packages/kit/src/runtime/server/page/render.js)
- Hash mode on a prerendered page delivers the CSP in a `<meta>` tag, where `frame-ancestors` is ignored. A second header-level `script-src 'self'` still blocks the inline script, because both policies apply. [maintainer-adjacent user report, issue #11009](https://github.com/sveltejs/kit/issues/11009)
- The built-in CSRF check is origin comparison in `respond.js`. `csrf.checkOrigin` is deprecated and removed in v3.0 in favour of `trustedOrigins`. [source code, relayed](https://raw.githubusercontent.com/sveltejs/kit/main/packages/kit/src/runtime/server/respond.js)
- Testing: `sv add playwright` adds the config and a demo test. Vitest with Testing Library covers components. [official docs](https://svelte.dev/docs/cli/playwright)
- SPA cost, quote: "makes your app inaccessible to users if JavaScript fails or is disabled". [official docs, relayed](https://svelte.dev/docs/kit/single-page-apps)

Unverified: whether Svelte transitions under `style-src 'self'` need a hash (the fixed `style-src-elem` hash in `csp.js` suggests Svelte injects a style element); whether `style:` directives pass CSP (general CSP rules say CSSOM writes pass and markup `style=""` fails); the full `csrf.js` rules; the cookies API; `/docs/kit/testing` returned 404.

### Rust BFF (axum, tower)

- `rust-embed` 8.14.0 loads files at compile time in release and from disk in dev, and exposes `sha256_hash` per file. [official docs](https://docs.rs/rust-embed/latest/rust_embed/)
- `tower-http` `ServeDir` serves from disk with `fallback()` and precompressed variants. It does not embed. [official docs](https://docs.rs/tower-http/latest/tower_http/services/struct.ServeDir.html)
- `__Host-` cookies need `Secure`, no `Domain`, `Path=/`. [official docs](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Set-Cookie#cookie_prefixes) `tower-sessions` 0.15.0 defaults to name `id` and `SameSite::Strict`, and has no `__Host-` support beyond a comment. [source code](https://raw.githubusercontent.com/maxcountryman/tower-sessions/main/src/service.rs) Fleet already has its own session store, so the layer adds nothing.
- OWASP lists a custom request header for AJAX and JSON APIs, Origin and Referer checks, and the signed double-submit cookie. It discourages the naive double-submit. [official docs](https://cheatsheetseries.owasp.org/cheatsheets/Cross-Site_Request_Forgery_Prevention_Cheat_Sheet.html)
- `tonic-web` 0.14.9 serves gRPC-web only, not JSON. Quote: "Enables tonic servers to handle requests from `grpc-web` clients directly, without the need of an external proxy." [source code](https://github.com/hyperium/tonic/tree/master/tonic-web)
- `connectrpc` 0.9.1 is the official Connect Rust implementation. It serves Connect, gRPC and gRPC-Web with JSON or binary protobuf, and replaces tonic instead of wrapping it. MSRV 1.88. Pre-1.0. [source code](https://raw.githubusercontent.com/connectrpc/connect-rust/main/README.md) `connectrpc-axum` mixes Connect with tonic and says it is not for production. [source code, search result](https://crates.io/crates/connectrpc-axum) `tonic-rest` 0.1.5 generates axum handlers from `google.api.http` annotations and is young. [source code, search result](https://crates.io/crates/tonic-rest)
- Type sharing: `ts-rs` 12.0 parses serde attributes. [source code](https://github.com/Aleph-Alpha/ts-rs) `specta` is pre-1.0: "The Specta exporter crates are pre-1.0 and actively developed, and their maturity varies widely". [source code](https://github.com/specta-rs/specta) `utoipa` 6.0.0. [source code](https://crates.io/api/v1/crates/utoipa)

Unverified: ETag and Last-Modified behaviour of `ServeDir`; `include_dir`; `ts-proto`; `openapi-typescript`; any maintainer statement on hand-rolled sessions. The `connectrpc`, `tonic-rest` and `rest_over_grpc` lines come from search snippets.

## What the research changes

1. **Session and CSRF stay in Rust under every SvelteKit option that is not B.** Fleet's session table, cookie and CSRF token already exist. Option B would split them across a Node process.
2. **The CSP rule needs a decision.** A SvelteKit static build emits an inline bootstrap script. Three ways out: relax `script-src` with the build's hash (the Rust server reads the hash from the build output and writes it into the header), post-process `index.html` to move the bootstrap into a file, or accept a meta-tag CSP. The first keeps the header single and strict. Inference, not part of the design: the Rust server can compute the sha256 of each inline script at startup from the embedded `index.html`, so the header never goes stale.
3. **gRPC-web does not remove the API work.** Pages need page-shaped reads (boxes, jobs filters, tokens, work graph) that no RPC offers. A gRPC-web layer would also let a cookie session reach all 113 RPCs and force a classification of each under cookie auth.

## Options

### A: SvelteKit SPA served by the Rust server, JSON API from Rust

- **Auth and session.** The SPA calls `GET /api/session`, which returns the user and the CSRF token. It sends `x-csrf-token` on every non-GET. A 401 sends the browser to the login page. The passkey JSON routes stay.
- **CSP.** Header carries the bootstrap hash. Hashes come from the embedded `index.html`. `style-src 'self'` stays if the style checks pass in a browser test.
- **Build and release.** Embed `ui/build` with `rust-embed`. `Dockerfile.fleet-server` gains a Node stage. Still one binary and one image. `install.sh` is untouched, since it serves boxes only.
- **Tests.** API tests keep the harness and rewrite HTML assertions to JSON. Add Vitest for components and Playwright with a CDP virtual authenticator for login, a CSP-violation listener and axe.
- **Accessibility.** Rebuilt by hand: focus on route change, titles, live regions. No-JS support ends.
- **Migration of the page tests.** The 308 cases keep their setup, owner-scoping and CSRF scenarios. The rendering assertions move to component or Playwright tests.
- **Own-only rules.** Each `/api` handler calls the same Store method the page used. A new classification table, modelled on `CLASSIFIED`, lists every route.
- **Effort.** High. The API surface is the larger half.
- **Wave C.** Store queries, `Status`, ADR 0070 and 0071 and the `DESIGN.md` tokens survive. Topcoat render code dies.

### B: SvelteKit with a Node server as BFF in front of the Rust API

- **Auth and session.** Node would own the cookie. It then needs a credential for the Rust API: a service token that acts for a user, or a forwarded cookie. The first is a new impersonation path that the own-only rules must not allow. The second splits the session across two processes.
- **CSP.** SSR can use nonces, but two servers now emit security headers.
- **Build and release.** Two artifacts and a Node runtime in the image. Breaks the single-binary model.
- **Tests.** As A, plus a Node-to-Rust contract test.
- **Accessibility.** SSR keeps no-JS pages for reads, and form actions work. This is the one option that preserves progressive enhancement with SvelteKit.
- **Own-only rules.** Enforcement stays in Rust only if Node forwards the user identity unchanged. Any Node-side shortcut weakens it.
- **Effort.** Highest.
- **Wave C.** As A.
- **Recommendation.** Reject. SSR buys nothing for a login-gated operator console, and it doubles the trusted surface.

### C: Rust BFF (axum) owning session and CSRF, serving a SvelteKit static build

- In this repo the Rust server already is the session owner and the process that serves static assets. C then equals A. C differs only if the BFF is a separate Rust process in front of the server. That adds a hop, a second deploy and a second origin policy, and gains nothing, since the Store is in process today.
- **Variant C2: Connect RPC for the API.** Replace tonic with `connectrpc` and get JSON over the existing proto. This is pre-1.0, replaces the transport under all 113 RPCs and every box and CLI client, and still lacks the page-shaped reads. Reject for now.
- **Recommendation.** Fold C into A. Record the Connect variant as considered and rejected.

### D: Keep Topcoat and finish the redesign (baseline)

- **Auth, CSP, build, tests.** Unchanged. Everything in ADR 0041, 0042, 0051, 0062 and 0070 holds.
- **Accessibility.** Server HTML, works without JS.
- **Own-only rules.** Unchanged and already tested.
- **Effort.** Lowest. Merge wave C as it stands, after review.
- **Cost.** Topcoat is pre-1.0 and pinned at `=0.11.0`. Class names must be literal strings. The assets pipeline is `include_str!`. ADR 0041 already names axum with maud as the fallback if Topcoat fails.
- **Wave C.** Merge.

### Comparison

| | A (with C) | B | D |
|---|---|---|---|
| Session owner | Rust, unchanged | Node plus Rust | Rust, unchanged |
| CSP | Hash in header, needs a build-output reader | Nonces plus a second header source | Unchanged, strict |
| Artifacts | One binary, one image | Two artifacts, Node runtime | Unchanged |
| New API surface | Yes, large | Yes, large | None |
| No-JS | Lost | Kept for reads and forms | Kept |
| Page tests | Rework, count grows | Rework plus contract tests | Keep |
| Own-only risk | New classification table | Identity forwarding | None |
| Effort | High | Highest | Lowest |
| Wave C | Store and tokens kept, render dropped | Same | Merged |

## Recommendation

If the driver is client-side interactivity (live job tail, filtering, rich tables), choose A, with C folded in, and migrate page by page behind the existing dispatcher. Keep Topcoat routes alive until each page has an API test and a Playwright smoke test.

If the driver is only the Topcoat pre-1.0 risk, choose D now and use the ADR 0041 fallback (axum with maud) when needed. That costs far less than any SvelteKit option.

Reject B. Both options need the user's answer to decision 1 below before work starts.

## Plan if A is chosen

1. Accept the ADR with the amendments to 0041, 0051, 0062 section 3, 0070 and 0042.
2. Add an `/api` router behind `Dispatch`. It resolves the cookie to the same `Caller` as gRPC, checks CSRF and Origin, calls Store methods, and has a route classification test.
3. Return `Status` as a closed enum so the seven-status vocabulary has one source.
4. Scaffold `ui/` with SvelteKit, adapter-static and SPA fallback, Tailwind 4, daisyUI and the `DESIGN.md` tokens. Add the embed route, the hash CSP and a cache split: `immutable` for hashed assets, `no-store` for `index.html` and `/api`.
5. Port Login and the shell, then Boxes and Jobs, then Setup pages, then Access and Work.
6. Add the Node stage to `Dockerfile.fleet-server`, a UI build and Playwright job to CI, and remove Topcoat, `passkey.js` and the `css:check` task last.

## Stopped wave C worktrees

Read `ui-c1` to `ui-c4` and `ui-d1` for intent only. Under D, merge them after review. Under A, discard the render code and port the intent (tokens, `/boxes`, restyled pages, jobs list) into Svelte components.

## Open decisions

See the numbered list in `docs/adr/0072-web-ui-stack.md`.
