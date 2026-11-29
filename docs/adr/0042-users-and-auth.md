# Users and auth

Status: Proposed 2026-10-29. Built in fleet-server: users, hashed API tokens, passkey login, server-side sessions, the first-admin setup code, the `fleet-server admin` recovery subcommand, `jobs.user_id` and owner-scoped reads. Bootstrap password and passkey management are built. Not built: login rate limiting and a decoy challenge for unknown usernames. Service authentication on the internal listener (SEC-001) is decided in ADR-0082, built and wired on 7071; `infra/` ships the env, so it closes on the dev instance at the next deploy. Amends ADR-0013 and ADR-0014. Amended by ADR-0056, ADR-0069, ADR-0072 (the gRPC session arm, built and wired in `BearerAuth`), ADR-0098 (anonymous arm and CLI tokens, accepted, nothing built; serves ADR-0097), ADR-0078, ADR-0080, ADR-0081, ADR-0082 (workload identity on the internal listener, built and wired), and by the 2026-11-15 amendment below (extra trusted passkey origins, built and wired, removed by 2026-11-29). Builds on ADR-0041 (web UI) and ADR-0040 (credential store). Amended by ADR-0101, ADR-0105, ADR-0106.

Credentials and the web UI make Fleet multi-user. The shared client token cannot say whose a Job or a credential is. This ADR adds users, browser login, per-user API tokens and Job ownership.

## Decision

### Users and login

- A **User** has a username and one or more passkeys. Login is local username plus passkey through webauthn-rs 0.5.5 (ADR-0041). No passwords. No external identity provider in v1.
- A browser session is a server-side row. The cookie holds an opaque random id only. The `web_sessions` table came with the `jobs.user_id` migration (0018).
- The cookie uses the `__Host-` prefix: `Secure`, `Path=/`, no `Domain`, plus `HttpOnly` and `SameSite=Strict`.
- A session expires after 12 hours absolute or 30 minutes without use, whichever comes first. The idle window slides: each request that resolves the session and passes its checks moves `last_seen` to now, unless it moved within the last 60 seconds (`SESSION_TOUCH_SECS`), so a session in steady use lives until the 12 hour limit. The id rotates at login only: a login deletes the session the browser presented and creates a new one in the same transaction as the counter update. Only `login_finish` rotates the id, so a session keeps its id between logins. Logout deletes the row.
- Every state-changing route behind a session carries a CSRF token tied to the session, checked on the server. The token sits in `web_sessions.csrf` as plaintext: it is useless without the session cookie, whose id is stored only as a hash. The Origin check on every POST route, including the pre-session passkey routes that have no token yet, stays on as a second guard and answers 403 for a foreign Origin.

### Bootstrap admin

On first start with no users, the server logs a one-time setup URL containing a random token and holds it in memory until used. Opening it lets the visitor pick a username and register a passkey, which creates the first admin by setting the stored `is_admin` flag (ADR-0056). The token dies on use or on restart: a URL logged before a restart stops working, and a restart with still no users logs a new one. The server logs the URL at `warn`, so it sits in shipped logs until someone redeems it. The logged URL stays as the fallback when no bootstrap password is configured. The cost: whoever reads the pod log first can claim the admin, so the log is the trust boundary.

With `FLEET_BOOTSTRAP_PASSWORD` set, the setup page also accepts that password in place of the URL token. Infra generates it once with an external-secrets Password generator. The server hashes it with argon2id at startup, keeps only the hash in memory and never logs it. The password works on the setup route pair only (start and finish). It cannot log in, reach `/account` or call the API. The first passkey revokes it in the same transaction that creates the admin and writes an `admin_audit` row, action `bootstrap_password_revoked`. Migration 0021 records the revocation in `bootstrap_password`, so a restart, a regenerated Secret or `reset-passkeys` never re-arms it. The password also closes once any user other than the reserved `bootstrap` user exists, so a user made by `fleet-server admin create-user` with no passkey closes it too.

