# `fleet auth login` browser sign-in

Status: Accepted 2026-11-21, server store, `FleetCliLogin` RPCs and the approval pages (`/cli`, `/cli/confirm/{id}`, `/static/cli.js`) built and wired. The CLI commands (`login`, `logout`, `token_expires` in `status`) and the token storage are built and wired. `StartCliLoginReply.web_origin` and `WhoAmIReply.token_expires_at` are additive proto fields. Builds on ADR-0042 and ADR-0072. The anonymous gRPC arm, the token origin and the per-user cap are in ADR-0098. This is the fleet auth login task of the Phase 2 plan.

## Context

The CLI has `fleet auth status` and no sign-in command. A User today signs in on the web UI with a passkey, creates an API token, and configures the CLI with it (ADR-0042). That step comes first in the journey `docs/journeys/boxes/setup-and-run-job.md`, and a Phase 2 User who has just self-served a box meets it before anything else. The owner decided on 2026-11-20 (Q2) to add a browser sign-in in the style of `gh auth login`, in Phase 2, before the journey test. The owner decided on 2026-11-21: loopback redirect by default, device flow as the fallback, token in the OS keychain with a 0600 file as the fallback.

## Terms

"Device code" already means the passkey-enrolment code of `FleetAccount.CreateDeviceCode` and the "New device code" button on `/account`. This ADR does not reuse it. It uses **CLI sign-in** (one request), **sign-in code** (what the User types in the device flow), **poll secret** (what the device-flow CLI polls with), **handle** (the opaque id of one request in a browser URL), **CLI token** (the minted API token), **loopback sign-in** and **device sign-in**.

## Decision

- `fleet auth login` signs the CLI in through the User's browser and stores a per-user API token with origin `cli_login` (ADR-0098), with no copy and paste of a token.
- The sign-in uses the existing passkey login and session of ADR-0042. The CLI holds no password and the server adds no password path. The CLI never touches a passkey.
- Two methods. The loopback sign-in is the default. The device sign-in is the fallback.
- Approval happens on a session-only page of the Topcoat web UI, not in an RPC. Topcoat is the live UI; the SvelteKit `ui/` is not deployed (ADR-0072).
- The change gets its own security review pass before it lands, because it mints a credential.

### Server

A new anonymous gRPC service `FleetCliLogin` has `StartCliLogin`, `PollCliLogin` and `ExchangeCliLogin`, served on the public listener under the `Anonymous` requirement of ADR-0098. `FleetCliLogin.RevokeOwnCliToken` is a Person RPC: a token revokes itself, and only when its origin is `cli_login`. The approval, denial and description calls are in-process store calls from the web pages, not RPCs.

A table `cli_login_request` holds one row per sign-in: kind (`device` or `loopback`), the sha256 of each secret, the PKCE challenge, state and port (loopback), status (`pending`, `approved`, `denied`, `redeemed`), `user_id` (set at approval), `expires_at`, `last_polled_at`, `interval_secs`, the label and the client IP. No secret is stored in plaintext. Every time compare uses the injected `Clock`, bound as `$now`.

The token is minted at redeem, in one transaction: `UPDATE ... WHERE status='approved' AND expires_at > $now RETURNING user_id` is the single-use guard, then the user row is locked `FOR UPDATE`, the caps are checked, and the `api_tokens` row is inserted with origin `cli_login`, `expires_at = $now + 90 days` and the label `fleet cli <label> <date>`. The plaintext is returned once. A token that no client ever redeems is never minted, so an abandoned request leaves no token. A token minted and then lost by the client is listed on `/tokens` and revocable.

An insert-only table `cli_login_audit` (a trigger refuses update and delete, as `box_user_audit` does) records `started`, `approved`, `denied`, `redeemed`, `refused_rate`, `refused_cap` and `bad_verifier`, with kind, IP, a nullable user id and the token id. It stores no code, secret, challenge or label. One `refused_rate` row is written per window.

### Loopback sign-in

1. The CLI binds `127.0.0.1:0`, makes a PKCE verifier and a state, and calls `StartCliLogin` with `kind`, the S256 challenge (43 base64url characters), the state (at most 128 characters of `[A-Za-z0-9_-]`), the port (1024 to 65535) and a label. It gets a handle (128 random bits, stored hashed), `web_origin` and `expires_in`.
2. The CLI opens `{web_origin}/cli/confirm/{id}`. The URL carries no redirect parameter. The server builds `http://127.0.0.1:{port}/callback` itself.
3. The signed-in User reads the facts and approves. The server mints a one-shot auth code (128 bits, hashed, 60 s TTL).
4. The success page is a 200 HTML page with an anchor and `/static/cli.js`. Both navigate to the callback with `code` and `state`. The page never answers with a 302 to `127.0.0.1`, because the CSP `form-action 'self'` applies to a redirect after a form POST in Chrome. The token never appears in a URL.
5. The CLI checks the state in constant time, then calls `ExchangeCliLogin` with the code and the verifier. The server compares `sha256(verifier)` with the challenge in constant time, redeems, and returns the token.

