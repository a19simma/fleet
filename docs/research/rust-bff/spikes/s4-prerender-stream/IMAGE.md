# s4 deploy image

A `FROM scratch` image holding one static x86-64 musl binary. No shell, no environment variables, no writes: run it with a read-only root filesystem.

## Build

1. In `web/`: `npm ci && npx vite build`. The binary embeds `web/build` at compile time, so this runs first.
2. In the spike dir: `mise exec protoc@36.0 -- cargo zigbuild --release --locked --target x86_64-unknown-linux-musl`. The toolchain matches Fleet: cargo-zigbuild 0.24.0, zig, target `x86_64-unknown-linux-musl`. `connectrpc-build` needs `protoc`.
3. Make a fresh scratch directory. Copy `Dockerfile`, `.dockerignore` and the binary into it as `bin/s4-prerender-stream`.
4. In the scratch directory: `docker build --platform linux/amd64 -t harbor.simonmalm.com/fleet/fleet-poc:s4-<shortsha> .`

`<shortsha>` is `git rev-parse --short HEAD` of the commit that holds the Dockerfile. The build context carries nothing else, so the image carries nothing else.

## Run

`docker run --rm --read-only --user 65532:65532 -p 8080:8080 <tag> --port 8080 --origin https://poc.example.test --grpc-url http://fleet.example.test:7071 --web-url http://fleet.example.test:7070`

Arguments after the tag replace the image's default `--port 8080`, so pass `--port 8080` again. Without `--origin`, `--grpc-url` and `--web-url` the binary exits with an error.

Flags:

- `--port <n>`: listen port. The image passes `--port 8080`. Default 3000 outside the image.
- `--origin <url>`: required. Public origin of the PoC, an absolute http or https URL with no path, query, fragment or userinfo.
- `--grpc-url <url>`: required. fleet-server internal gRPC listener (7071, h2c), absolute http or https, no query, fragment or userinfo.
- `--web-url <url>`: required. fleet-server web listener (7070), same rules as `--grpc-url`.

Each flag may appear once. Unknown flags are refused. The stream heartbeat default is fixed at 30000 ms (`HEARTBEAT_MS`); a `Watch` request can override it with `heartbeat_ms`.

The server binds `0.0.0.0` on the container port 8080. The image runs as user 65532:65532. The root filesystem stays read-only.

## Endpoints

- `/`: embedded shell.
- `/s4.v1.StreamService/Watch`: Connect server-streaming RPC. Request fields `heartbeat_ms` and `duration_ms` set the heartbeat interval and the stream length.
