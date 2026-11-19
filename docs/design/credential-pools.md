# Credential pools page

Spec for the pool view of the Fleet web UI (ADR-0086). It extends the Console direction in `DESIGN.md`: an operate surface, grey on flat, colour only for status and links, one table of rows per list. Built with the existing stack: topcoat `view!` server rendering, Tailwind 4 and daisyUI 5 classes from `crates/fleet-server/ui/input.css`, strict CSP, no inline script, no new JS.

The page answers one question first: can jobs of each agent kind get a credential right now, and if not, when and why.

## Route and placement

- Pools render on `/credentials`, above the forge table. The page has three parts in this order: one section per agent kind, then "Forge credentials" (today's table, filtered to `github_pat`, `github_app`, `forgejo_pat`), then the add form.
- Data: `ListCredentialPools` for agent kinds, `ListCredentials` for forge kinds, `EnableCredential`, `PutCredential` (with `label`, `priority`), `DeleteCredential`.
- New routes:
  - `POST /credentials/enable` (csrf, id, kind)
  - `GET /credentials/remove?id=N` (confirm page)
  - `POST /credentials/delete` (existing)
- Every POST redirects to `/credentials?notice=<code>#pool-<kind>`, so the browser lands on the affected section. Notices stay fixed codes; no user input is echoed.

## Page layout per kind

Sections follow `CredentialKind::ALL` order, agent kinds only. A section has a heading row, a pool summary line, an optional pool notice, then the member table, all inside `content-list` (1120px max).

    Credentials                                              Account
    [notice]
    ── Claude subscription  claude_subscription_token ── 2 of 8 ──
    1 of 2 usable · next reset in 1h 12m
    ┌Status──────┬Credential──────────┬Prio┬5-hour──────────┬Weekly─────────┬Observed┬──────────┐
    │▲ Disabled  │work                │ 100│▲ Disabled      │✓ 41% used     │ 3h ago │Enable  Remove│
    │            │sha256:9f2c…  (mono)│    │  Out of quota  │               │        │          │
    │◌ Exhausted │personal            │ 100│◌ 0 left · 1h 12m│✓ 18% used    │ 4m ago │    Remove│
    │            │sha256:41ab…        │    │                │               │        │          │
    └────────────┴────────────────────┴────┴────────────────┴───────────────┴────────┴──────────┘
    ── Anthropic API key  anthropic_api_key ── 0 of 8 ──
    No Anthropic API keys. Add one below.

Decisions:

- Heading row: `<h2 id="pool-<kind>">` holding the display name (Body 14px, bold). It is followed by the wire name in mono Meta 12px, muted. On the right, the count "N of 8" sits in Meta, tabular, muted. When the pool is full it uses warning colour with the text "8 of 8, full".
- Summary line (Small 13px, muted): "U of N usable". After a separator it shows either "next reset in Xh Ym", when some member is exhausted with a future reset, or "next pick: <label>" (see open question 3). The line is omitted when N is 0.
- Window columns per kind come from the data. They are the union of windows present on any member of that kind, ordered by `LimitWindow` enum value. When no member has any window, one column "Limits" shows "No observations yet" per row.
- Row order matches the status vocabulary order (most urgent first): Disabled, Exhausted, Near limit, OK, No data. Within a status, rows sort by priority ascending, then label.
- Rows are a deliberate two-line exception to the one-line rule. The Credential cell stacks the label (Body 14px) over the fingerprint (mono 12px, muted). Row height is 48px: 40px of text plus 2×4px padding. Every other cell stays single-line and vertically centred.
- Each section's table sits in `overflow-x-auto` like today, with no `table-zebra`.

## Member row columns

| Column | Content | Format |
|---|---|---|
| Status | Member status (states table below), glyph plus label | `status status-pool-*` |
| Credential | `<th scope="row">` with label on line 1 and fingerprint on line 2 | Label as stored (never truncated; wraps). Fingerprint shown full in mono 12px with `break-all`. |
| Priority | `priority`, default 100 | `num tnum`, header "Priority" with sr-only suffix ", lower first" |
| One per window | Window status glyph, the value, then " · " and the countdown if `reset_at` is set | One line, `text-small tnum`. Reason on a second muted Meta line only for Disabled and Exhausted. |
| Observed | Age of the newest `observed_at` across the member's windows | "4m ago", Meta, muted, `tnum`. Wrapped in `<time datetime=ISO>`. |
| Actions | Enable (only when any window is Disabled), Remove | Right-aligned, `btn btn-xs`. Enable uses `btn-outline`. Remove uses `btn-outline btn-error` and is a link to the confirm page. |

Window value, in priority order:
1. When both `remaining` and `limit` are set: "1,200 of 5,000 left".
2. When only `remaining` is set: "1,200 left".
3. When `utilization_bp` is set: "62% used". This is floor(bp/100), clamped to 0..100.
4. When none is set: "–", with sr-only text "not reported".

Reset countdown: shown when `reset_at` is in the future, rendered as `<time datetime="<RFC 3339 UTC>">in 2h 14m</time>` followed by sr-only " (at 14:05 UTC)". When `reset_at` is past, the cell shows the OK glyph and the meta "reset 12m ago". The ADR treats a past reset as usable, so the page must not show it as Exhausted.

Window age: a window whose `age_ms` exceeds the member's newest age by more than 1 hour adds the Meta line "seen 2d ago" in its cell. Otherwise the Observed column covers it.

Durations: under 60 s "under 1m"; under 1 h "Xm"; under 24 h "Xh Ym"; otherwise "Xd Yh". All computed server-side at render from the injected server clock (`age_ms` and `reset_at_ms`), never from the browser clock.

## States

### Window status (per cell)

| Status | Condition | Glyph | Colour | Cell copy |
|---|---|---|---|---|
| Disabled | `disabled` | ▲ | warning | "Disabled" plus reason line |
| Exhausted | `exhausted`, `reset_at` future | ◌ | neutral glyph, muted text | value · "in Xh Ym" plus reason line |
| Exhausted, reset passed | `exhausted`, `reset_at <= now` | ✓ | success | value plus Meta "reset Xm ago" |
| Near limit | `warning` | ◑ | info | value · countdown |
| OK | `ok` | ✓ | success | value · countdown |
| Not reported | no row for this window on this member | – | neutral | "–", sr-only "no observation" |

### Member status (first column)

The member status is the worst window status in the order above. A member with no window rows gets "No data".

| Label | Glyph | Class | Colour | Meaning |
|---|---|---|---|---|
| Disabled | ▲ | `status-pool-disabled` | warning | Needs a human: Enable, or replace the value |
| Exhausted | ◌ | `status-pool-exhausted` | neutral glyph, muted text | Not picked until the reset or the end of the cooldown (15m doubling to 6h) |
| Near limit | ◑ | `status-pool-near` | info | Usable, lower in headroom order |
| OK | ✓ | `status-done` (existing) | success | Usable |
| No data | – | `status-inactive` (existing) | neutral | Usable, never observed |

### Pool states (per section)

| State | Condition | Rendering |
|---|---|---|
| Empty | 0 members | `empty-state`, one line: "No <plural display name>. Add one below." No table. |
| Healthy | ≥1 usable member | Summary line only |
| Exhausted | 0 usable, ≥1 member Exhausted, none usable | `notice-warning` above table: "No usable credential. Jobs of this kind wait until <HH:MM UTC>, in <Xh Ym>." The time is the earliest `reset_at` in the pool. |
| All disabled | Every member Disabled | `notice-error`: "Every credential in this pool needs you. Jobs of this kind fail until you enable or replace one." |
| Mixed exhausted and disabled, 0 usable | as named | Exhausted notice, plus a second sentence: "N credentials are disabled and need you." |
| Full | N = 8 | Count in warning colour "8 of 8, full". The kind's option in the add form stays selectable with suffix " (full)", so an existing label can be replaced. A ninth label gets `pool_full`. |
| Limit state unavailable | Pool RPC fails but credential list succeeds | Page-level `notice-error`: "Limit state is unavailable. Showing credentials without it." Window and Observed columns are omitted. Not built: the page fails with an error when the pool call fails. |

Loading: none. The page is server rendered. Submitting: native form submit, buttons carry no spinner. Focus: `:focus-visible` 2px link outline, 1px offset (existing rule).

## Flows

### Add or replace

The form sits under the heading `<h2>Add a credential</h2>` and posts to `POST /credentials/put` with these fields, in order:

1. Kind: `<select>` of every kind. Agent kinds show their display names, and full pools carry the suffix " (full)" and stay selectable.
2. Label: `<input type="text" maxlength="64" autocomplete="off">`, default empty, not required. An empty label saves as `default`. Help text (Meta, muted, linked via `aria-describedby`): "Labels are 1 to 64 printable ASCII characters, with no space at either end. Saving an existing label replaces that credential's value. A removed label can be reused. Forge kinds ignore the label."
3. Priority: `<input type="number" min="0" max="32767" step="1" placeholder="100">`, empty by default. An empty field keeps the stored priority when the label exists and gives 100 for a new label. Help: "Lower is picked first. Empty keeps the current priority, or 100 for a new label."
4. Host: unchanged, shown for all kinds. Agent kinds ignore it (open question 4).
5. Value: `<input type="password" required autocomplete="off">`. Never echoed back.
6. Submit: "Save".

The server validates. The browser attributes only help the user. Responses:
- `saved`: "Credential saved."
- `pool_full` (new): "This pool already holds 8 credentials. Remove one first."
- `label_invalid` (new): "Labels are 1 to 64 printable ASCII characters, with no space at either end."
- `invalid`: existing copy.
- `tombstoned`: existing copy.

### Enable

The Enable button appears only on members with a Disabled window. It sits in its own form `POST /credentials/enable` (csrf, id, kind) and needs no confirm, because it is reversible and needs no secret. Success and failure both return to the member's `#pool-<kind>` section; a kind outside the agent kinds returns to the page top. Responses:
- `enabled` (new): "Credential enabled. It is picked again from the next job."
- `not_found`: existing copy.

### Remove

"Remove" is a link to `GET /credentials/remove?id=N`. That page renders inside the shell at `content-form` width:

- `<h1>`: "Remove <label>?"
- `meta-grid`: Kind (display name), Label, Fingerprint (mono), Priority.
- Paragraph: "Jobs stop using this credential. A running job keeps it until it ends. This cannot be undone."
- Only when it is the last usable member: `notice-warning` "This is the last usable credential of this kind. Jobs of this kind will fail until you add another."
- Form `POST /credentials/delete` (csrf, id, host) holding `btn btn-sm btn-error` "Remove credential". Next to it, a link to `/credentials#pool-<kind>` reading "Cancel".
- Unknown or foreign id: the same 404 as other routes, with no echo of the id.

Responses:
- `deleted`: existing copy "Credential deleted." The remove page uses the verb Remove, and the notice keeps the shared CLI wording.

## Copy strings

| Key | String |
|---|---|
| Kind names | claude_subscription_token "Claude subscription", anthropic_api_key "Anthropic API key", codex_api_key "Codex API key", kimi_membership_key "Kimi membership key", kimi_platform_key "Kimi platform key" |
| Window names | five_hour "5-hour", seven_day "Weekly", seven_day_opus "Weekly Opus", seven_day_sonnet "Weekly Sonnet", requests "Requests", tokens "Tokens", input_tokens "Input tokens", output_tokens "Output tokens", primary "Primary", secondary "Secondary", balance "Balance", unknown "Other" |
| Reasons | rate_limited "Rate limited", usage_limit "Usage limit reached", spend_limit "Spend limit reached", insufficient_quota "Out of quota", auth_failed "Provider refused the key", cooldown "Cooling down", none: no line |
| Column headers | "Status", "Credential", "Priority", window names, "Observed", "Actions" |
| No observation | "No observations yet" |
| Section count | "N of 8", "8 of 8, full" |
| Forge heading | "Forge credentials" |

Every string is a `&'static str` in Rust source. Kind, window and reason names are `match` arms over the enums, never `format!` on wire names. Reason text never contains provider text (ADR-0086).

## Tokens

Use only existing roles from `DESIGN.md`:

- Surface `--color-base-100`, border `--color-base-300`, row hover `--color-hover`.
- Text `--color-base-content`, for labels and values. Muted `--color-muted`, for fingerprint, wire name, Observed, reason, help and summary.
- Status: `--color-warning` (Disabled, full count), `--color-info` (Near limit), `--color-success` (OK), `--color-neutral` (Exhausted glyph and No data glyph; text stays muted, because neutral text fails AA in dark).
- `--color-error` only for the Remove button and the all-disabled notice.
- Type: Body 14px for labels, Small 13px for window cells and summary, Meta 12px for mono fingerprint, ages and reason. Tabular numerals (`tnum`) on every count, percent, duration and priority.
- Space: 4px unit. Row padding stays at the existing table value, 48px two-line rows. Gap between kind sections is `mt-6` (24px).
- Radii: `--radius-field` on buttons and inputs, `--radius-badge` unused. No shadows.
- New classes, added to `input.css` as literals beside the existing `status-*` rules: `status-pool-disabled` (▲ warning), `status-pool-exhausted` (◌ neutral glyph), `status-pool-near` (◑ info). Then run `mise run css`.
- `DESIGN.md` gains these three rows in the status vocabulary in the same commit. `web_shell.rs` contrast checks cover the new colours automatically only if they reuse existing roles, which they do.

## Keyboard and a11y

- Headings: `h1` "Credentials", then one `h2` per agent kind (id `pool-<kind>`), `h2` "Forge credentials" and `h2` "Add a credential". The remove page has one `h1`. The old uppercase `h2` styling on "Set a credential" goes.
- Tables: each `<table aria-labelledby="pool-<kind>">`. `<th scope="col">` on each header, and the Credential cell is `<th scope="row">`. Status glyphs are CSS `::before` and carry no text, so the label text conveys status. Never use colour alone.
- Accessible names: buttons carry a sr-only suffix naming the row, "Enable <label>" and "Remove <label>". Help text is linked by `aria-describedby`.
- Live regions: none. Countdowns and ages are static text computed at render. No timer, no `aria-live`, no polling. The notice paragraph gets `role="status"`. It is static on load, and that is acceptable because it sits directly after the `h1`.
- Focus order follows DOM order: skip link, sidebar or mobile menu, h1 row (Account link), notice, then per section the row actions left to right, top to bottom, then the add form fields in listed order, then forge table actions. Nothing has a positive `tabindex`. No roving tabindex, because the page has no tablist.
- Confirm on remove: a separate page, no `confirm()` and no `<dialog>` (CSP: no inline script). Cancel returns to the section anchor. The danger button is the only `btn-error` on that page.
- Motion: none. The existing Running pulse is not used here.
- Targets: buttons are at least 24×24 CSS px at desktop and 44px tall below 768px.

## Narrow viewport

- At 1024px and up, the full table.
- From 768 to 1023px, the sidebar becomes the existing `<details>` menu and the table keeps its columns inside `overflow-x-auto`. Observed folds into the Credential cell as a third Meta line, "observed 4m ago".
- Below 768px, each member row stacks as a block via stylesheet rules. Native table semantics are restored with explicit `role="table|rowgroup|row|columnheader|rowheader|cell"` attributes, because Safari drops table roles when `display` changes. The `<thead>` is visually hidden, not `display:none`. Each `td` carries `data-label="<column header>"`, shown by `td::before { content: attr(data-label) }` as a muted Meta label in a two-column grid (label 96px, value fills).
  - Line 1: status glyph and label, Credential label, priority right-aligned as "prio 100".
  - Line 2: fingerprint, mono, `break-all`.
  - Then one grid row per window, then Observed.
  - Actions in a full-width flex row at the bottom: buttons 44px tall, Remove last.
  - Blocks separated by the 1px border. No horizontal scroll at 320px.
- At 320px the add form stacks every fieldset full width. The submit button is full width.

## Open questions

1. **Status vocabulary extension.** DESIGN.md calls the set closed, and three pool labels are new. Recommendation: add Disabled, Exhausted and Near limit to the table in DESIGN.md in the same commit as the page. Mapping them onto Needs me, Queued and Running would mislabel the states.
2. **Live countdowns.** Recommendation: none in v1. Server-rendered minute precision plus the absolute UTC time is enough for a 15m to 6h horizon. If wanted later, add `assets/countdown.js` that rewrites `<time>` text each 60 s, with no live region, stopped when `document.hidden`.
3. **"Next pick" marker.** Showing which member selection would pick next is the most useful single fact on the page. Show it only when it comes from the store's own selection ordering function, so no second copy of the order exists. If T-tasks do not expose it, omit the marker and keep "U of N usable".
4. **Host field for agent kinds.** Pools key on `(user, kind, host, label)`, and agent kinds use the default host. Recommendation: hide the Host field when an agent kind is selected. That needs script, so instead keep the field and add help text "Forge kinds only." Revisit if a JS policy appears.
5. **Does Enable clear Exhausted too?** ADR-0086 says Enable ends Disabled. Recommendation: show Enable only on Disabled, and let Exhausted end on its own.
6. **Label reuse after Remove.** Answered: removal deletes the row, so the label can be added again. Only a Credential with mint history in `github_app_mint` is tombstoned, and only a tombstoned row stays in the unique key `(user, kind, host, label)` and refuses a put with `tombstoned`. The help says "A removed label can be reused."
7. **Two-line rows.** This is a declared exception to the one-line row rule. The alternative of truncating the fingerprint hides identity, which the ADR says to show. Keep two lines.
8. **Expires and Last used on agent rows.** Open decision. The member row columns above carry neither, so the built page dropped both for agent kinds. A subscription token's expiry is then no longer visible, and the `DESIGN.md` 7-day Needs me rule has no input on this page. Either amend this spec to add Expires back, or accept the loss.
