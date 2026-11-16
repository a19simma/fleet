# S1: axum + rust-embed + Vite Svelte 5 SPA

Standalone spike (own `[workspace]`, not part of the Fleet workspace).

## Build order

`rust-embed` reads `web/dist/` at compile time (`debug-embed` feature, so debug builds embed too). Build the frontend first.

```
cd web
pnpm install
pnpm build
cd ..
cargo build --release
PORT=3917 ./target/release/s1-embed
cargo test
```

`web/dist/`, `node_modules/` and `target/` are git-ignored.

## Behaviour

- `/` and unknown extensionless paths (e.g. `/about`) serve `index.html` with `Cache-Control: no-cache`.
- Files under `assets/` get `Cache-Control: public, max-age=31536000, immutable`.
- Missing files under `/assets/` or any missing path with a file extension return 404.
- `ETag` is the quoted hex of rust-embed's per-file sha256; a matching `If-None-Match` returns 304 with the same ETag and Cache-Control.
- Precompressed `.br`/`.gz`: skipped. rust-embed's `compression` feature stores compressed bytes via include-flate, which does not give per-client negotiation. A cheap path would add a Vite compression plugin and a handler that checks `Accept-Encoding` against `<path>.br` and `<path>.gz`.

## Versions

Rust: cargo 1.99.1. Node v24.19.0, pnpm 12.11.2.

Crates: axum 0.8.9, rust-embed 8.14.0 (features `debug-embed`, `mime-guess`), tokio 1.54.1, tower 0.5.3 (dev), http-body-util 0.1.5 (dev, unused by the tests).

npm: svelte 5.57.3, vite 8.3.8, @sveltejs/vite-plugin-svelte 7.3.1. Routing is a 10-line `history.pushState` switch in `App.svelte`, no router library.

## Measured

- Release binary: 1,702,576 bytes (1.6 MiB).
- `web/dist`: 30,908 bytes of content (`index.html` 241, `assets/index-D1o4tmrd.js` 30,667), 36 KiB on disk; JS is 12.06 kB gzip.
- curl against the release binary: `/about` 200 `no-cache` text/html; `/` 200 `no-cache`; hashed JS 200 immutable, `text/javascript`; same ETag with `If-None-Match` 304; stale ETag 200; `/assets/missing-abc.js` 404; `/nope.png` 404.
- `cargo test`: 5 passed, 0 failed.
