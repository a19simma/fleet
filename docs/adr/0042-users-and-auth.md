# Users and auth

Status: Proposed 2026-10-29. Built in fleet-server: users, hashed API tokens, passkey login, server-side sessions, the first-admin setup code, the `fleet-server admin` recovery subcommand, `jobs.user_id` and owner-scoped reads. Bootstrap password and passkey management are built. Not built: login rate limiting and a decoy challenge for unknown usernames. Amends ADR-0013 and ADR-0014. Amended by ADR-0056, ADR-0069 and ADR-0072 (the gRPC session arm, built and wired in `BearerAuth`). Builds on ADR-0041 (web UI) and ADR-0040 (credential store).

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

## Amendment to ADR-0013 and ADR-0014 (auth)

Postgres also holds users, passkeys, sessions and API tokens. Auth on `FleetQuery` and `FleetJobs` gains per-user API tokens beside `FLEET_CLIENT_TOKEN`, as set above.

## Amendment for ADR-0066 (deciding suggested edits)

`FleetEdit` joins the Client scope and stays out of the Box scope. `FileEdit`, `ListEdits` and `GetEdit` accept any Client-scope credential, owner scoped. `DecideEdit` accepts a per-user API token or a browser session (ADR-0072): the auth layer refuses the static Client token, which maps to the Bootstrap user, and the store refuses the Bootstrap user again. The Topcoat page decides through the store in WRK-11; the SvelteKit UI decides over gRPC with the session arm.

`FleetEnvironments` (ADR-0067) joins the Client scope and stays out of the Box scope. All nine methods accept a per-user API token or a browser session (ADR-0072): the auth layer refuses the static Client token, which maps to the Bootstrap user, with a fixed reason.

`FleetHosts` (ADR-0068, not built) joins the Client scope and stays out of the Box scope. `AddHost` and `ListHosts` accept any Client-scope credential, the static Client token included, and are not owner scoped, because the host table is global. `RemoveHost`, `ApproveHostPrivate`, `RevokeHostPrivate` and `ListHostRequests` accept only an admin user, by API token or browser session (ADR-0072).

## Amendment (ADR-0072): the session arm on gRPC

The SvelteKit server forwards the browser's session cookie value as `x-fleet-session` and the session's CSRF token as `x-fleet-csrf` gRPC metadata. Only the internal listener reads them. `fleet-server` binds it at `FLEET_INTERNAL_LISTEN` (unset: no internal listener; the image and the Deployment use `0.0.0.0:7071`) and serves the same services there with the session arm on. No route targets it; only `fleet-ui` calls it, inside the cluster. The public listener refuses any request that carries `x-fleet-session` with `UNAUTHENTICATED` "a session is not valid on this listener".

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
| `FleetQuery`, `FleetJobs`, `FleetBatches`, `FleetJudge`, `FleetProfiles`, `FleetRepos`, `FleetWork`, `FleetRetro`, `FleetCatalog`, `FleetHosts` (user RPCs) | yes | yes | yes | no |
| `FleetEdit` (`DecideEdit` excepted), `FleetCredentials` | yes | yes | yes | no |
| `DecideEdit`, `FleetEnvironments`, `FleetBoxTokens` | no | yes | yes | no |
| `FleetBoxes` (`ListBoxesPage`) | yes, as the Bootstrap user | yes | yes | no |
| `FleetAccount.ListApiTokens`, `ListPasskeys` | no | yes | yes | no |
| `FleetSession`, `FleetAccount.CreateDeviceCode`, `CreateApiToken`, `RevokeApiToken`, `DeletePasskey` | no | no | yes | no |
| Admin services | no | admin user | admin user | no |
| `FleetIngest`, `FleetWorker` | no | no | no | yes |

Inferred, not part of the design: the rows for `FleetCredentials`, `FleetProfiles` and the other pre-existing client services follow the client scope in `requirement` (`CLIENT_SERVICES` in `crates/fleet-server/src/auth.rs`); ADR-0072 names only the person-only and admin rows.

## Amendment (ADR-0069)

A User issues per-Box tokens, and `reset-passkeys` revokes them with the User's other credentials. See ADR-0069.

`FleetBoxTokens` joins the Client scope and stays out of the Box scope. `IssueBoxToken`, `ListBoxTokens` and `RevokeBoxToken` accept a per-user API token or a browser session (ADR-0072): the auth layer refuses the static Client token with a fixed reason. All three are owner scoped, and a foreign or unknown token id gives the same `NOT_FOUND`.

A per-Box token reaches only the Box scope. Every Box-scope RPC refuses a request that names a Box other than the bound one with `PERMISSION_DENIED`. `ClaimJob` claims only the token user's jobs, and `GetJobCredentials` and `GetJobEnvironment` release only for a job that user owns.
