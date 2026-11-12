# Web UI stack: replace Topcoat or finish it

Status: Proposed 2026-11-12, awaiting decision. Would supersede ADR-0041 in part and amend 0042, 0051, 0062 (section 3) and 0070. The comparison and research are in `docs/design/ui-rewrite.md`.

## Context

The UI is server-rendered Topcoat 0.11.0 with Tailwind 4 and daisyUI 5. The user wants it replaced by SvelteKit or by a BFF with a Rust backend. No JSON or gRPC-web API exists. Web pages read the Store in process, and gRPC accepts bearer tokens only. The session is a `__Host-` cookie with a server-side row and a CSRF token. The CSP forbids inline script and style.

## Options

- **A: SvelteKit static SPA embedded in the Rust server, JSON `/api` from Rust.** One binary, one image, session unchanged. Costs a new API surface, a CSP hash for the SvelteKit bootstrap script, loss of no-JS support, a Node build stage and a rewrite of the HTML assertions in 308 page tests.
- **B: SvelteKit on Node as BFF in front of the Rust API.** Keeps SSR and form actions. Splits the session or needs an impersonating service credential, ships two artifacts and doubles the security header sources.
- **C: Rust BFF serving a static SvelteKit build.** Equal to A in this repo, because the server already owns session and static serving. A separate BFF process adds a hop and nothing else. The Connect RPC variant replaces tonic for every client and is pre-1.0.
- **D: keep Topcoat, finish the redesign.** Lowest effort, no API work, no-JS kept, wave C merges. Keeps Topcoat pre-1.0 risk and the literal-class and `include_str!` friction.

## Recommendation

Fold C into A. Choose A if the driver is client-side interactivity. Choose D if the driver is Topcoat risk alone. Reject B.

## Decision

None yet. The numbered decisions below block the Decision section.

## Open decisions

1. **What drives the replacement?** It arises now because D meets every written requirement (own-only `/boxes`, seven statuses, light and dark, three-group nav). Option (a), client interactivity such as a live job tail, rich filtering and tables: A pays for itself, because Topcoat cannot do these without new JS files, each of which needs an ADR. Option (b), Topcoat pre-1.0 risk only: D now plus the ADR-0041 axum and maud fallback costs a fraction of A. Option (c), preference for the SvelteKit toolchain: A, accepting the cost with no functional gain. Users gain interactivity under (a) and lose no-JS support and the single-language codebase. I recommend you confirm (a) or (c) before paying for A, and take D if the answer is (b). Everything else is blocked on this.
2. **API shape (A only).** Option one, hand-written JSON routes over the Store, each classified like `CLASSIFIED` in `tests/owner_reads.rs`. The first reads are the unused `list_boxes_page` and `list_jobs_page` models. This costs duplicate handler logic and gives page-shaped replies. Option two, gRPC-web over the existing RPCs with a cookie-to-`Caller` adapter. This reuses authorization but lets a browser session reach all 113 RPCs, forces a cookie-auth classification of each, and still needs new page-shaped RPCs for tokens, passkeys and the work views. Option three, replace tonic with Connect RPC for JSON over proto. This changes the transport for the CLI and every box and rests on a pre-1.0 crate. I recommend option one. It blocks the `/api` route list and the first implementation task.
3. **CSP for the SvelteKit bootstrap (A only).** A static build emits an inline script that `script-src 'self'` blocks. Option one, the Rust server hashes the inline scripts of the embedded `index.html` at startup and adds the hashes to the header. The CSP stays one header, at the cost of `script-src` listing hashes. Option two, SvelteKit hash mode in a `<meta>` tag. `frame-ancestors` is ignored there and a second header policy still blocks the script, so this cannot work alongside the current header. Option three, post-process the build to move the bootstrap into a file, which keeps `'self'` only but depends on SvelteKit internals. I recommend option one, and a browser test that fails on any CSP violation. Inference, not part of the design: this works with `adapter-static` and the SPA fallback page. It blocks the amendment text for ADR-0051 and the dispatcher change.
4. **Where the build output lives (A only).** Option one, commit `ui/build` like `ui.css`. `cargo build` needs no Node, but every UI change yields large hashed-chunk diffs. Option two, build in CI and release, with a stub UI in local `cargo build`. Diffs stay small, and a local server shows an empty UI unless the developer runs the Node build. Option three, `build.rs` runs the Node build. This slows every cargo build and ties Rust to Node. I recommend option two. It blocks the `Dockerfile.fleet-server`, CI and `mise` task changes.
5. **Migration style (A only).** Option one, strangler: Topcoat pages stay at their routes while each page moves, so tests stay green and the user sees progress early. The cost is two UIs and two stylesheets during the move. Option two, big bang: one switch, no dual maintenance, but nothing ships until everything is ported and every page test is rewritten at once. I recommend option one. It blocks the task order.
6. **No-JS and accessibility floor (A only).** Option one, accept the loss of no-JS and add focus management, page titles, live regions, axe in Playwright and a keyboard-only test. Operators get richer pages, and a script failure shows a blank page. Option two, require server-rendered fallbacks, which is B or D. I recommend option one. It blocks the wording of the ADR-0062 section 3 amendment.
7. **Stopped wave C worktrees `ui-c1` to `ui-c4` and `ui-d1`.** Under D, merge after review: the work is the visible redesign. Under A, discard the render code, since Svelte components replace it, and keep Store, `Status`, tokens and the ADRs. I recommend deciding after decision 1. It blocks cleanup of those worktrees and the next wave.

## Consequences if A is accepted

- ADR-0041 is superseded for page rendering and the dispatcher stays. ADR-0051 changes the stylesheet source to `ui/`. ADR-0062 section 3 and the ADR-0070 script exception end. ADR-0042 records the SPA CSRF flow.
- Own-only rules (0071, 0015, 0052) bind each `/api` handler, and a classification test lists every route.
- Svelte code never renders server text through `{@html}`, and the hostile-text rule (0063) stays on the server.
- Inferred, not part of the design: a 20,000-entry transcript needs paging or virtualisation in the client.

## Consequences if D is accepted

- Wave C merges after review. ADRs 0041, 0051, 0062 and 0070 stand.
- Inferred, not part of the design: the maud fallback in ADR-0041 stays the exit if Topcoat breaks.

## Unverified

- Svelte transitions and `style:` directives under `style-src 'self'`, and whether SvelteKit static output can carry its bootstrap hash into an external header.
- Embed crate choice (`rust-embed` against `include_dir`) and `ServeDir` ETag behaviour.
- Effort ratings are relative judgements.