CLI listener rules: bind 127.0.0.1 only, bound before `StartCliLogin` because the port is in the request, and the browser opens only after the reply. A browser that fails to launch leaves the started request to expire, since no cancel RPC exists, and the fallback starts a second one, so two starts count against the per-IP limits; serve exactly `GET /callback` with `Host: 127.0.0.1:{port}`, else a fixed 404; the first valid callback wins and the listener stops; the total timeout is the request TTL; a bad or missing state is dropped, and 16 bad requests abort; the request read is `take(8 KiB + 1)` with a 5 s read timeout, one connection at a time; the response is fixed HTML that reflects no parameter, with `Cache-Control: no-store` and `Referrer-Policy: no-referrer`. The CLI builds the browser URL itself from `web_origin` (scheme https, or http for a loopback server only; no userinfo, no control characters, hex handle) and prints it.

### Device sign-in

`StartCliLogin` with `kind = device` returns a poll secret (256 bits), a sign-in code, `verification_url = <web_origin>/cli`, an interval of 5 s and an expiry of 600 s. The CLI prints the URL and the code and polls `PollCliLogin`. The User opens `/cli`, types the code and approves. There is no `verification_uri_complete`: the User types the code, so a link in a chat or an email cannot carry an approval to the wrong person. The code alphabet is `BCDFGHJKLMNPQRSTVWXZ`, length 8, shown as `XXXX-XXXX`; input is uppercased and dashes and whitespace are stripped. A poll earlier than `last_polled_at + interval` answers `SLOW_DOWN` and raises the interval by 5 s, up to 60 s. Answers are `PENDING`, `SLOW_DOWN`, `APPROVED` with the token, and `DENIED`. An unknown, expired or redeemed request gets one fixed `INVALID` answer.

### Method choice

`--device` and `--loopback` force a method; `--loopback` fails with a fixed message when no browser launches. With neither flag the CLI uses loopback, and device when `SSH_CONNECTION`, `SSH_CLIENT` or `SSH_TTY` is set, when Linux has neither `DISPLAY` nor `WAYLAND_DISPLAY`, or when the browser launcher fails before `StartCliLogin`. A loopback timeout prints "no sign-in received, try `fleet auth login --device`". The browser launcher is a trait; production uses the `webbrowser` crate at 1.2.2 or later with its `hardened` feature (RUSTSEC-2026-0257, argument injection through `$BROWSER`); tests inject a fake.

### Limits

Each is a named constant, tested with a shrunk value and an input just over it.

| Limit | Value |
|---|---|
| Starts per client IP | 10 per 15 min |
| Pending requests, global | 200 |
| Open requests per IP | 5; a sixth replaces the oldest of the same IP only |
| Wrong sign-in codes on the approval page | 5 per user per 15 min and 50 global, refunded on success |
| Device request TTL | 10 min |
| Auth code TTL | 60 s |
| Live `cli_login` tokens per user | 10, counted within the 50 of `MAX_LIVE_API_TOKENS` |
| CLI token lifetime | 90 days |

At the token cap the redeem answers `RESOURCE_EXHAUSTED` "too many cli sign-ins; revoke one on /tokens". The refusal strings are fixed: `invalid sign-in request`, `too many sign-in requests`, `sign-in not available`. No refusal echoes client input. Every client string is read with `take(cap + 1)`, validated once at the edge and carried as a typed value. A reaper deletes rows past `expires_at + 1 h`.

### Token storage

Precedence: `FLEET_CLIENT_TOKEN`, then the OS keychain, then the token file. The keychain entry has service `fleet` and account the canonical server origin. The crate is `keyring = "=4.2.0"` (MIT OR Apache-2.0, MSRV 1.88), target-gated to macOS and Linux, with the default `v1` feature and not the `cli` feature. On Linux that is the Secret Service over zbus with no libdbus or openssl; on macOS the Apple native store. Keychain calls block, so they run in `spawn_blocking` under a 5 s timeout. The CLI skips the keychain on Linux when `DBUS_SESSION_BUS_ADDRESS` is unset and `/run/user/<uid>/bus` is absent. A missing default store, a missing storage service, a platform failure and a timeout all mean "no keychain". The CLI writes, reads back and compares before it counts the keychain as used.

