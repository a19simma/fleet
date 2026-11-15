# s4 deploy image

A `FROM scratch` image holding one static x86-64 musl binary. No shell, no environment variables, no writes: run it with a read-only root filesystem.

## Build

1. In `web/`: `npm ci && npx vite build`. The binary embeds `web/build` at compile time, so this runs first.
2. In the spike dir: `mise exec protoc@36.0 -- cargo zigbuild --release --locked --target x86_64-unknown-linux-musl`. The toolchain matches Fleet: cargo-zigbuild 0.24.0, zig, target `x86_64-unknown-linux-musl`. `connectrpc-build` needs `protoc`.
3. Make a fresh scratch directory. Copy `Dockerfile`, `.dockerignore` and the binary into it as `bin/s4-prerender-stream`.
4. In the scratch directory: `docker build --platform linux/amd64 -t <registry>/fleet/fleet-poc:s4-<shortsha> .`

`<shortsha>` is `git rev-parse --short HEAD` of the commit that holds the Dockerfile. The build context carries nothing else, so the image carries nothing else.

## Run

`docker run --rm --read-only --user 65532:65532 -p 8080:8080 <tag> --port 8080 --origin https://poc.example.test --grpc-url http://fleet.example.test:7071 --web-url http://fleet.example.test:7070`

Arguments after the tag replace the image's default `--port 8080`, so pass `--port 8080` again. Without `--origin`, `--grpc-url` and `--web-url` the binary exits with an error.

Flags:

- `--port <n>`: listen port. The image passes `--port 8080`. Default 3000 outside the image.
- `--origin <url>`: required. Public origin of the PoC, an absolute http or https URL with no path, query, fragment or userinfo.
- `--grpc-url <url>`: required. fleet-server internal gRPC listener (7071, h2c), absolute http or https, no query, fragment or userinfo.
- `--web-url <url>`: required. fleet-server web listener (7070), same rules as `--grpc-url`.

Each flag may appear once. Unknown flags are refused. The heartbeat is fixed at 30000 ms (`HEARTBEAT_MS`). A `Watch` request can override it with `heartbeat_ms`; the `Follow` log stream always uses it.

The server binds `0.0.0.0` on the container port 8080. The image runs as user 65532:65532. The root filesystem stays read-only.

## Endpoints

Served by the binary (`src/lib.rs`, `src/session.rs`):

- `GET /`: 303 to `/jobs`. `GET /tokens`: 303 to `/account#tokens`.
- `GET /healthz`: 200 `ok`. `GET /readyz`: 200 `ready` unless an anonymous `GetSession` answers Unavailable or exceeds its timeout, then 503.
- `GET /login`: the login page, 303 to `/jobs` when signed in. `POST /login`: 400, the page needs JavaScript.
- `GET /api/session`, `/api/boxes`, `/api/jobs`, `/api/jobs/{id}`, `/api/jobs/{id}/timing`, `/api/account`: JSON reads behind the session lookup, `no-store`.
- `POST /api/tokens`, `/api/tokens/{id}/revoke`, `/api/passkeys/{id}/delete`, `/api/device-codes`: account writes behind the CSRF guard (exact `Origin`, `content-type: application/json`, `x-csrf-token`).
- `POST /poc.v1.LogService/Follow`: Connect server stream bridging `FleetJobs.StreamShellLog`, at most 16 open streams.
- `POST /s4.v1.StreamService/Watch`: Connect demo stream. Request fields `heartbeat_ms` and `duration_ms` set the heartbeat interval and the stream length.
- Embedded build files: built pages and `200.html` `no-cache`, `/_app/immutable/*` immutable.

Proxied to `--web-url`: the ten unported nav roots and paths under them, `/passkey/{login,setup,enroll}/{start,finish}`, `/static/passkey.js`, `/logout` and `/enroll/<code>`. Any other extension-less path gets `200.html`. Request bodies cap at 4 KiB on `/api/*` and the stream services, 64 KiB on proxied paths.