A wrong, revoked or rate-limited attempt answers 400 `request refused`, so the three cannot be told apart. A global limiter (20 per 15 minutes) and a per-IP limiter (5 per 15 minutes) run before any hashing. The client IP is the Nth entry from the right of `X-Forwarded-For`, where N is `FLEET_TRUSTED_PROXY_HOPS`; `0` uses the TCP peer, and a missing or short header fails closed. A decoy hash keeps the work equal for unknown input. Hashing runs in `spawn_blocking` behind a two-permit semaphore, and the candidate is capped at 128 printable ASCII bytes. The cost: until the first passkey exists, anyone who guesses the password within the limits can claim the admin, so the Secret is the trust boundary and the operator deletes it after setup. The global limiter also lets an attacker who sends 20 failures in 15 minutes lock the admin out of password setup for that window. The URL form `/setup/{code}` puts the code in the request path, so a reverse proxy or ingress access log records it. The operator keeps those logs private and the code stops working once any user exists.

### Passkey management

`/account` lists the user's passkeys, numbered, with created and last-used times (migration 0021 adds `passkeys.last_used_at`). "Create a passkey" adds one to the signed-in user. "Delete" removes one behind the CSRF token and refuses the last passkey, so a user cannot lock themselves out. "Create a code for a new device" issues a setup code for the user's own account that expires in 10 minutes, works once and replaces any open code; the page renders the `/enroll/{code}` URL.

### Admin recovery

`fleet-server admin create-user <username>`, `fleet-server admin reset-passkeys <username>`, `fleet-server admin grant-admin <username>` and `fleet-server admin revoke-admin <username>` run against the database named by `FLEET_DATABASE_URL`. No web route does this. Each command runs in one transaction that writes an `admin_audit` row (actions include `admin_grant` and `admin_revoke`, ADR-0056). `create-user` and `reset-passkeys` also issue a setup code (table `setup_codes`, migration 0020). The server stores the code as a SHA-256 hash. The code works once, expires after 24 hours and prints once to standard output, so it lands in the operator's terminal scrollback.

`reset-passkeys` deletes the user's passkeys and sessions, revokes their API tokens and replaces any open setup code. The reserved `bootstrap` user cannot be targeted. The audit `operator` is the `$USER` of the caller, which is advisory. A failed command rolls back and leaves no audit row. `admin_audit` has no append-only trigger. Database access is the trust boundary: anyone who can write the database can already do all of this. Lookalike usernames are allowed.

### API tokens

- A User creates API tokens in the UI for the CLI. The server stores only the SHA-256 hash (32 bytes) in `api_tokens` (migration 0017). The plaintext shows once at creation.
- Tokens are 256-bit random values, so a plain hash is enough and no slow hash is needed.
- Tokens can be revoked in the UI.

### Ownership

- `jobs.user_id` records the owner. Jobs are owner-only for now: a User lists, reads and cancels only their own. Sharing comes later.
- `credentials.user_id` (ADR-0040) follows the same rule.

### Read scope

Every read and cancel on jobs is scoped to the caller: `GetJob`, `ListJobs`, `CancelJob`, `ReadTranscript`, `ReadJobEvents`, `GetBatch`, the judge target and `GetStats`. Another user's job, batch or transcript answers `NOT_FOUND` with the same message as an unknown id, and a cancel by a non-owner leaves the job untouched. `GetStats` counts only the caller's jobs in every group and under every repo or box filter. `GetBatch` shows the batch row to the owner of any member job and lists only the jobs that user owns. The box token carries no user and reads everything, because the box services need to.

Boxes and sessions have no user owner. `ListFleet` therefore returns every box to every client caller. The bootstrap user and a caller with no user (the box token, the legacy path) see each session in full. Any other user token gets each session with `last_prompt`, `last_message` and `workdir` blanked, because those fields carry other people's prompts and paths. A real owner for boxes and sessions would replace this rule.

### Transition

`FLEET_CLIENT_TOKEN` stays accepted for the existing CLI during transition. A Job submitted with it is stamped to the bootstrap user, the same user the `bootstrap_user_id()` migration function names, because `Job.user_id` cannot express no owner. The shared token is removed in a later ADR once the CLI uses API tokens. `FLEET_TOKEN` (box scope, ADR-0023) is unchanged.

## Consequences

