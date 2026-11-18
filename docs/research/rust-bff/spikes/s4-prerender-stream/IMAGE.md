# s4 deploy image

A `FROM scratch` image holding one static x86-64 musl binary. No shell, no environment variables, no writes: run it with a read-only root filesystem. It reads one file, the client token named by `--client-token-file`.

## Build

1. In `web/`: `npm ci && npx vite build`. The binary embeds `web/build` at compile time, so this runs first.
2. In the spike dir: `mise exec protoc@36.0 -- cargo zigbuild --release --locked --target x86_64-unknown-linux-musl`. The toolchain matches Fleet: cargo-zigbuild 0.24.0, zig, target `x86_64-unknown-linux-musl`. `connectrpc-build` needs `protoc`.
3. Make a fresh scratch directory. Copy `Dockerfile`, `.dockerignore` and the binary into it as `bin/s4-prerender-stream`.
4. In the scratch directory: `docker build --platform linux/amd64 -t <registry>/fleet/fleet-poc:s4-<shortsha> .`

`<shortsha>` is `git rev-parse --short HEAD` of the commit that holds the Dockerfile. The build context carries nothing else, so the image carries nothing else.

## Run

`docker run --rm --read-only --user 65532:65532 -p 8080:8080 -v <token-dir>:/var/run/fleet-client:ro <tag> --port 8080 --origin https://poc.example.test --grpc-url http://fleet.example.test:7071 --web-url http://fleet.example.test:7070 --client-token-file /var/run/fleet-client/token`

The image sets no default arguments, so pass all five flags after the tag. Without `--origin`, `--grpc-url`, `--web-url` or `--client-token-file` the binary exits with an error.

Flags:

- `--port <n>`: listen port, default 3000. Pass `--port 8080` to match the exposed port.
- `--origin <url>`: required. Public origin of the PoC, an absolute http or https URL with no path, query, fragment or userinfo.
- `--grpc-url <url>`: required. fleet-server internal gRPC listener (7071, h2c), absolute plain http with no path, query, fragment or userinfo.
- `--web-url <url>`: required. fleet-server web listener (7070), same rules as `--grpc-url`.
- `--client-token-file <path>`: required. The projected service account token (audience `fleet-server`) that every call to `--grpc-url` sends in `x-fleet-client` (ADR-0082). A relative path resolves against the working directory at startup.

## Client token

fleet-server's internal listener refuses a call without a valid token in `x-fleet-client` with `UNAUTHENTICATED`, before it reads the session.

- Startup reads the file once and exits with an error naming the flag when the file is missing, unreadable, empty, over 8 KiB (`MAX_CLIENT_TOKEN_LEN`), or holds a byte outside visible ASCII. A trailing newline counts as such a byte: the file is used as it is, with no trimming. A projected token file has no trailing newline.
- The file is reread every 30 s (`CLIENT_TOKEN_REFRESH`). A failed or refused reread keeps the last good token and prints a fixed warning to stderr. Each upstream call reads the cached token when it starts, so a rotated token reaches the next call.
- Every upstream call carries the token, the `/readyz` probe included. With no token loaded, a call is refused before it is sent and `/readyz` answers 503.
- The token never appears in a log line, an error message or `Debug` output.

`deploy/fleet-poc.yaml` holds the ServiceAccount, Deployment and Service in namespace `fleet-server`, so the token subject is `system:serviceaccount:fleet-server:fleet-poc` and the server allowlist must name that subject. The ServiceAccount and the pod set `automountServiceAccountToken: false`. A projected volume with a `serviceAccountToken` source (audience `fleet-server`, `expirationSeconds: 600`, path `token`) is mounted as the whole directory `/var/run/fleet-client`, with no `subPath`: the kubelet updates a projected volume by swapping the directory, and a `subPath` mount never sees the swap. `FLEET_CLIENT_TOKEN_FILE=/var/run/fleet-client/token` is passed as `--client-token-file $(FLEET_CLIENT_TOKEN_FILE)`. Replace the image tag and `--origin` before applying.

Each flag may appear once. Unknown flags are refused. The `Follow` log stream sends a heartbeat after 30000 ms of silence (`HEARTBEAT_MS`). No flag changes it: `--heartbeat-ms` is refused as an unknown flag.

The server binds `0.0.0.0` on the container port 8080. The image runs as user 65532:65532. The root filesystem stays read-only.

## Endpoints

Served by the binary (`src/lib.rs`, `src/session.rs`):

- `GET /`: 303 to `/jobs`. `GET /tokens`: 303 to `/account#tokens`.
- `GET /healthz`: 200 `ok`. `GET /readyz`: 200 `ready` unless an anonymous `GetSession` answers Unavailable or exceeds its timeout, then 503.
- `GET /login`: the login page, 303 to `/jobs` when signed in. `POST /login`: 400, the page needs JavaScript.
- `GET /api/session`, `/api/boxes`, `/api/jobs`, `/api/jobs/{id}`, `/api/jobs/{id}/timing`, `/api/account`: JSON reads behind the session lookup, `no-store`.
- `POST /api/tokens`, `/api/tokens/{id}/revoke`, `/api/passkeys/{id}/delete`, `/api/device-codes`: account writes behind the CSRF guard (exact `Origin`, `content-type: application/json`, `x-csrf-token`).
- `POST /poc.v1.LogService/Follow`: Connect server stream bridging `FleetJobs.StreamShellLog`, at most 16 open streams and 4 per session, each ended after 1 h.
- `/s4.v1.StreamService/*`: 404 on every method. T36 removed the `Watch` demo stream.
- Embedded build files: built pages and `200.html` `no-cache`, `/_app/immutable/*` immutable.

Proxied to `--web-url`: nine unported page roots and paths under them, `/layers/platform`, `/users/<id>/capabilities`, `/edits/decide` (the edit decision form), `/passkey/{login,setup,enroll}/{start,finish}`, `/static/passkey.js`, `/static/style.css` (the stylesheet every proxied page links), `/logout` and `/enroll/<code>`. `/static/tasklog.js` and `/jobs/<id>/shell/<cmd>/log` stay off the list: only the timing page loads them, and s4 serves that page itself. `/tokens/create` and `/tokens/revoke` stay off: only fleet-server's `/tokens` page posts to them, and s4 redirects `/tokens` to `/account#tokens`. A proxied `303` to bare `/login` on a `GET` or `HEAD` of a page root or `/enroll/<code>` gains `?next=<target>`, encoded as `encodeURIComponent` does, unless the target exceeds 2048 bytes (`MAX_NEXT_LENGTH`). Any other extension-less path gets `200.html`: status 200 for a page in `SPA_ROUTES`, 404 otherwise. Request bodies cap at 4 KiB on `/api/*` and `/poc.v1.LogService/*` (`MAX_API_BODY`, `src/body_cap.rs`), 64 KiB on proxied paths (`MAX_PROXY_BODY`, `src/proxy.rs`).

Proxy admission (`src/proxy.rs`):

- HTTP/1 in absolute form is 400. HTTP/2 (h2c) is accepted when the request authority is absent or equals the `--origin` host and port, with scheme `http` or `https`. The host compares ignoring ASCII case, an authority with userinfo is 400, and a missing port reads as the default port of the origin scheme.
- `Transfer-Encoding` is 411. A `Content-Length` over 64 KiB is 413. A body with no length, which HTTP/2 allows, is buffered up to 64 KiB; over that it is 413, and a failed read is 400.
- The upstream gets `RESPONSE_HEAD_TIMEOUT` (30 s) to send its response head.
- `/passkey/add/{start,finish}` is off the allowlist (F9 scope); s4 does not port the Add passkey button.
