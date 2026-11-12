# fleet-ui

SvelteKit server for the Fleet web UI (option E in `docs/design/ui-rewrite.md`). Node renders pages and calls `fleet-server` over gRPC. `fleet-server` owns passkeys, sessions and CSRF tokens.

## Stack

SvelteKit 3.2.0, Svelte 5.57.3, adapter-node 6.0.2, Vite 8.3.8, TypeScript 6.0.3 (strict), Tailwind 4.3.5, ESLint 10, svelte-check 4.7.8, Vitest 5.1.0, Playwright 1.65.0, Connect-ES 2.3.0, protobuf-es 2.17.0. Node 24.22.3 and buf 1.70.0 come from the repo `mise.toml`.

SvelteKit 3 differences that matter here: configuration goes in the `sveltekit()` Vite plugin (`svelte.config.js` is rejected), `$lib` is `#lib` through the `imports` field of `package.json`, and environment variables are declared in `src/env.ts` and read from `$app/env/private`.

## Scripts

Run each through `mise exec --` from `ui/`.

| Script | What it does |
|---|---|
| `npm run build` | Production build into `build/` |
| `npm run check` | `svelte-check --fail-on-warnings` |
| `npm run lint` | ESLint |
| `npm test` | Vitest unit and integration tests |
| `npm run test:e2e` | Playwright against `node build`, with a fake Rust web upstream and a fake gRPC server (`tests/e2e/fake-grpc.ts`, h2c); run `npm run build` first. Set `PW_FIREFOX=1` to add Firefox |
| `npm run gen` | `buf generate` into `src/lib/gen` |
| `npm run gen:check` | Regenerates and fails when `src/lib/gen` differs from the commit |

## Generated code is committed

`src/lib/gen` is committed. The Docker build copies only `ui/` and has node but no buf, and `crates/fleet-proto/proto` lies outside that context. Run `npm run gen` after any proto change and commit the result; `gen:check` catches a stale copy.

Pages call `FleetSession`, `FleetBoxes`, `FleetJobs` and `FleetAccount` through `#lib/server/rpc.ts`. Reads use `rpc.read()`; form actions use `rpc.write(csrf)` with the `csrf` field the form posts.

## Environment

| Variable | Meaning |
|---|---|
| `FLEET_GRPC_URL` | `fleet-server` gRPC base URL, plain `http://` (h2c) |
| `FLEET_WEB_URL` | `fleet-server` web base URL for proxied paths |
| `ORIGIN`, `PORT`, `HOST` | adapter-node, see the deploy contract |

The server refuses to start when either Fleet URL is unset or not absolute.

## Request path

`src/hooks.server.ts` builds the handle from `#lib/server/handle.ts`:

1. `/passkey/*`, `/static/passkey.js` and every path not in the ported list in `#lib/server/proxy.ts` go to `FLEET_WEB_URL` unchanged: status, `Location`, every `Set-Cookie` value and the streamed body. Add a path to the ported list when its page moves here.
2. A `POST`, `PUT`, `PATCH` or `DELETE` that is not a form submission and has no `x-csrf-token` header gets 403.
3. The `__Host-fleet_session` cookie is resolved through `FleetSession.GetSession` into `event.locals.session` for this request only. Node never sets that cookie.
4. HTML responses get `Cache-Control: no-store`.

`#lib/server/grpc.ts` forwards `x-fleet-session` on every call and `x-fleet-csrf` on mutations. Neither value is logged.

`/healthz` answers 200. `/readyz` answers 200 once a `GetSession` probe gets any gRPC status back, and 503 when `fleet-server` is unreachable or the probe times out after 2 s.

## CSP

`csp.ts` holds the policy, nonce mode, sent as a header. `tests/unit/csp.test.ts` fails on `unsafe-inline` or `unsafe-eval`. Rules:

- No `style=` attributes and no `style:` directives: SSR writes them as attributes, which the policy blocks. ESLint `svelte/no-inline-styles` enforces this.
- No Svelte transitions: ESLint sets `allowTransitions: false`.
- Svelte drops `<noscript>` from SSR output. Use `#lib/components/NeedsJs.svelte`, which renders on the server and goes away on hydration.
- SvelteKit's own `#svelte-announcer` carries an inline `style` that the policy blocks; `src/app.css` restores its visually hidden styling, and the e2e test tolerates that one violation only.

`tests/e2e/pages.test.ts` loads every ported page with a `securitypolicyviolation` listener and expects none apart from that announcer one.

`vite.config.ts` filters the `a11y_no_noninteractive_tabindex` compiler warning: tables and `<pre>` blocks that scroll sideways are focusable regions on purpose, so keyboard users can scroll them.