- A lost passkey locks a User out. A second passkey per User is advised. Admin recovery is the `fleet-server admin reset-passkeys` command above.
- The server holds session state, so a session survives a restart and can be revoked.
- Accepted risk (SEC-002): `login/start` answers 400 for an unknown username and a challenge for a known one, so an attacker can enumerate usernames. A decoy challenge needs a fake passkey credential per name and is not built. Usernames are not secret in a small private deployment, and a guess still needs a passkey to proceed.
- Login rate limiting is not part of this ADR. It is later work, and passkeys reduce but do not remove the need.
- The SEC-002 acceptance has no expiry. Revisit it together with login rate limiting.

## Considered and rejected

- **Passwords for login.** Adds hashing, reset and breach handling that passkeys avoid. The one exception is the bootstrap password, which only opens first-admin setup and dies with the first passkey.
- **An external IdP (OIDC) in v1.** A hard dependency for a tool that runs on a private network.
- **Signed stateless cookies.** No revocation and no server-side logout.
- **A startup secret that outlives setup.** The bootstrap password is revoked in the transaction that creates the admin, and a revoked password stays revoked.

## Unverified

- That Topcoat's origin policy and cookie helpers meet the `__Host-` and CSRF rules without extra code.
- Passkey behaviour behind a TLS-terminating ingress: the webauthn-rs origin and relying party id must match the public host.
- Related origin requests in Firefox (see the 2026-11-15 amendment).

## Amendment to ADR-0013 and ADR-0014 (auth)

Postgres also holds users, passkeys, sessions and API tokens. Auth on `FleetQuery` and `FleetJobs` gains per-user API tokens beside `FLEET_CLIENT_TOKEN`, as set above.

## Amendment for ADR-0066 (deciding suggested edits)

`FleetEdit` joins the Client scope and stays out of the Box scope. `FileEdit`, `ListEdits` and `GetEdit` accept any Client-scope credential, owner scoped. `DecideEdit` accepts a per-user API token or a browser session (ADR-0072): the auth layer refuses the static Client token, which maps to the Bootstrap user, and the store refuses the Bootstrap user again. The Topcoat page decides through the store in WRK-11; the SvelteKit UI decides over gRPC with the session arm.

`FleetEnvironments` (ADR-0067) joins the Client scope and stays out of the Box scope. All nine methods accept a per-user API token or a browser session (ADR-0072): the auth layer refuses the static Client token, which maps to the Bootstrap user, with a fixed reason.

`FleetHosts` (ADR-0068, not built) joins the Client scope and stays out of the Box scope. `AddHost` and `ListHosts` accept any Client-scope credential, the static Client token included, and are not owner scoped, because the host table is global. `RemoveHost`, `ApproveHostPrivate`, `RevokeHostPrivate` and `ListHostRequests` accept only an admin user, by API token or browser session (ADR-0072).

## Amendment (ADR-0072): the session arm on gRPC

The SvelteKit server forwards the browser's session cookie value as `x-fleet-session` and the session's CSRF token as `x-fleet-csrf` gRPC metadata. Only the internal listener reads them. `fleet-server` binds it at `FLEET_INTERNAL_LISTEN` (unset: no internal listener; the image and the Deployment use `0.0.0.0:7071`) and serves the same services there with the session arm on. No route targets it. Its callers are the two PoC frontends, s4 (`fleet-poc`) and s5 (`fleet-poc-kit`), which run in the `fleet-poc` namespace of the operator's homelab cluster and reach 7071 through the operator-repo CiliumNetworkPolicy `fleet-server-poc-internal`, and `fleet-ui`, which is built and not deployed (excluded from `infra/kustomization.yaml`). ADR-0082 adds service authentication (security finding SEC-001): each caller sends a projected ServiceAccount token in `x-fleet-client`, and 7071 checks it before the bearer token or session. A refused token gets `UNAUTHENTICATED` with "client identity refused", and the public listener ignores the header. The check is built and wired on 7071. SEC-001 is closed in code. `infra/` ships the fleet-server ServiceAccount, its projected token and CA volume, and the `FLEET_INTERNAL_*` env, so it closes on the dev instance at the next deploy. The public listener refuses any request that carries `x-fleet-session` with `UNAUTHENTICATED` "a session is not valid on this listener".

