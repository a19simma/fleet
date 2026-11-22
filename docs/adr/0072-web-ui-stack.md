# Web UI stack: replace Topcoat or finish it

Status: Proposed 2026-11-12, decision 1 answered, option E leads. Decisions 2 and 8 taken as option one: the session arm is built and wired in `BearerAuth`, with the `FleetSession`, `FleetBoxes`, `FleetAccount` and `FleetJobs.ListJobsPage` RPCs served. Amends ADR-0042, 0066, 0067 and 0069 (session arm). Amended by ADR-0082 (workload identity on the internal listener, built and wired) and ADR-0098 (anonymous arm for three CLI sign-in RPCs, accepted, nothing built); the other amendments wait on the UI port. Would supersede ADR-0041 in part and amend 0051, 0062 (section 3) and 0070. The comparison and research are in `docs/design/ui-rewrite.md`. Amended by ADR-0101, ADR-0103, ADR-0104.

## Context

The UI is server-rendered Topcoat 0.11.0 with Tailwind 4 and daisyUI 5. The user wants it replaced by SvelteKit or by a BFF with a Rust backend. No JSON or gRPC-web API exists. Web pages read the Store in process, and gRPC accepts bearer tokens only. The session is a `__Host-` cookie with a server-side row and a CSRF token. The CSP forbids inline script and style.

## Options

- **A: SvelteKit static SPA embedded in the Rust server, JSON `/api` from Rust.** One binary, session unchanged. No server rendering, no-JS lost, new JSON API, bootstrap hash in the CSP. Fails the user's SSR requirement.
- **B: SvelteKit on Node as BFF, session split between Node and Rust.** SSR and form actions. Needs either a service credential that acts for any user or a second session store, and doubles the security headers.
- **C: Rust BFF serving a static SvelteKit build.** Equal to A in this repo. The Connect RPC variant replaces tonic for every client and is pre-1.0. Folded into A.
- **D: keep Topcoat, finish the redesign.** Baseline only. Lowest effort, no API work, wave C merges. Fails the JS-ecosystem driver.
- **E: SvelteKit 3 SSR on Node (adapter-node) calling the Rust gRPC server; Rust keeps passkeys, sessions, CSRF tokens and every own-only check.** Lead option. Label reconstructed from the user's message, which arrived cut off: confirm the definition. Node forwards the session cookie value and a CSRF token as gRPC metadata. A new `BearerAuth` arm resolves them to the same `Caller` the token path produces. Costs: about a dozen new RPCs, a security-sensitive auth arm, two images, a nonce CSP with `no-store` HTML. Gains: SSR, the JS ecosystem, no-JS reads and forms, own-only rules unchanged in Rust.

| | A | B | D | E |
|---|---|---|---|---|
| SSR | No | Yes | Yes | Yes |
| JS ecosystem | Yes | Yes | No | Yes |
| Session owner | Rust | Node plus Rust | Rust | Rust, bridged |
| Artifacts | One | Two | Unchanged | Two images |
| Own-only risk | Route table | Identity forwarding | None | Auth arm review |
| Effort | High | Highest | Lowest | Highest, mostly Rust RPCs |

## Recommendation

E. The user answered decision 1 (below), which removes A and D. E beats B because the session and own-only checks stay in Rust. No hard blocker was found. Gates before building: a Node gRPC client spike against tonic, a browser CSP test on a production build, and a security review of the session arm.

## Decision

None yet. Decisions 2 to 8 block it. The full bridge, CSP, pipeline and RPC list are in `docs/design/ui-rewrite.md`.

## Open decisions