The file fallback is the existing token path (`$XDG_CONFIG_HOME/fleet/token`, else `~/.config/fleet/token`): directory 0700 (an existing directory is tightened), a temp file created with `O_EXCL` at mode 0600, fsync, rename, directory fsync. A symlink target is refused. The token is never printed, and `Debug` prints `[REDACTED]`. Existing readers of the file keep working. `fleet auth status` prints `token_source` (`env`, `keychain` or `file`) and `token_expires`, and warns on stderr when the environment variable overrides a stored login. `fleet auth logout` calls `RevokeOwnCliToken` once, best effort, then deletes the keychain entry and the file and prints what it removed. It leaves the environment variable alone and says so. `WhoAmIReply` gains an additive `token_expires_at`.

A login first revokes every distinct token already stored for the server, best effort, through `RevokeOwnCliToken` with that token as the bearer, then saves the new one. A failed revoke is ignored and the sign-in goes on. A stored token that did not come from a CLI sign-in is refused by the server and stays live.

### Service users

`claude` is an admin service user with no passkey. It keeps `FLEET_AGENT_TOKEN` in the environment and never runs `fleet auth login`. The environment path is unchanged.

### Amendment 2026-11-28: keychain opt-out

`fleet auth login --no-keychain` and `FLEET_NO_KEYCHAIN` turn the keychain off. The variable takes `1`, `true` or `yes` (any case, trimmed) to opt out and empty, `0`, `false` or `no` to stay on the keychain; any other value is a fixed config error. Login then writes only the token file and makes no keychain call. Token reads skip the keychain too, so the precedence becomes `FLEET_CLIENT_TOKEN`, then the token file, and `fleet auth status` reports `env` or `file`. The flag affects login only; the variable affects every command. `fleet auth login` under the opt-out prints one fixed line that an earlier keychain token may still exist and outrank the new file token once the opt-out is dropped; the login makes no keychain call to check. `fleet auth status` prints a fixed stderr note that the keychain is ignored. `fleet auth logout` still reads, revokes and deletes both stores, and under the opt-out ignores a keychain error so an unreachable keychain does not fail it. Reason: on macOS the keychain prompts for a password on every read, and a shell without keychain access reads nothing from it and falls back to a stale file token. The test seam is the injected store set; no other variable is read.

## Alternatives rejected

- Keep the manual path: create a token in the UI and paste it. The owner chose to remove that step.
- A password prompt in the CLI. Passkeys are the only login of ADR-0042.
- Device flow only. It needs a typed code on every sign-in, and a User at a laptop with a browser gains nothing from it.
- A 302 from the approval POST to the loopback callback. Chrome applies `form-action 'self'` to the redirect, so the success page uses an anchor and a script.
- A `verification_uri_complete` link in the device flow. It lets a link approve a request for a code the User never saw.
- The token in the callback URL. It would land in browser history and a referrer. The callback carries a one-shot code instead, and the CLI exchanges it with the PKCE verifier.
- An approval RPC callable with an API token. API tokens cannot mint or revoke tokens (ADR-0072), and this keeps that rule.

## Consequences

- The journey step 1 uses `fleet auth login`. The manual token path stays as a fallback.
- A new endpoint set and a new approval page raise the review-security bar: phishing of the sign-in code, polling abuse and token minting under an unattended session.
- `reset-passkeys` already revokes every API token of the user, so it revokes CLI tokens too.
- A CLI token expires after 90 days and the CLI must sign in again. `fleet auth status` shows the date.

## Approval pages as built

The pages live in `web/cli.rs`. `/login` reads an optional `next` query value and keeps it only when it is `/cli` or `/cli/confirm/` followed by a 32 character lowercase hex handle; any other value is dropped and the login ends at `/account`. A signed-in User who opens `/login` with a kept `next` is redirected there. The login page carries the kept value as `data-next` and `passkey.js` follows it only when it starts with `/cli`. A signed-out POST to `/cli` or `/cli/confirm/{id}` answers 303 to `/login?next=/cli` and carries no decision. A wrong, expired, used or other-user code gets one 400 page with no echo of the submitted value. The wrong-code limit answers 429 with `Retry-After: 900`. The `/tokens` page lists the origin and expiry of each token.

## Unverified

- Real browser behaviour: the CSP and `form-action` handling of an anchor navigation to `127.0.0.1`, the WebAuthn prompt, Chromium against Firefox, and `xdg-open`.
- The client IP that gRPC exposes behind the ingress. The server fails closed: with no usable IP the per-IP limits count one shared bucket.
- Which of `NoStorageAccess` and `PlatformFailure` a missing Secret Service returns on Linux.
- macOS keychain prompts with a release binary, a locked Secret Service collection, and Windows.
- RUSTSEC-2026-0257: the fixed version was read from the research notes, not from the advisory page.
- Contrast of the Approve button in both themes.