On the internal listener `BearerAuth` resolves the session through `web_sessions` and `users` with the same 12 hour absolute and 30 minute idle limits and yields the same `Caller {user_id, is_admin}` the API token path yields. `is_admin` is read in that lookup, on every request. The lookup writes nothing. Once the admin and CSRF checks pass, `BearerAuth` moves `last_seen` to now, and only when the stored value is over 60 seconds old, so a refused request never extends the idle window.

- The value must be 64 lowercase hex characters. Any other value, an unknown, expired or idle session, and a header sent twice give `UNAUTHENTICATED` "missing or invalid session".
- A request with both `authorization` and `x-fleet-session` gives `UNAUTHENTICATED` "send a session or a bearer token, not both".
- Every RPC outside the explicit read list `READ_RPCS` in `crates/fleet-server/src/auth/session.rs` needs `x-fleet-csrf`. A test parses every rpc in `fleet.proto` and fails unless each sits in exactly one of `READ_RPCS` and `WRITE_RPCS`; a path in neither is a write. The header must equal the session's token, compared in constant time. Missing gives `PERMISSION_DENIED` "csrf token required"; wrong or sent twice gives "csrf token invalid".
- A session never yields a `BoxCaller` and is refused on `FleetIngest`, `FleetWorker` and every path outside the table below with "a session is not valid for this service".
- `FleetSession`, `FleetAccount.CreateDeviceCode`, `CreateApiToken`, `RevokeApiToken` and `DeletePasskey` accept a session only. The static Client token, an API token and a Box token get `PERMISSION_DENIED` "a browser session is required". A stolen API token therefore cannot mint further tokens, revoke the owner's tokens or delete a passkey.
- A user holds at most 50 live API tokens (`MAX_LIVE_API_TOKENS`). One more gives `RESOURCE_EXHAUSTED` "too many api tokens". Revoking a token the caller already revoked succeeds; another user's or an unknown id gives `NOT_FOUND` "token not found".
- Neither header reaches a log line: the auth layer logs a refusal with only the peer address and the status code, and no request tracing layer logs metadata. `GetSessionReply` and the token and code replies print their secret field as `<redacted>` in `Debug`. Refusals use fixed text and never echo a client value.

| Service or RPC | Static Client token | Per-user API token | Browser session (internal listener only) | Box tokens |
| --- | --- | --- | --- | --- |
| `FleetQuery`, `FleetJobs`, `FleetBatches`, `FleetJudge`, `FleetProfiles`, `FleetRepos`, `FleetWork`, `FleetRetro`, `FleetHosts` (user RPCs) | yes | yes | yes | no |
| `FleetEdit` (`DecideEdit` excepted), `FleetCredentials` | yes | yes | yes | no |
| `DecideEdit`, `GetJobPins`, `FleetEnvironments`, `FleetBoxTokens`, `FleetLayers` (`SetPlatformLayer` excepted) | no | yes | yes | no |
| `FleetBoxes` (`ListBoxesPage`) | yes, as the Bootstrap user | yes | yes | no |
| `FleetAccount.ListApiTokens`, `ListPasskeys` | no | yes | yes | no |
| `FleetIdentity.WhoAmI` | yes, as the Bootstrap user | yes | yes | no |
| `FleetSession`, `FleetAccount.CreateDeviceCode`, `CreateApiToken`, `RevokeApiToken`, `DeletePasskey` | no | no | yes | no |
| Admin services, `FleetManagedBoxes`, `FleetLayers.SetPlatformLayer` | no | admin user | admin user | no |
| `FleetIngest`, `FleetWorker` | no | no | no | yes |

Inferred, not part of the design: the rows for `FleetCredentials`, `FleetProfiles` and the other pre-existing client services follow the client scope in `requirement` (`CLIENT_SERVICES` in `crates/fleet-server/src/auth.rs`); ADR-0072 names only the person-only and admin rows.

## Amendment (ADR-0069)

A User issues per-Box tokens, and `reset-passkeys` revokes them with the User's other credentials. See ADR-0069.

`FleetBoxTokens` joins the Client scope and stays out of the Box scope. `IssueBoxToken`, `ListBoxTokens` and `RevokeBoxToken` accept a per-user API token or a browser session (ADR-0072): the auth layer refuses the static Client token with a fixed reason. All three are owner scoped, and a foreign or unknown token id gives the same `NOT_FOUND`.

