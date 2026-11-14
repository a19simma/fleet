# s4 deploy image

A `FROM scratch` image holding one static x86-64 musl binary. No shell, no environment variables, no writes: run it with a read-only root filesystem.

## Build

1. In `web/`: `npm ci && npx vite build`. The binary embeds `web/build` at compile time, so this runs first.
2. In the spike dir: `mise exec protoc@36.0 -- cargo zigbuild --release --locked --target x86_64-unknown-linux-musl`. The toolchain matches Fleet: cargo-zigbuild 0.24.0, zig, target `x86_64-unknown-linux-musl`. `connectrpc-build` needs `protoc`.
3. Make a fresh scratch directory. Copy `Dockerfile`, `.dockerignore` and the binary into it as `bin/s4-prerender-stream`.
4. In the scratch directory: `docker build --platform linux/amd64 -t harbor.simonmalm.com/fleet/fleet-poc:s4-<shortsha> .`

`<shortsha>` is `git rev-parse --short HEAD` of the commit that holds the Dockerfile. The build context carries nothing else, so the image carries nothing else.

## Run

`docker run --rm --read-only --user 65532:65532 -p 8080:8080 <tag> --port 8080`

Flags:

- `--port <n>`: listen port. The image passes `--port 8080`. Default 3000 outside the image.
- `--heartbeat-ms <n>`: heartbeat interval for the stream. Default 30000.
- `--ws-origin <origin>`: allowed WebSocket origin. Repeatable. Default `http://127.0.0.1:<port>` and `http://localhost:<port>`, so a deployed host must pass its public origin.
- `--ws-session <value>`: the session value `/ws` accepts. Default `dev-session`, a PoC placeholder. It is a command-line argument, so the deploy manifest supplies it. Use a PoC value only and commit no real secret.

The server binds `0.0.0.0` on the container port 8080. The image runs as user 65532:65532. The root filesystem stays read-only.

## Endpoints

- `/`: embedded shell.
- `/me`: page.
- `/stream`: prerendered stream page.
- `/api/me`: JSON.
- `/ws`: WebSocket, checked against `--ws-origin` and `--ws-session`.
- `/s4.v1.StreamService/Watch`: Connect server-streaming RPC. Request fields `heartbeat_ms` and `duration_ms` set the heartbeat interval and the stream length.
