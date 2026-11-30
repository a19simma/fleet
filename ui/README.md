# fleet-ui

SvelteKit server for the Fleet web UI (option E in `docs/design/ui-rewrite.md`). Node renders pages and calls `fleet-server` over gRPC. `fleet-server` owns passkeys, sessions and CSRF tokens.

## Stack

SvelteKit 3.2.0, Svelte 5.57.3, adapter-node 6.0.2, Vite 8.3.8, TypeScript 6.0.3 (strict), Tailwind 4.3.5, ESLint 10, svelte-check 4.7.8, Vitest 5.1.0, Playwright 1.65.0, Connect-ES 2.3.0, protobuf-es 2.17.0. Node 24.22.3 and buf 1.70.0 come from the repo `mise.toml`.

SvelteKit 3 differences that matter here: configuration goes in the `sveltekit()` Vite plugin (`svelte.config.js` is rejected), `$lib` is `#lib` through the `imports` field of `package.json`, and environment variables are declared in `src/env.ts` and read from `$app/env/private`.

## Scripts

Run each through `mise exec --` from `ui/`.

| Script              | What it does                                                                                                                                                                        |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `npm run build`     | Production build into `build/`                                                                                                                                                      |
| `npm run check`     | `svelte-check --fail-on-warnings`                                                                                                                                                   |
| `npm run lint`      | ESLint                                                                                                                                                                              |
| `npm test`          | Vitest unit and integration tests                                                                                                                                                   |
| `npm run test:e2e`  | Playwright against `node build`, with a fake Rust web upstream and a fake gRPC server (`tests/e2e/fake-grpc.ts`, h2c); run `npm run build` first. Set `PW_FIREFOX=1` to add Firefox |
| `npm run gen`       | `buf generate` into `src/lib/gen`                                                                                                                                                   |
| `npm run gen:check` | Regenerates and fails when `src/lib/gen` differs from the commit                                                                                                                    |

## Generated code is committed

`src/lib/gen` is committed. The Docker build copies only `ui/` and has node but no buf, and `crates/fleet-proto/proto` lies outside that context. Run `npm run gen` after any proto change and commit the result; `gen:check` catches a stale copy.

Pages call `FleetSession`, `FleetBoxes`, `FleetJobs` and `FleetAccount` through `#lib/server/rpc.ts`. Reads use `rpc.read()`; form actions use `rpc.write(csrf)` with the `csrf` field the form posts.

## Environment

| Variable                  | Meaning                                                                                                                                                                             |
| ------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `FLEET_GRPC_URL`          | `fleet-server` gRPC base URL, plain `http://` (h2c)                                                                                                                                 |
| `FLEET_CLIENT_TOKEN_FILE` | path of the projected ServiceAccount token (audience `fleet-server`) sent as `x-fleet-client` on every gRPC call; reread every 30 s, startup fails when missing or empty            |
| `FLEET_WEB_URL`           | `fleet-server` web base URL for proxied paths                                                                                                                                       |
| `ORIGIN`                  | Public origin of the UI. Required: adapter-node reads it, the proxy sends it upstream as `X-Forwarded-Host` and `X-Forwarded-Proto`, and device-code enroll links are built from it |
| `FLEET_TELEMETRY_ENABLED` | `1` collects browser errors and failed same-origin requests and sends them to `POST /telemetry`; off by default; needs `FLEET_OTLP_ENDPOINT` (ADR-0136)                             |
| `FLEET_OTLP_ENDPOINT`     | OTLP/HTTP base URL the telemetry route forwards to, for example an Alloy receiver; `/v1/logs` and `/v1/traces` are appended                                                         |
| `PORT`, `HOST`            | adapter-node, see the deploy contract                                                                                                                                               |

The server refuses to start when either Fleet URL or `ORIGIN` is unset or not absolute.

## Request path

`src/hooks.server.ts` builds the handle from `#lib/server/handle.ts`:

1. A `POST`, `PUT`, `PATCH` or `DELETE` that is not a form submission and has no `x-csrf-token` header gets 403, before any proxying. The exemption is the pre-session passkey ceremonies, `/passkey/{login,setup,enroll}/{start,finish}`: they run before a session exists, so `passkey.js` has no token to send, and fleet-server binds each ceremony to its own state. The signed-in `/passkey/add/*` flow sends the header and gets no exemption.
2. `/passkey/*`, `/static/passkey.js` and every path outside the ported list in `#lib/server/proxy.ts` go to `FLEET_WEB_URL`: status, `Location`, every `Set-Cookie` value and the streamed body. The ported list is explicit: `/`, `/login`, `/boxes`, `/jobs`, `/jobs/{id}`, `/jobs/{id}/timing`, `/jobs/{id}/timing/log`, `/account`, `/tokens`, `/healthz`, `/readyz` and `/_app/`. Everything else under `/jobs/`, such as `/jobs/{id}/shell/{cmd}/log`, stays with Rust. Add a path to the list when its page moves here.
3. The proxy builds the upstream URL from the `FLEET_WEB_URL` origin and answers 400 to a path that holds `//`, an encoded slash or backslash, an encoded CR, LF, NUL, NEL or line separator, or exceeds 4096 bytes. It drops the client's `X-Forwarded-*`, `Forwarded`, `X-Real-IP` and every header named in `Connection`, then sets `X-Forwarded-For` from the peer address and `X-Forwarded-Host` and `X-Forwarded-Proto` from `ORIGIN`. A proxied HTML response gets `Cache-Control: no-store`, and `Content-Security-Policy: frame-ancestors 'none'` when Rust sent no policy. An unreachable upstream is a 503 with a fixed message.
4. The `__Host-fleet_session` cookie is resolved through `FleetSession.GetSession` into `event.locals.session` for this request only. Node never sets that cookie.
5. HTML responses get `Cache-Control: no-store`, and so do `__data.json` and form action responses of a signed-in user.

`/tokens` redirects to `/account#tokens`: the Account page replaces the Rust tokens page, including revocation.

Pages get their clients through `rpcOf(locals, url)`, which builds an `Rpc` for the session id from the server config. `requireSession(locals, url)` sends a signed-out visitor to `/login?next=` and answers 503 when the session lookup is unavailable.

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