`FleetCredentialPools` (ADR-0086) joined the Client scope and was removed by ADR-0118. Inferred, not part of the design: a foreign credential id gives the same `NOT_FOUND` as an unknown one.

A per-Box token reaches only the Box scope. Every Box-scope RPC refuses a request that names a Box other than the bound one with `PERMISSION_DENIED`. `ClaimJob` claims only the token user's jobs, and `GetJobCredentials` and `GetJobEnvironment` release only for a job that user owns.

## Amendment (2026-11-15): extra trusted origins for passkey ceremonies

Status: built and wired. A deployment can let passkeys registered for the primary relying party sign in from further hosts, for the PoC hosts that compare UI stacks. The rpId does not change.

### Decision

- **Related origins.** fleet-server reads `FLEET_WEB_EXTRA_ORIGINS`, an optional comma-separated list of `https` origins, and trusts each entry for passkey ceremonies beside `FLEET_WEB_ORIGIN`. `FLEET_WEB_RP_ID` stays as it is, so every existing passkey keeps working on the primary host and on each listed host. When `FLEET_WEB_EXTRA_ORIGINS` is non-empty and `FLEET_WEB_RP_ID` is set, the RP ID must equal the host of `FLEET_WEB_ORIGIN` exactly, case and trailing dot included, or fleet-server refuses to start. Browsers fetch `https://<rpId>/.well-known/webauthn` to check a related origin, and only the primary host serves that file. Tests: `extra_origins_with_a_parent_domain_rp_id_refuse_start`, `extra_origins_with_an_upper_case_rp_id_refuse_start`, `extra_origins_with_a_trailing_dot_rp_id_refuse_start`, `extra_origins_with_rp_id_equal_to_the_primary_host_start` in `crates/fleet-server/src/config.rs`.
- **Explicit list, checked at startup, fail closed.** `ExtraOrigins::parse` (`crates/fleet-server/src/config/web_origins.rs:124`, called from `crates/fleet-server/src/config.rs:1034`) refuses the whole value and the server does not start when any entry is wrong. The refusal classes (`ExtraOriginsError`, `web_origins.rs:31`): a wildcard; a path, a lone `/` included; a query or fragment; userinfo; a backslash; a scheme other than `https`; a non-canonical form (uppercase, a default port such as `:443`, percent-encoding); an IP literal or other non-domain host; a trailing dot; an empty label or an empty entry; whitespace, control or non-ASCII characters; a duplicate entry, or an entry equal to `FLEET_WEB_ORIGIN`; an entry over 256 bytes (`MAX_EXTRA_ORIGIN_LEN`, `web_origins.rs:11`); a value over 4096 bytes (`MAX_EXTRA_ORIGINS_VALUE_LEN`, `web_origins.rs:14`); and a list set while `FLEET_WEB_ORIGIN` is unset. Unset or empty gives an empty list. The error text is fixed and never echoes an entry.
- **No wildcard, no subdomains, no other port.** `WebAuth::with_extra_origins` (`crates/fleet-server/src/web/passkeys.rs:253`) builds webauthn-rs with `allow_subdomains(false)` and `allow_any_port(false)` (`passkeys.rs:267-268`) and folds each entry into `append_allowed_origin` (`passkeys.rs:272`). webauthn-rs then accepts a `clientDataJSON` origin only when it equals the primary or a listed entry.
- **Trust scoped to `/passkey/*` and `/logout`.** Topcoat 0.11 holds one router-wide `OriginPolicy` and has no per-route trust. One table, `EXTRA_ORIGIN_SCOPES` (`crates/fleet-server/src/web/pages.rs:66-69`), names `/passkey/{*rest}` and `/logout`. `builder` (`pages.rs:621-659`) derives two things from each entry: an exemption in the router policy, which trusts only the primary origin, and a `ScopedOrigins` layer (`pages.rs:600-616`) that runs the same Origin check and trusts the primary plus the extras. An exemption cannot exist without its check. Every other POST route still answers 403 to an extra origin.
- **`GET /.well-known/webauthn`.** With a non-empty list the route (`pages.rs:563-570`) answers 200 `application/json` `{"origins":[...]}` with the extra origins and `cache-control: public, max-age=300` (`pages.rs:63`). With an empty list it answers 404. The primary origin is left out of the list: a browser runs related-origins validation only when the rpId is not a registrable domain suffix of the page's own domain, so the primary host never consults the file.
- **Deployment.** `infra/deployment.yaml:68-69` sets placeholders (`https://poc.example.com,https://poc-kit.example.com`), and the operator repo patches the real PoC hosts, as it does for `FLEET_WEB_ORIGIN` (ADR-0025, `infra/README.md:37`).

