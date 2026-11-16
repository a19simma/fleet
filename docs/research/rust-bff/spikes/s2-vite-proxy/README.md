# S2: Vite dev server behind an axum reverse proxy

Result: HMR through the Rust proxy works. YES, no failures hit.

## Versions

| Item | Version |
|---|---|
| rustc / cargo | 1.99.1 |
| axum (feature `ws`) | 0.8.9 (pulls tungstenite 0.29) |
| tokio-tungstenite | 0.30.0 |
| reqwest (feature `stream`) | 0.13.5 |
| tokio | 1.54.1 |
| tower-http (`fs`) | 0.6.11 |
| node / npm | 24.19.0 / 11.17.0 |
| vite | 8.3.8 |
| svelte | 5.57.3 |
| @sveltejs/vite-plugin-svelte | 7.3.1 |
| playwright | 1.65.0 (Chromium 1254 already cached) |
| pueue | 4.0.4 |

## Layout

- `src/main.rs`: axum server on 127.0.0.1:3100.
- `web/`: Vite + Svelte 5 app, counter in `web/src/Counter.svelte`.
- `web/vite.config.js`: `base: '/'`, `build.manifest = true`, `server.host 127.0.0.1`, `port 5173`, `hmr.clientPort 3100`.
- `hmr-check.mjs`: Playwright end-to-end HMR check (edits `Counter.svelte`, restores it in `finally`).

## Routes

- Dev (default): `/b` is the model-b HTML handler; everything else falls through to `proxy`.
  - `proxy` streams HTTP with reqwest (`wrap_stream` request body, `bytes_stream` response body), drops hop-by-hop headers, sets `Host: 127.0.0.1:5173`.
  - WebSocket requests (`Upgrade: websocket`) are accepted with axum `WebSocketUpgrade`, echoing the `vite-hmr` subprotocol, then bridged to `ws://127.0.0.1:5173` via tokio-tungstenite with `Sec-WebSocket-Protocol: vite-hmr` and `Origin: http://127.0.0.1:5173`. Frames are converted per variant because axum and tokio-tungstenite use different tungstenite versions.
- Model b dev: `/b` emits `<script type=module src="$DEV_ORIGIN/@vite/client">` and `$DEV_ORIGIN/src/main.js`. `DEV_ORIGIN` defaults to `http://127.0.0.1:5173`.
- Prod (`MODE=prod`): `/` reads `web/dist/.vite/manifest.json`, finds the `isEntry` chunk, emits its `css` links, `modulepreload` for each `imports` chunk, then the hashed script. Other paths served by `ServeDir(web/dist)`. `DIST` overrides the dist path.

## Run

```
cd web
npm install
npx vite
```

In a second shell:

```
cargo run
```

Open http://127.0.0.1:3100/ (proxy) or http://127.0.0.1:3100/b (model b).

HMR check (needs `playwright` resolvable from the spike dir, e.g. `npm i --no-save playwright` there):

```
node hmr-check.mjs
node hmr-check.mjs http://127.0.0.1:3100/b
```

Prod:

```
cd web; npx vite build; cd ..
MODE=prod cargo run
```

## Measured results

| Check | Result |
|---|---|
| `curl 127.0.0.1:3100/` in dev | 200, Vite index.html with `/@vite/client` injected |
| HMR via `/` (proxy mode) | YES |
| HMR via `/b` (model b, scripts from :5173, HMR socket to :3100) | YES |
| Prod `/` from manifest | tags: stylesheet link, hashed module script; asset 200 `text/javascript`; counter clicks to `count is 1`, no page errors |

HMR evidence (both `/` and `/b`): Playwright set `window.__marker = 1`, clicked the counter twice, edited `Counter.svelte` ("Hello original" to "Hello edited"). The title text updated, `window.__marker` was still 1 (no reload), console showed:

```
[vite] connecting...
WS open ws://127.0.0.1:3100/?token=...
[vite] connected.
[vite] hot updated: /src/Counter.svelte
```

The browser WebSocket targets port 3100, so the socket ran through the proxy.

Observations:

- Component state reset on update: the button read `count is 0` after the edit although it was clicked twice before. Svelte remounts the component on HMR here. Module state (`window.__marker`) survives.
- No fix was needed: `clientPort: 3100` alone routes the client socket through Rust. Not tested: removing `clientPort` (expected direct connect to 5173), removing the subprotocol echo, or a Host/Origin mismatch. Those remain unverified.
- Vite itself needed no `server.allowedHosts` change since the proxy rewrites `Host` to `127.0.0.1:5173`.
- Process note: `pueue kill` on `timeout ... sh -c` jobs left the grandchild processes (vite, server) listening; they were killed by pid. Wrap with `exec` in the sh command to avoid it.
