# Web UI rewrite: stack options

Status: design for decision, revised after the user answered decision 1. Draft ADR: `docs/adr/0072-web-ui-stack.md`. No code is written.

The user wants the Topcoat UI replaced by a SvelteKit frontend or by a BFF with a Rust backend. This document compares five options, lists what the codebase forces on each, and recommends one.

**Answered by the user:** the driver is the JavaScript ecosystem, the Node runtime cost is accepted, and server rendering is required. D is the baseline only. E leads unless a hard blocker appears. E is defined below as the reading of the user's label. The message that named it arrived cut off, so confirm the definition.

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

## Further research (SvelteKit SSR on Node)

Source labels: source code, official docs, maintainer, blog. Items marked unverified were not run.

- **Nonce.** One 16-byte random value per request. Quote: `const array = new Uint8Array(16); function generate_nonce() { crypto.getRandomValues(array); return base64_encode(array); }` [source code](https://raw.githubusercontent.com/sveltejs/kit/main/packages/kit/src/runtime/server/page/csp.js). It lands on the bootstrap script and on inline `<style>` elements: `csp.script_needs_nonce ? ` nonce="${csp.nonce}"` : ''` [source code](https://raw.githubusercontent.com/sveltejs/kit/main/packages/kit/src/runtime/server/page/render.js). SvelteKit appends the nonce source to the `script-src` you configure, so `script-src 'self'` plus a nonce works for scripts. Not run end to end, unverified.
- **Prerender.** Quote: "Using nonces with prerendered pages is insecure and therefore forbidden." [official docs](https://svelte.dev/docs/kit/configuration). Under SSR nothing is prerendered, so nonce mode applies.
- **`style=` attributes.** Nonces apply to elements only. An open issue says SvelteKit wrongly adds nonces to `style-src-attr`. [maintainer repo issue #15220](https://github.com/sveltejs/kit/issues/15220). Markup must carry no `style=` attribute under `style-src 'self'`.
- **Transitions.** Whether Svelte 5 transitions inject a `<style>` element or use the Web Animations API is unverified. `style:` directives write through the CSSOM, which CSP does not block (reasoning only, unverified). Gate: a Chromium and Firefox test with violation reporting.
- **Dev mode.** SvelteKit strips nonces and hashes and adds `unsafe-inline` in dev, so CSP behaviour must be judged on a production build. [source code, search result](https://github.com/sveltejs/kit/issues/9368)
- **Caching.** No SvelteKit rule found. A cached HTML response replays an old nonce, so Node must send `Cache-Control: no-store` on HTML. Inference, not part of the design.
- **Cookie defaults.** `httpOnly: true, path: '/', sameSite: 'lax', secure: !__SVELTEKIT_DEV__ && !(url.hostname === 'localhost' && url.protocol === 'http:')` [source code](https://raw.githubusercontent.com/sveltejs/kit/main/packages/kit/src/runtime/server/cookie.js). `__Host-` handling is left to the browser. No SvelteKit confirmation found, unverified: test it in a real browser.
- **`event.fetch`.** Cookies forward to same-origin and subdomain URLs only. For anything else set the header in `handleFetch`. [official docs](https://svelte.dev/docs/kit/hooks)
- **Built-in CSRF.** `csrf.js` checks POST, PUT, PATCH and DELETE with a form content type or no content type, when the request origin differs from the app origin. `application/json` is outside the check. [source code](https://raw.githubusercontent.com/sveltejs/kit/main/packages/kit/src/runtime/server/csrf.js) Form actions are covered. JSON `fetch` calls are not. `checkOrigin` is removed in SvelteKit 3 in favour of `csrf.trustedOrigins`. [official docs](https://svelte.dev/docs/kit/migrating-to-sveltekit-3)
- **Behind a proxy.** Set `ORIGIN`, or `PROTOCOL_HEADER` and `HOST_HEADER`, only when a proxy you control sets them. [official docs](https://svelte.dev/docs/kit/adapter-node)
- **Docker.** adapter-node needs the build output, `package.json` and production `node_modules`. SvelteKit 3 needs Node 22.17 or newer. The distroless project's own example builds on `node:22` and runs on `gcr.io/distroless/nodejs22-debian13`. [source code](https://github.com/GoogleContainerTools/distroless/blob/main/examples/nodejs/Dockerfile) Distroless has no shell, so it cannot host a supervisor. Docker recommends one service per container. [official docs](https://docs.docker.com/engine/containers/multi-service_container/) Unverified: that the distroless tag ships Node 22.17 or newer, and the runtime image size.
- **Forgejo release.** `actions/forgejo-release` uploads every file in `release-dir`. [official docs, search summary](https://code.forgejo.org/actions/forgejo-release) No source found for a Node plus Rust release convention.
- **Reaching tonic from Node.** `connectrpc` 0.9.1 is a replacement server and no part of option E. A Node client for the existing tonic server (grpc-js, or a Connect-ES gRPC transport over HTTP/2) was not researched. Unverified, and the first spike under E.

Earlier findings on `tonic-web`, `connectrpc`, `rust-embed`, OWASP CSRF and `ts-rs` stand as written in the previous revision (`git show 65fc006:docs/design/ui-rewrite.md`).

## Options A to D (earlier revision, kept for the record)

#### A: SvelteKit SPA served by the Rust server, JSON API from Rust

- **Auth and session.** The SPA calls `GET /api/session`, which returns the user and the CSRF token. It sends `x-csrf-token` on every non-GET. A 401 sends the browser to the login page. The passkey JSON routes stay.
- **CSP.** Header carries the bootstrap hash. Hashes come from the embedded `index.html`. `style-src 'self'` stays if the style checks pass in a browser test.
- **Build and release.** Embed `ui/build` with `rust-embed`. `Dockerfile.fleet-server` gains a Node stage. Still one binary and one image. `install.sh` is untouched, since it serves boxes only.
- **Tests.** API tests keep the harness and rewrite HTML assertions to JSON. Add Vitest for components and Playwright with a CDP virtual authenticator for login, a CSP-violation listener and axe.
- **Accessibility.** Rebuilt by hand: focus on route change, titles, live regions. No-JS support ends.
- **Migration of the page tests.** The 308 cases keep their setup, owner-scoping and CSRF scenarios. The rendering assertions move to component or Playwright tests.
- **Own-only rules.** Each `/api` handler calls the same Store method the page used. A new classification table, modelled on `CLASSIFIED`, lists every route.
- **Effort.** High. The API surface is the larger half.
- **Wave C.** Store queries, `Status`, ADR 0070 and 0071 and the `DESIGN.md` tokens survive. Topcoat render code dies.

#### B: SvelteKit with a Node server as BFF in front of the Rust API

- **Auth and session.** Node would own the cookie. It then needs a credential for the Rust API: a service token that acts for a user, or a forwarded cookie. The first is a new impersonation path that the own-only rules must not allow. The second splits the session across two processes.
- **CSP.** SSR can use nonces, but two servers now emit security headers.
- **Build and release.** Two artifacts and a Node runtime in the image. Breaks the single-binary model.
- **Tests.** As A, plus a Node-to-Rust contract test.
- **Accessibility.** SSR keeps no-JS pages for reads, and form actions work. This is the one option that preserves progressive enhancement with SvelteKit.
- **Own-only rules.** Enforcement stays in Rust only if Node forwards the user identity unchanged. Any Node-side shortcut weakens it.
- **Effort.** Highest.
- **Wave C.** As A.
- **Recommendation.** Superseded: the user requires SSR. Option E keeps B's SSR and removes its session split.

#### C: Rust BFF (axum) owning session and CSRF, serving a SvelteKit static build

- In this repo the Rust server already is the session owner and the process that serves static assets. C then equals A. C differs only if the BFF is a separate Rust process in front of the server. That adds a hop, a second deploy and a second origin policy, and gains nothing, since the Store is in process today.
- **Variant C2: Connect RPC for the API.** Replace tonic with `connectrpc` and get JSON over the existing proto. This is pre-1.0, replaces the transport under all 113 RPCs and every box and CLI client, and still lacks the page-shaped reads. Reject for now.
- **Recommendation.** Fold C into A. Record the Connect variant as considered and rejected.

#### D: Keep Topcoat and finish the redesign (baseline)

- **Auth, CSP, build, tests.** Unchanged. Everything in ADR 0041, 0042, 0051, 0062 and 0070 holds.
- **Accessibility.** Server HTML, works without JS.
- **Own-only rules.** Unchanged and already tested.
- **Effort.** Lowest. Merge wave C as it stands, after review.
- **Cost.** Topcoat is pre-1.0 and pinned at `=0.11.0`. Class names must be literal strings. The assets pipeline is `include_str!`. ADR 0041 already names axum with maud as the fallback if Topcoat fails.
- **Wave C.** Merge.


## Option E (lead): SvelteKit SSR on Node, Rust owns identity and data

E is B with the session kept in Rust. Node renders pages and calls the Rust server over gRPC. Rust keeps passkeys, sessions, CSRF tokens and every own-only check.

### Topology

- Node (adapter-node) is the public origin. It forwards `/passkey/*` and the device and setup routes to the Rust web port unchanged, including `Set-Cookie`, so the cookie is still created by Rust. The WebAuthn origin and `rp_id` are the Node-facing public origin.
- During migration, Node also proxies any path it has not yet implemented to the Rust Topcoat router. That gives a strangler with one origin. Unverified: streaming and `Set-Cookie` pass-through of a proxy written in `hooks.server`.
- Node calls the Rust gRPC port over the internal network. gRPC and the Topcoat pages stay on their current port.

### Identity bridge

Today `BearerAuth` resolves `authorization: Bearer` to `Caller { user_id, is_admin }` per request with no cache. It never reads the cookie. E adds one arm.

1. The browser sends `__Host-fleet_session` to Node.
2. In `handle`, Node calls the new `FleetSession.GetSession` with the cookie value in gRPC metadata `x-fleet-session`. Rust joins `web_sessions` and `users`, checks idle and absolute expiry, and returns the user, `is_admin` and the CSRF token. Node keeps that in `event.locals` for the request only and stores nothing.
3. For each later RPC, Node forwards `x-fleet-session`. For every non-read RPC it also forwards `x-fleet-csrf`, taken from the form or the `x-csrf-token` header the browser sent. `BearerAuth` gains a session arm that resolves the same `Caller` and compares the CSRF token with `constant_time_eq`. It reads `is_admin` per request, as the token path does.
4. The session arm reaches only the client-scope services. It never reaches `FleetIngest` or `FleetWorker`, and it is never a `BoxCaller`.
5. Every handler stays unchanged. Own-only scoping lives where it lives today (ADR 0071, 0015, 0052).

Why this shape: Node holds no credential that can act as an arbitrary user, so a Node compromise yields only sessions it can already see in requests. The rejected alternative is a service credential plus a trusted `x-user` header, which makes Node an impersonation oracle and puts every own-only rule behind Node's honesty.

Consequences and risks:
- The session id becomes a bearer secret on the gRPC path. Node never logs it. `fleet-server` reads it only on the internal listener (`FLEET_INTERNAL_LISTEN`, port 7071, reached by no route), logs a refusal with only the peer and the status code, and prints `GetSessionReply.csrf` as `<redacted>` in `Debug` (ADR-0042).
- `FleetEdit.DecideEdit`, `FleetEnvironments` and `FleetBoxTokens` demand a user caller. A session names a person, so they accept the session arm (decision 8, option one, built). ADR-0066, ADR-0067 and ADR-0069 record it.
- The admin services accept an API token or a session whose user is admin, with `is_admin` read per request (decision 8, option one, built).
- A security review of the new arm is required before merge.

### Cookie and CSRF

- Rust creates and clears the cookie, so the existing `__Host-` attributes (`Secure; HttpOnly; SameSite=Strict`) stay. Node never sets it with `cookies.set` and does not need the SvelteKit default `lax`.
- All mutations go through SvelteKit form actions. SvelteKit's origin check covers them. Any client-side `fetch` that mutates sends `x-csrf-token`, and Node's `handle` hook rejects a mutating request without it, because the built-in check skips `application/json`.
- Rust remains the authority. It verifies the CSRF token in the session arm on every non-read RPC, so a bug in Node's checks cannot open a hole.
- `ORIGIN` is set explicitly. Forwarded headers are trusted only from the front proxy.

### CSP with SSR nonces

- The header is built in `hooks.server` with `kit.csp.mode: 'nonce'`. Target: `default-src 'self'; script-src 'self' 'nonce-…'; style-src 'self' 'nonce-…'; img-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'`. Header delivery keeps `frame-ancestors`, which a `<meta>` tag would drop.
- Every HTML response is `no-store`.
- No inline `style=` attributes in markup, including from daisyUI components and Svelte `style:` string attributes. A browser test with violation reporting fails the build on any CSP violation.
- The unit test that forbids `'unsafe-inline'` and `'unsafe-eval'` moves to the Node codebase.
- `'unsafe-inline'` cannot be added as a fallback. Browsers ignore it once a nonce is present, and SvelteKit adds it in dev only.
- Hard-blocker check: none found. The transition risk is resolved by spike b: Svelte 5 transitions run through the Web Animations API and raise no violation (decision 4).

### Build and release

- New `Dockerfile.fleet-ui`: a build stage on the digest-pinned `fleet-ui-builder` image (`npm ci` baked in, ADR-0114) that runs the build and `npm prune --omit=dev`, then runtime `gcr.io/distroless/nodejs24-debian13:nonroot`, `CMD ["build/index.js"]`. Both base images are pinned by digest.
- `image.yml` gains a second image job family for `fleet-ui` with the same tag scheme as `fleet-server`. Two images, two containers, one front. Rejected: Node and the Rust binary in one image, because distroless has no shell for a supervisor and Docker recommends one service per container.
- `Dockerfile.fleet-server` is unchanged. No Node enters the Rust build, and `cargo build` needs no Node.
- `release.yml` is unchanged. It ships box tarballs and `install.sh`, and the server already ships as an image only.
- `mise run css:check` and the committed `ui.css` stay while Topcoat pages exist, and go when the last one does. The Svelte build owns its own CSS.
- CI gains a Node job: lint, `svelte-check`, Vitest, build, Playwright against a real server and database.

### Tests

- Rust: each new RPC gets handler tests with `#[sqlx::test]` and an entry in `CLASSIFIED` in `tests/owner_reads.rs`. The session arm gets tests for expiry, idle timeout, revoked session, wrong CSRF, missing CSRF on a write, an absent CSRF on a read, the box scope refusal and the hostile-input table for the two metadata headers.
- Node: Vitest for load functions and actions against a fake gRPC client. Playwright with a CDP virtual authenticator for passkey login, with an axe check and a CSP-violation listener.
- The 308 page tests keep running against the Topcoat pages until each page migrates. A page's tests then become RPC tests (same owner scenarios, JSON-free) plus one Playwright smoke test. HTML assertions are deleted with the page.

### Accessibility

SSR returns real HTML, so reads and forms work with scripts disabled. `use:enhance` adds JS enhancement. This is the property that A lost.

### Own-only rules

Unchanged in Rust. Node never filters rows. A Svelte page that shows more than the RPC returned is impossible by construction. Svelte never uses `{@html}`, and the server keeps sanitising text (ADR 0063).

### Effort

Highest of the five by line count, but the largest cost is the new RPCs and the auth arm, which are Rust work the other options also need in some form.

### Wave C

Store read models, `Status`, `DESIGN.md` tokens and ADRs 0070 and 0071 stay. Topcoat render code and `ui-c1` to `ui-c4` and `ui-d1` render edits are dropped.

## New RPC list

Existing coverage is from `fleet.proto` at this commit. "Verify" means the researcher's page map and the proto disagree or I did not read the handler.

| Need | RPC | Status | Class |
|---|---|---|---|
| Resolve cookie to user, admin flag, CSRF | `FleetSession.GetSession` | new | session |
| Sign out (revoke this session) | `FleetSession.EndSession` | new | session |
| Boxes page (own Boxes plus own token-only names, ADR 0071) | `FleetBoxes.ListBoxesPage` over `list_boxes_page` | new, read model exists | scoped |
| Jobs page with filters, archive tab | `FleetJobs.ListJobsPage` over `list_jobs_page` | new, read model exists | scoped |
| Job detail with summary | `FleetJobs.GetJob` | exists, fills `summary` when one is stored (`tests/jobs_rpc.rs`) | scoped |
| Transcript, timing, shell log | `ReadTranscript`, `GetJobTiming`, `StreamShellLog` | exist | scoped |
| API tokens: list, create, revoke | `FleetAccount.ListApiTokens`, `CreateApiToken`, `RevokeApiToken` | new | scoped to caller |
| Passkeys: list, delete | `FleetAccount.ListPasskeys`, `DeletePasskey` | new | scoped to caller |
| Device code | `FleetAccount.CreateDeviceCode` | new | scoped to caller |
| Passkey ceremonies (login, setup, enroll, add) | none, stay HTTP routes proxied through Node | stay | public or session |
| Box tokens | `IssueBoxToken`, `ListBoxTokens`, `RevokeBoxToken` | exist (the earlier page map listed no list RPC; the proto has `ListBoxTokens`) | scoped |
| Profile detail and selection | `FleetProfiles.GetProfile`, `ListProfiles`; selection | deferred: the Profiles pages stay proxied Topcoat pages, no selection RPC yet | global |
| Catalog detail | none | dropped: ADR-0078 removed the Catalog and its pages | global |
| Capabilities | `ListCapabilities`, `GrantCapability`, `RevokeCapability` | exist | admin |
| Work project, items, graph, locks, defers | `FleetWork` (20 RPCs) | verify that graph and lock views need no new RPC | scoped |
| Retro, pitfalls, edits | `FleetRetro`, `FleetEdit` | exist | scoped |
| Environments | `FleetEnvironments` (12 RPCs) | exist | scoped |
| Repos, remotes, credentials | `FleetRepos`, `FleetHosts`, `FleetCredentials` | exist | scoped or admin |
| Submit job form | `SubmitJob` | exists | scoped |

Each new RPC needs a `CLASSIFIED` entry in `tests/owner_reads.rs`, a row in the ADR-0042 table and an owner-scope test with an out-of-scope read that returns one fixed `NOT_FOUND`.

## Options compared

| | A (SPA, JSON API) | B (Node BFF, session split) | D (keep Topcoat) | E (SSR Node, Rust identity) |
|---|---|---|---|---|
| Fits the user's drivers | No SSR | Yes | No JS ecosystem | Yes |
| Session owner | Rust | Node plus Rust | Rust | Rust, bridged by metadata |
| CSP | Bootstrap hash in header | Nonces | Unchanged | Nonce in header, no-store |
| Artifacts | One binary | Two | Unchanged | Two images, server unchanged |
| New Rust work | JSON API | API plus impersonation | None | New RPCs plus session auth arm |
| No-JS | Lost | Kept | Kept | Kept |
| Own-only risk | Classification table | Identity forwarding | None | Auth arm needs security review |
| Effort | High | Highest | Lowest | Highest, mostly Rust RPCs |
| Wave C | Store kept | Same | Merged | Store kept |

C stays folded into A. The Connect RPC variant is still rejected.

## Recommendation

Choose E. The user's answer removes the case for A (no SSR) and D (no JS ecosystem). E beats B because the session and every own-only check stay in Rust. No hard blocker appeared. Three gates remain before building: the Node gRPC client spike, the browser CSP test on a production build, and the security review of the session arm.

## Plan if E is chosen

1. Accept the ADR. Amend 0041, 0042, 0051, 0062 section 3, 0066, 0067, 0069 and 0070.
2. Spike: a Node client calls `ListJobs` on the tonic server with a bearer token.
3. Add the session arm to `BearerAuth`, `FleetSession` and its tests, then run the five review agents on it.
4. Scaffold `ui/` with SvelteKit 3, adapter-node, nonce CSP and the front proxy for `/passkey/*` and unmigrated paths. Add the CSP violation test.
5. Add the read-model RPCs, then port Login and the shell, Boxes, Jobs, then Setup, Access and Work.
6. Add `Dockerfile.fleet-ui`, the image job and the Node CI job. Remove Topcoat, `passkey.js` and `css:check` last.

## Build plan

Working defaults: option one of ADR 0072 decisions 2 to 8 until the user answers. An admin session reaches admin RPCs, with `is_admin` read on every request. The Node to Rust gRPC hop is plaintext inside the cluster. Only Forgejo builds images.

1. Spikes, gating every later slice (results below).
2. Session arm in `BearerAuth` (`crates/fleet-server/src/auth.rs`): `Scope::Session` built from `web_sessions` and `users`, CSRF on writes, `FleetIngest` and `FleetWorker` refused, session and bearer together refused, neither header logged, the session read only on the internal listener. Tests first in `tests/session_arm.rs`, each refusal asserting its fixed reason.
3. New RPCs, one commit per page group. Each RPC gets its `CLASSIFIED` row in `tests/owner_reads.rs` first, then a handler test with an out-of-scope `NOT_FOUND`, then the code.
4. `ui/`: SvelteKit with adapter-node, nonce CSP, `no-store` on HTML, explicit `ORIGIN`, proxy fallback to Rust for unported paths. Pages port in this order: login and shell, Boxes, Jobs, Account and tokens, Setup, Profiles and Catalog, Access, Environments, Work. A Topcoat page goes only after its port has RPC tests and a Playwright smoke test.
5. `Dockerfile.fleet-ui`, a `fleet-ui` job family in `.forgejo/workflows/image.yml`, a Node CI job, and `infra/deployment-ui.yaml` plus `infra/service-ui.yaml` on port 3000. Both manifests exist; `infra/kustomization.yaml` does not list them, so infra deploys no fleet-ui today.
6. Routing in the operator repo: a GRPCRoute for `/fleet.v1.*` to `fleet-server:7070`, an HTTPRoute for `/` to `fleet-ui:3000`, and an ImageUpdater entry for `fleet-ui`. WebAuthn `rp_id` and origin stay the public host. Remove Topcoat, `passkey.js`, `ui.css` and `css:check` last.

### New RPC classification

| RPC | Class |
|---|---|
| FleetSession.GetSession | public: the session value is the credential, read only |
| FleetSession.EndSession | person-only, CSRF |
| FleetBoxes.ListBoxesPage | own-only (ADR 0071) |
| FleetJobs.ListJobsPage | own-only |
| FleetJobs.GetJob (summary field added) | own-only |
| FleetAccount.ListApiTokens | person-only, own |
| FleetAccount.CreateApiToken | session only, own, at most 50 live tokens |
| FleetAccount.RevokeApiToken | session only, own, idempotent |
| FleetAccount.ListPasskeys | person-only, own |
| FleetAccount.DeletePasskey | session only, own, last passkey refused |
| FleetAccount.CreateDeviceCode | session only |
| FleetProfiles.SetProfileSelection | deferred, not built: Profiles stay proxied Topcoat pages |
| FleetCatalog.GetCatalogItem | dropped: ADR-0078 removed the Catalog |

Existing RPCs that change reach: `FleetCapabilityAdmin.*`, `FleetLayers.SetPlatformLayer` and the host admin RPCs become reachable by an admin session. `DecideEdit`, `GetJobPins`, `FleetEnvironments.*`, `FleetBoxTokens.*` and `FleetLayers.*` become reachable by a person session.

## Spike results

Spike a, Node gRPC client against tonic: passed. Connect-ES `createGrpcTransport` with a plain `http://` base URL speaks h2c to fleet-server 0.4.3, and a bearer interceptor sets `authorization`. Versions: node 22.23.5, `@connectrpc/connect` and `@connectrpc/connect-node` 2.3.0, `@bufbuild/protobuf` and `@bufbuild/protoc-gen-es` 2.17.0 with `target=ts`, buf 1.70.0. Unary `ListJobs` returned rows. Server-streaming `StreamShellLog` ended cleanly on a cancelled job. A bad token returned `Unauthenticated`. Untested: a per-user API token (the run used the bootstrap client token) and decoding of streamed log chunks. Decision 3 resolves to Connect-ES; grpc-js is not needed.

Spike b, Svelte 5 under a per-request CSP nonce: passed with two findings, neither breaks option E. Run on a production build (`node build`) in Playwright 1.65.0 Chromium headless with a `securitypolicyviolation` listener and a check of the response header. Versions: node 24.22.3, `@sveltejs/kit` 3.2.0, `svelte` 5.57.3, `@sveltejs/adapter-node` 6.0.2, vite 8.3.8. The header carries `script-src 'self' 'nonce-…'` and the directives from the target list; SvelteKit adds a `style-src` nonce only when a page inlines styles, and with Tailwind in an external stylesheet it sends `style-src 'self'`.

| Feature | Result |
|---|---|
| `$state` and `$derived` | pass |
| `class:` toggle | pass |
| `transition:fade` in and out | pass, no violation (Svelte 5 animates through the Web Animations API) |
| `style:` directive | fail: SSR writes a `style="width: 10px;"` attribute, which `style-src-attr` blocks; the value applies only after hydration sets it through the CSSOM |
| SvelteKit's `#svelte-announcer` | fail on every page: kit 3.2.0 `root.svelte` mounts it with an inline `style` attribute through the runtime template, which the policy blocks |

ADR 0072 decision 4 resolves to banning transitions: one lint rule covers style:, style= and transitions (ESLint `svelte/no-inline-styles` with `allowTransitions: false`). The announcer violation stays: kit mounts the element from its own root component, and an app cannot remove or restyle it without patching kit. Its visually hidden rules move into `app.css`, and the browser test tolerates exactly that one `style-src-attr` violation from an `/_app/immutable/` script. Firefox was not run: its system libraries (gtk3, cairo, pango) are missing and installing them needs root.

Spike c, `Set-Cookie` pass-through and streaming in `hooks.server`: passed. Same versions as spike b. The proxy is a `fetch` with `redirect: 'manual'` and the request body streamed with `duplex: 'half'`, returning `new Response(upstream.body, …)` with hop-by-hop headers dropped. A Vitest test against a local node `http` server shows two `Set-Cookie` values, a 303 with its `Location`, and a chunked body whose first chunk arrives before the upstream ends. A Playwright request test repeats the cookie, 303 and body checks through `node build`, so adapter-node writes both `Set-Cookie` headers. The proxy sends `accept-encoding: identity` upstream, because undici decompresses bodies without removing `content-encoding`.

## Deploy contract

This section is the interface the operator repo lane needs. This repo owns the images, the Deployments, the Services and the kustomization under `infra/`. The operator repo owns the Gateway, the HTTPRoute and GRPCRoute objects and the ArgoCD Application with its ImageUpdater annotations.

### Images

| Image | Tags | Built by |
|---|---|---|
| `harbor.simonmalm.com/fleet/fleet-server` | unchanged | `.forgejo/workflows/image.yml` |
| `harbor.simonmalm.com/fleet/fleet-ui` | same scheme as `fleet-server` | new job family in `.forgejo/workflows/image.yml` |

Tag scheme for both images, from the git tag `vX.Y.Z[-pre]`: per-arch tags `X.Y.Z[-pre]-amd64` and `X.Y.Z[-pre]-arm64`, a multi-arch manifest `X.Y.Z[-pre]`, and, for releases without a pre-release suffix only, `X.Y` and `latest`. Every release tag runs both job families with one version. One build matrix covers both images and both arches, and the publish jobs wait for every build, so neither image publishes unless all builds pass. Once `infra/kustomization.yaml` lists fleet-ui again, ImageUpdater tracks `fleet-ui` the same way it tracks `fleet-server`, through a kustomize `images` entry, with the same tag constraint. Today the kustomization lists neither the fleet-ui manifests nor its image. A pre-release such as `0.5.0-rc.1` reaches the dev server only if that constraint admits pre-release tags; the operator lane states which.

### Containers

| | `fleet-server` | `fleet-ui` |
|---|---|---|
| Service | `fleet-server` | `fleet-ui` |
| Port and protocol | 7070, HTTP/2 cleartext (gRPC) and HTTP/1.1 (web) on one port; 7071 `internal`, gRPC h2c with the session arm, called by `fleet-ui` when deployed and today by the PoC frontends | 3000, HTTP/1.1 |
| Health port | 7072 | 3000 |
| Liveness | `GET /healthz` on 7072 | `GET /healthz` on 3000 |
| Readiness | `GET /healthz` on 7072 | `GET /readyz` on 3000: 200 once a `FleetSession.GetSession` probe call to `fleet-server` returns any gRPC status |
| User | nonroot | nonroot (`distroless/nodejs` `:nonroot`) |

### `fleet-ui` environment

| Variable | Value on the dev server |
|---|---|
| `ORIGIN` | `https://fleet.example.com` |
| `FLEET_GRPC_URL` | `http://fleet-server:7071`, the internal listener, the only one that accepts a session |
| `FLEET_WEB_URL` | `http://fleet-server:7070`, used by the proxy for paths not yet ported |
| `PROTOCOL_HEADER` | `x-forwarded-proto` |
| `ADDRESS_HEADER` | `x-forwarded-for` |
| `XFF_DEPTH` | `1` |

The image sets `PORT=3000` and `HOST=0.0.0.0`; the Deployment does not repeat them.

Readiness couples `fleet-ui` to `fleet-server`: `/readyz` passes only while `fleet-server` answers. This is accepted: a `fleet-server` restart makes the UI return 503 until `fleet-server` is ready.

`infra/networkpolicy.yaml` admits ingress to port 7071 only from pods labelled `app: fleet-ui`, `app: fleet-poc` or `app: fleet-poc-kit`. The PoC frontends s4 and s5 run from `infra/` in namespace `fleet-server`, and the operator-repo CiliumNetworkPolicy `fleet-server-poc-internal` admits them to 7071 as well. ADR-0082 adds service authentication (security finding SEC-001): each caller sends a projected ServiceAccount token in `x-fleet-client`, and 7071 checks it before the bearer token or session. A refused token gets `UNAUTHENTICATED` with "client identity refused", and the public listener ignores the header. The check is built and wired on 7071. SEC-001 is closed in code. `infra/` ships the fleet-server ServiceAccount, its projected token and CA volume, and the `FLEET_INTERNAL_*` env, so it closes on the dev instance at the next deploy. Ports 7070, 7072 and `fleet-ui` 3000 stay open. The policy takes effect only on a CNI that enforces NetworkPolicy.

`fleet-ui` is not deployed today (see `infra/README.md`). It holds no secret. It forwards the user's session cookie to `fleet-server` on each call. `fleet-server` keeps its current environment, including `FLEET_WEB_ORIGIN` and `FLEET_WEB_RP_ID`.

### Path split on `fleet.example.com`

Matches go most specific first. Everything reaches the same public host, so cookies, the WebAuthn origin and the rp_id do not change.

| Match | Backend | Who calls it |
|---|---|---|
| GRPCRoute, service prefix `fleet.v1.` (HTTP path prefix `/fleet.v1.`) | `fleet-server:7070`, h2c | Fleet CLI, fleetd, Box agents, `fleet-ui` server side |
| HTTPRoute, path prefix `/passkey/` | `fleet-server:7070` | browser WebAuthn ceremonies (setup, enroll, login, add) |
| HTTPRoute, exact `/static/passkey.js` | `fleet-server:7070` | browser, until the passkey script moves into `fleet-ui` |
| HTTPRoute, path prefix `/` | `fleet-ui:3000` | browser: every page, form action and asset |

`fleet-ui` proxies every unported Topcoat page to `FLEET_WEB_URL`, passing `Set-Cookie` through unchanged. The route table above does not change as pages are ported. The `/passkey/` and `/static/passkey.js` rows go away when the passkey flow moves into `fleet-ui`. The device code flow is a gRPC call and needs no HTTP route.

No route ever targets port 7071. A session sent through the GRPCRoute reaches 7070, which refuses it.

Gateway requirements: the gRPC backend speaks h2c (`appProtocol: kubernetes.io/h2c` on the `fleet-server` Service port), request timeouts on the GRPCRoute admit server streams of at least the server's maximum wait, and the Gateway passes `Set-Cookie` and `Cookie` headers unchanged on both routes.

### WebAuthn

`rp_id` stays the public host (placeholder `fleet.example.com`) and the origin stays `https://` plus that host (placeholder `https://fleet.example.com`). Both are set on `fleet-server` through `FLEET_WEB_RP_ID` and `FLEET_WEB_ORIGIN`. The ceremony endpoints stay in Rust, so existing passkeys keep working without re-enrolment.

### Cutover and rollback

Before cutover, run a CLI gRPC call against the dev server (`fleet jobs list` through `mise run fleet`) and record that it passes. Apply the routes. Repeat the call. If it fails, roll back first, then diagnose.

Rollback: point the `/` HTTPRoute rule back at `fleet-server:7070` and remove the `/passkey/` and `/static/passkey.js` rules. `fleet-server` still serves every Topcoat page, so the web UI returns to its current state with no image change. The GRPCRoute stays as it is. The `fleet-ui` Deployment can stay running or scale to zero.

### Ship steps

The orchestrator session runs these in order. Each step names its check; stop at the first failed check.

1. Push. `git push origin feat/ui-sveltekit`, then fast-forward `main` to it after the full verify passes on the pushed commit: `git checkout main && git merge --ff-only feat/ui-sveltekit && git push origin main`.
2. Tag. `git tag v0.5.0-rc.1 main && git push origin v0.5.0-rc.1`. The tag triggers `.forgejo/workflows/image.yml` and `release.yml`.
3. Image tags. When the `publish` matrix is green, Harbor holds for each of `fleet/fleet-server` and `fleet/fleet-ui`: `0.5.0-rc.1-amd64`, `0.5.0-rc.1-arm64` and the manifest `0.5.0-rc.1`. No `0.5` and no `latest`, because the version carries a pre-release suffix.
4. Digest check. For each image run `docker buildx imagetools inspect harbor.simonmalm.com/fleet/<image>:0.5.0-rc.1`. The manifest lists exactly two platforms, `linux/amd64` and `linux/arm64`, and each platform digest equals the digest of the matching `-amd64` or `-arm64` tag. Record the manifest digest of both images for the report and the rollback.
5. Deploy the workloads. This step needs fleet-ui back in `infra/kustomization.yaml`; today infra deploys fleet-server only. Sync the Argo CD Application for `infra/` with the image floor `0.5.0-rc.1` for both images, after adding `NetworkPolicy` to the project's allowed kinds and patching `ORIGIN` to the public origin (placeholder `https://fleet.example.com`). Check: `fleet-server` serves 7070, 7071 and 7072, and the `fleet-ui` pod is Ready (its `/readyz` reaches `fleet-server:7071`). The routes do not change in this step, so the browser still reaches Topcoat.
6. gRPC check before cutover. `mise run fleet jobs list` against the dev server passes. Record the output.
7. Route commit order in the operator repo, one commit each, sync after each:
   1. Leave the GRPCRoute for `/fleet.v1.` on `fleet-server:7070` as it is. If it is missing the h2c backend setting, fix that first in its own commit and re-run the gRPC check.
   2. Add the `/passkey/` prefix and exact `/static/passkey.js` HTTPRoute rules to `fleet-server:7070`. Nothing changes for users, since `/` still points there.
   3. Point the `/` HTTPRoute rule at `fleet-ui:3000`. This is the cutover.
8. gRPC check after cutover. Repeat step 6. Then load `https://fleet.example.com/` in a browser, sign in with a passkey, open Boxes, Jobs and Account, and confirm the browser console shows no CSP violation beyond the one tolerated announcer `style-src-attr` report.
9. Rollback. Revert operator commit 7.3 (point `/` back at `fleet-server:7070`) and sync; commits 7.1 and 7.2 stay, since `fleet-server` serves those paths in both states. If the images themselves are bad, set both `newTag` entries back to `0.4.3` in an Image Updater override; a 0.4.x `fleet-server` has no 7071 listener, so scale `fleet-ui` to zero first. Never delete the tag.

## Stopped wave C worktrees

Read `ui-c1` to `ui-c4` and `ui-d1` for intent only. Under E, discard the render code and port the intent into Svelte components. Under D, merge after review.

## Open decisions

See the numbered list in `docs/adr/0072-web-ui-stack.md`.