### Security impact

- A script running on a listed origin can start a login ceremony for the relying party's passkeys and receive a real session for that host. An XSS on a listed origin therefore means account takeover, admins included, for anyone who signs in there. The list is the trust boundary: list only hosts held to the primary host's standard.
- Only the passkey routes and `/logout` trust the extra origins. Forms elsewhere on fleet-server refuse them with 403.
- The session cookie is `__Host-` and host-only (no `Domain`, `SameSite=Strict`), so a session minted on a listed host never authenticates on the primary host, and the reverse holds too.
- Tests cover an unlisted origin: it gets 403 and no session on the HTTP layer, and webauthn-rs refuses it as a `clientDataJSON` origin (`crates/fleet-server/tests/it/web_extra_origins.rs:926`, `web_extra_origins.rs:956`).
- Removing an origin from the list stops sign-in from that origin. Passkeys registered there stay usable on the primary host, because the server keeps one rpId and stores no origin per credential. `fleet-server admin reset-passkeys` is only for a user whose authenticator offers no credential on the primary host.
- Inferred, not part of the design: the PoC hosts sit behind the private gateway, so only clients that reach it can load a page on a listed origin.
- Inferred, not part of the design: the PoC hosts serve a Content-Security-Policy that limits script sources, which narrows the XSS that the first item describes.

### Browser support