1. **What drives the replacement? Answered.** The user chose the JavaScript ecosystem, accepts the Node runtime cost and requires server rendering. D is the baseline only and E leads. Rationale: SSR keeps no-JS reads and forms and keeps session and CSRF out of the browser's JS, and the Node cost is accepted. Nothing remains blocked on this.
2. **Identity bridge.** Taken: option one, built (session arm in `BearerAuth`, served on the internal listener only, ADR-0042). Node must call Rust as the signed-in user, and the question arose because `BearerAuth` read only the `authorization` header. Option one: Node forwards the cookie value as `x-fleet-session` plus `x-fleet-csrf` metadata and a new auth arm resolves the same `Caller`. Own-only checks stay in Rust and Node holds no credential that can act as any user. The cost is that the session id becomes a bearer secret on the gRPC path (never log it, internal network only) and the auth arm needs a security review. Option two: a service credential and a trusted `x-user` header. It is simpler to write and makes Node an impersonation oracle that bypasses every own-only rule if Node is compromised. Option three: Node mints short-lived per-user API tokens through an admin call. It reuses the token path and needs a minting credential that is as strong as option two. Users gain a login that cannot be forged by a Node bug under option one, and lose nothing. I recommended option one.
3. **Node to Rust transport.** The question arises because tonic is the only server. Option one: a Node gRPC client against the existing tonic port (grpc-js or a Connect-ES gRPC transport), with types generated from `fleet.proto`. The proto stays the single contract and the CLI and Node share it. Unverified: nothing was spiked. Option two: a thin JSON layer on the Rust side, which duplicates handler logic. Option three: replace tonic with `connectrpc`, which changes the transport for the CLI and every box on a pre-1.0 crate. I recommend option one after a one-day spike. It blocks the scaffold of `ui/`.
4. **Style policy under the nonce CSP.** SvelteKit nonces `<style>` elements but not `style=` attributes, and Svelte 5 transitions are unverified. Option one: keep `style-src 'self' 'nonce-…'`, ban `style=` attributes and any transition that fails the browser test. Users get the strict policy and lose some animation. Option two: add `style-src-attr 'unsafe-hashes'` plus hashes for specific attributes, which relaxes the policy for those pages. Option three: allow `'unsafe-inline'` for styles, which ADR-0051 forbids and which a nonce makes inert. I recommend option one, decided by the production-build test in Chromium and Firefox. It blocks the CSP amendment text.
5. **Topology and public origin.** Option one: Node is the public origin and proxies `/passkey/*`, device routes and unmigrated paths to Rust. WebAuthn `rp_id` and origin become the Node-facing origin, and `Set-Cookie` passes through. This gives a strangler with one origin. Unverified: proxy streaming and `Set-Cookie` pass-through in `hooks.server`. Option two: a separate reverse proxy (not Node) routes by path to either server. It keeps Node simple and adds a component to deploy. I recommend option one if the pass-through test succeeds, else option two. It blocks `Dockerfile.fleet-ui`, `image.yml` and the deploy layout.
6. **Migration style.** Option one: strangler through the front proxy, Topcoat pages stay until each port has RPC tests and a Playwright smoke test. Two UIs and two stylesheets coexist. Option two: big bang, with nothing shipping until all pages port and 308 page tests are rewritten at once. I recommend option one. It blocks the task order.
7. **Stopped wave C worktrees `ui-c1` to `ui-c4` and `ui-d1`.** Under E, discard the render code and keep Store read models, `Status`, `DESIGN.md` tokens and ADRs 0070 and 0071. Users lose nothing already shipped, because none of the render edits merged. I recommend discarding. It blocks cleanup of those worktrees.
8. **Session arm and the person-only RPCs.** Taken: option one, built (session arm in `BearerAuth`). `DecideEdit`, `FleetEnvironments` and `FleetBoxTokens` demand a user caller because the shared client token names nobody, and the admin services accept only an API token whose user is admin. A cookie session names a person. Option one: let the session arm reach the user-caller RPCs and the admin RPCs (the user's `is_admin` is read per request). The UI then works for admins. This amends ADR-0066, 0067, 0069 and 0042. Option two: admin and person-only RPCs keep requiring an API token, so the UI cannot decide edits or grant capabilities. This keeps the old rules and breaks the existing Topcoat admin and edit pages once they port. I recommended option one with `is_admin` read per request and a session-only CSRF check.

## Consequences if E is accepted

- ADR-0041 is superseded for page rendering. The dispatcher and the Rust web port stay until the last page ports. ADR-0051 moves styling to the Svelte build. ADR-0062 section 3 and the ADR-0070 script exception end. ADR-0042 records the session arm and the SSR CSRF flow. ADR-0066, 0067 and 0069 change wording per decision 8.
- Own-only rules (0071, 0015, 0052) stay in Rust handlers. Each new RPC gets a `CLASSIFIED` entry.
- Svelte code never uses `{@html}`, and the hostile-text rule (0063) stays on the server.
- Node sends `no-store` on HTML and builds the CSP per request with a nonce.
- Inferred, not part of the design: a 20,000-entry transcript needs paging or virtualisation in the client.

## Consequences if A is accepted (not chosen)

- ADR-0041 is superseded for page rendering and the dispatcher stays. ADR-0051 changes the stylesheet source to `ui/`. ADR-0062 section 3 and the ADR-0070 script exception end. ADR-0042 records the SPA CSRF flow.
- Own-only rules (0071, 0015, 0052) bind each `/api` handler, and a classification test lists every route.
- Svelte code never renders server text through `{@html}`, and the hostile-text rule (0063) stays on the server.
- Inferred, not part of the design: a 20,000-entry transcript needs paging or virtualisation in the client.

## Consequences if D is accepted

- Wave C merges after review. ADRs 0041, 0051, 0062 and 0070 stand.
- Inferred, not part of the design: the maud fallback in ADR-0041 stays the exit if Topcoat breaks.

## Unverified

- Svelte 5 transitions and `style:` directives under a nonce CSP.
- A Node gRPC client against tonic, and proxy `Set-Cookie` pass-through in `hooks.server`.
- Distroless Node tag patch version and image size.
- The definition of E: the user's message naming it arrived cut off.
- Embed crate choice (`rust-embed` against `include_dir`) and `ServeDir` ETag behaviour.
- Effort ratings are relative judgements.

## Amendment 2026-11-22 (ADR-0101, ADR-0103, ADR-0104)

The session arm reaches the Ask and own-box RPCs. The image proxy route is same-origin and sets headers from the validated mime (ADR-0103).