- Without related origin requests, a sibling-host rpId throws `SecurityError`. The spec runs the related origins validation procedure only "If pkOptions.rpId is not a registrable domain suffix of and is not equal to effectiveDomain, and if the client supports related origin requests" ([WebAuthn, getAssertion](https://w3c.github.io/webauthn/#sctn-getAssertion), official docs).
- Chrome and Edge 128 and Safari 18 support related origin requests ([web.dev](https://web.dev/articles/webauthn-related-origin-requests), official docs).
- Firefox is unverified. A blog and [Mozilla bug 2010193](https://bugzilla.mozilla.org/show_bug.cgi?id=2010193) (maintainer) point to Firefox 152 with a consent prompt; nobody has checked it.
- The spec sets a label limit of at least 5 ([WebAuthn 5.11](https://w3c.github.io/webauthn/#sctn-related-origins), official docs). The PoC hosts share one registrable label, so the limit does not bite.

### Considered and rejected

- **B. Widen the rpId to the parent domain.** One env change, but webauthn-rs compares `rp_id_hash` exactly and returns `InvalidRPIDHash` for every passkey registered under the old rpId ([core.rs v0.5.2](https://github.com/kanidm/webauthn-rs/blob/v0.5.2/webauthn-rs-core/src/core.rs), source code; 0.5.5 not diffed, unverified). Every user would re-enrol, and every host under the parent domain, any homelab app with an XSS included, could run ceremonies for Fleet.
- **C. One relying party per host.** Several `Webauthn` instances keyed by request origin and one passkey per user per host. Clean isolation, a larger change and more passkeys to manage. It stays the fallback if a browser the PoCs need lacks related origin requests.
- **D. No login on the PoC hosts.** The PoCs compare UI stacks on equal terms with the real internal listener, which needs a browser session.
- `allow_subdomains` covers only subdomains of the configured origin host ([docs.rs webauthn-rs 0.5.5](https://docs.rs/webauthn-rs/0.5.5/webauthn_rs/struct.WebauthnBuilder.html), official docs). The PoC hosts are siblings of the primary host, so it does not serve this case and stays off.

### Removal

`FLEET_WEB_EXTRA_ORIGINS` is removed by 2026-11-29 (maintainer decision, 2026-11-15). When the PoC comparison ends, and no later than that date, the operator removes `FLEET_WEB_EXTRA_ORIGINS` from its patch and the placeholder entry from `infra/deployment.yaml`, and redeploys. The well-known route then answers 404, the extra origins lose trust on the next start, and sessions minted on the PoC hosts stay valid on those hosts only until they expire or an admin ends them. Inferred, not part of the design: deleting the `web_sessions` rows created through a PoC host ends them at once; the server records no origin per session, so this needs a sign-out on that host or a `reset-passkeys` for the user.

## Amendment (ADR-0078, ADR-0080, ADR-0081)

The RPCs these ADRs add, from `crates/fleet-proto/proto/fleet/v1/fleet.proto`:

| Service | RPC | Scope | Caller rule |
|---|---|---|---|
| `FleetLayers` | `GetPlatformLayer` | Client | Per-user API token; every signed-in User reads it. The static Client token is refused. |
| `FleetLayers` | `ListPlatformLayerVersions` | Client | Per-user API token; every signed-in User reads it. The static Client token is refused. |
| `FleetLayers` | `SetPlatformLayer` | Client | Admin user API token only. |
| `FleetLayers` | `GetBoxLayer` | Client | Per-user API token of the User holding an active per-Box token for that Box name; any other caller gets `NOT_FOUND`. |
| `FleetLayers` | `SetBoxLayer` | Client | Same rule as `GetBoxLayer`. A per-Box token never writes a layer. |
| `FleetJobs` | `GetJobPins` | Client | Per-user API token of the Job owner. The static client token is refused with `PERMISSION_DENIED` and `job pins need a user token` before it maps to the bootstrap user. An admin who does not own the Job, any other caller, an unknown Job and an invalid id get `NOT_FOUND` with `job not found`. |
| `FleetProfiles` | `ListInlineContent` | Client | Admin user API token only (ADR-0078). |
| `FleetWorker` | `GetJobLayers` | Box | Box token or per-Box token. A per-Box token naming another Box gets `PERMISSION_DENIED`; no running Job for the lease and Box gives `NOT_FOUND`. |

## Amendment (ADR-0090, ADR-0093, ADR-0094, ADR-0096)

The RPCs these ADRs add, from `crates/fleet-proto/proto/fleet/v1/fleet.proto`:

| Service | RPC | Scope | Caller rule |
|---|---|---|---|
| `FleetMyBox` | `AddMyBox` | Client | Per-user API token. The owner is the User behind the token; the request holds no user field. A Static Box token, a Per-Box token and the shared client token are refused (ADR-0093). |
| `FleetMyBox` | `GetMyBox` | Client | Same rule as `AddMyBox`. It reads only the caller's own box (ADR-0093). |
| `FleetMyBox` | `ListMyBoxes` | Client | Same rule as `AddMyBox`. It lists only the caller's own live boxes (ADR-0119). |
| `FleetLogins` | `ListLogins` | Client | Per-user API token of the login owner. It lists only the caller's logins (ADR-0094). |
| `FleetLogins` | `ReportLogin` | Box | Box token of the box's owner only. A token of another User's box is refused and the row stays unchanged (ADR-0094). |
| `FleetLogins` | `RemoveLogin` | Client | Per-user API token of the login owner. It deletes only the caller's own login, its directory on the caller's boxes and its row; another User's name answers like an unknown one (ADR-0112). |
| `FleetLogins` | `PlanLoginRemoval` | Client | Per-user API token of the login owner. It is read-only: it names the caller's boxes that hold the named login and changes nothing, and another User's name answers like an unknown one (ADR-0112). |
| `FleetLogins` | `SetLoginCap` | Client | Per-user API token of the login owner. It changes only the caller's own row; another User's name answers like an unknown one (ADR-0116). |
| `FleetLogins` | `SetLoginMode` | Client | Per-user API token of the login owner. The owner check comes first and another User's name answers like an unknown one (ADR-0121). |
| `FleetLogins` | `ListLoginFanout` | Client | Per-user API token of the login owner. It lists only the caller's logins and their fan-out targets (ADR-0121). |
| `FleetLogins` | `SyncLogins` | Box | Box token of the box's owner only. It deletes only that User's `ready` or `auth_failed` rows absent from the sent names (ADR-0112). |
| `FleetBoxFacts` | `ReportBoxFacts` | Box | Box token of the box's owner only. The server validates every field and refuses a report outside the limits with one fixed message (ADR-0110). |
| `FleetBoxFacts` | `GetBoxFacts` | Client | Per-user API token. A user reads only a box they own; an admin reads any named box. Another user's box answers like an unknown one (ADR-0110). |
| `FleetBoxLogs` | `ReportBoxLog` | Box | Box token of the box's owner only. The token names the box, the request names none. The server cleans, redacts and caps every line and refuses a violation with one fixed message (ADR-0128). |
| `FleetBoxLogs` | `GetBoxLogs` | Client | Per-user API token. A user reads only a box they own; an admin reads any named box. Another user's box answers like an unknown one (ADR-0128). |
| `FleetBoxBackups` | `StartBoxBackup` | Client | Per-user API token. A user backs up only a Managed Box they own; another user's box answers like an unknown one (ADR-0131). |
| `FleetBoxBackups` | `ListBoxBackups` | Client | Per-user API token. It lists only the caller's backups (ADR-0131). |
| `FleetBoxBackups` | `RestoreBoxBackup` | Client | Per-user API token. It restores only the caller's backup into a Managed Box the caller owns (ADR-0131). |
| `FleetBoxBackups` | `PurgeBoxBackups` | Client | Per-user API token. It deletes only the caller's backups (ADR-0131). |
| `FleetBoxBackupWorker` | `PollBoxBackupTask` | Box | Box token of the box's owner only. The token names the box; the reply holds a task of that box alone (ADR-0131). |
| `FleetBoxBackupWorker` | `UploadBoxBackup` | Box | Box token of the box's owner only. The task id must belong to the token's box; the server counts the received bytes against the cap (ADR-0131). |
| `FleetBoxBackupWorker` | `DownloadBoxBackup` | Box | Box token of the box's owner only. The task id must be a restore task of the token's box (ADR-0131). |
| `FleetBoxBackupWorker` | `ReportBoxBackupResult` | Box | Box token of the box's owner only. The task id must belong to the token's box (ADR-0131). |
| `FleetBoxShell` | `OpenShell` | Client | Per-user API token of the box owner. An admin opens a shell in another box only with the explicit admin flag, and the audit row records it (ADR-0090). |
| `FleetBoxShell` | `ServeShell` | Box | Box token of the box that serves the shell; fleetd opens the stream outbound (ADR-0090). |
| `FleetBoxShell` | `ListShellTargets` | Client | Per-user API token. It lists the caller's own box and that box's running Jobs; an admin sees every box (ADR-0096). |

## Amendment (ADR-0097, ADR-0098)

Status: accepted 2026-11-21, the rows below are built and wired, and so are the approval pages.

| Service | RPC | Scope | Caller rule |
|---|---|---|---|
| `FleetCliLogin` | `StartCliLogin` | Anonymous | No credential. `authorization` and session headers are ignored. Limited per client IP and globally (ADR-0098). |
| `FleetCliLogin` | `PollCliLogin` | Anonymous | Holds the poll secret of one device sign-in; an unknown, expired or redeemed secret gets one fixed answer (ADR-0097). |
| `FleetCliLogin` | `ExchangeCliLogin` | Anonymous | Holds the one-shot auth code and the PKCE verifier of one loopback sign-in (ADR-0097). |
| `FleetCliLogin` | `RevokeOwnCliToken` | Client | The calling per-user API token revokes itself, only when its origin is `cli_login`. The request names no id (ADR-0098). |

`api_tokens` gains `origin` (`web` or `cli_login`) and a nullable `expires_at`. The token lookup refuses an expired token. Approval of a CLI sign-in is a session-only web page, not an RPC.

## Amendment 2026-11-22 (ADR-0101, ADR-0105, ADR-0106)

New rows: `FleetAsks` and `FleetOwnBox` are person-arm RPCs, `FleetAskWorker` is box scope, `FleetOwnBoxEnrol` is anonymous. The classification tags are in `tests/it/owner_reads.rs`.

## Amendment 2026-11-22 (ADR-0111)

`FleetBoxLifecycle` (`AckCheckpoint`) is box scope: a Box token or a per-Box token bound to the lease holder, refused for sessions and the static Client token.
