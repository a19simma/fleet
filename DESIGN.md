# Design: Console

The fleet-server web UI is an operator dashboard for jobs, tokens and credentials, behind passkey login. See [ADR-0041](docs/adr/0041-web-ui.md) for the framework decision and [ADR-0051](docs/adr/0051-web-ui-styling-tailwind-daisyui.md) for the styling stack.

## Direction

An operate surface: the page answers "what needs me" before anything else. The tone is quiet and precise. Colour is reserved for status and links, everything else is grey on a flat surface. References: Linear and Geist for the dimmed sidebar, one-line rows and restraint; GitHub Primer for the colour roles.

- Each list is a table of one-line rows. The first column is the status.
- The sidebar sits one step darker than the page and carries three labelled groups and a footer. The active item has a 2px accent bar.
- Below 1024px the sidebar becomes a `<details>` menu. No script.
- Two themes, dark and light, with the same role tokens. Light applies through `prefers-color-scheme: light`. Dark applies when the OS states no preference. There is no toggle, cookie or script.

## Tokens

The SvelteKit UI (`ui/`) defines its tokens in `ui/src/app.css`, in the Tailwind `@theme` block: `--color-surface`, `--color-sunken`, `--color-line`, `--color-hover`, `--color-fg`, `--color-muted`, `--color-link`, `--color-on-link`, `--color-success`, `--color-warning`, `--color-info`, `--color-error` and `--color-neutral` carry the dark values below, and a `prefers-color-scheme: light` block on `:root` swaps in the light ones. Type is `--text-title`, `--text-body`, `--text-small` and `--text-meta`; space is `--spacing` (4px), `--spacing-row`, `--spacing-row-compact` and `--spacing-sidebar`; widths are `--container-content-list` and `--container-content-form`; radii are `--radius-field` and `--radius-badge`. Each row names the Rust UI variable for a role; the role order matches `ui/src/app.css`.

The Rust UI's tokens live in `crates/fleet-server/ui/input.css`. Colours, radii, border and depth are daisyUI theme variables named by role, defined twice: the `console` theme (dark, default) and the `console-light` theme. A `prefers-color-scheme: light` media block repeats the light values on `:root`. A test keeps the two copies equal. Fonts, type sizes, row heights and widths are `:root` custom properties.

| Role | Variable | Dark | Light |
| --- | --- | --- | --- |
| Surface | `--color-base-100` | `#0d1117` | `#ffffff` |
| Surface sunken (sidebar) | `--color-base-200` | `#090c10` | `#f6f8fa` |
| Border | `--color-base-300` | `#1c232c` | `#d0d7de` |
| Row hover | `--color-hover` | `#11161d` | `#f6f8fa` |
| Text | `--color-base-content` | `#c9d1d9` | `#1f2328` |
| Text muted | `--color-muted` | `#8b949e` | `#59636e` |
| Success | `--color-success` | `#3fb950` | `#1a7f37` |
| Warning | `--color-warning` | `#d29922` | `#9a6700` |
| Info | `--color-info` | `#58a6ff` | `#0969da` |
| Error | `--color-error` | `#f85149` | `#cf222e` |
| Neutral | `--color-neutral` | `#6e7681` | `#6e7781` |
| Link | `--color-link` | `#58a6ff` | `#0969da` |

Each daisyUI role has a `-content` colour for text on top of it, set in `input.css`. Links use the link role, which is a separate colour from success, so a link never reads as a badge. Neutral is a fill and border colour. Text for queued and inactive uses the muted role, because neutral text fails AA in the dark theme.

Every text colour listed above passes WCAG AA (4.5:1) on the surface in both themes, and text, muted and link pass on the sunken and hover surfaces. `crates/fleet-server/tests/it/web_shell.rs` computes this from the built stylesheet.

### Type

The root font size is 16px. UI text uses the system sans stack (`ui-sans-serif`, `system-ui`, `-apple-system`, Segoe UI). Data uses the monospace stack (`ui-monospace`, SF Mono, JetBrains Mono, Menlo, Consolas) for ids, hashes and logs. No web font is served. Counts, durations and times use tabular numerals.

| Use | Size | Line height |
| --- | --- | --- |
| Title | 20px | 28px |
| Body | 14px | 20px |
| Small | 13px | 20px |
| Meta, mono data, logs | 12px | 16px |

Mono data sits at 12 to 13px.

### Spacing and shape

- Spacing unit: 4px (`--spacing`), so `p-3` is 12px.
- Row height: 36px, compact 28px.
- Sidebar width: 224px. Content max width: 1120px for lists, 720px for forms.
- Radii: 6px for fields, buttons and boxes, 4px for badges.
- Border: 1px. No depth, no noise, no shadows.
- Focus: a 2px link-colour outline with 1px offset on `:focus-visible`.

## Status vocabulary

The set is closed. Labels are Title Case, each with a glyph and a colour, so status never depends on colour alone. The `status-*` classes in `input.css` draw the glyph. Lists sort in the order of this table.

| Label | Glyph | Class | Colour |
| --- | --- | --- | --- |
| Needs me | ▲ | `status-needs-me` | warning |
| Failed | ✕ | `status-failed` | error |
| Lost | ✕ | `status-lost` | error |
| Running | ● | `status-running` | info, slow pulse |
| Queued | ○ | `status-queued` | neutral |
| Done | ✓ | `status-done` | success |
| Inactive | – | `status-inactive` | neutral |
| Disabled | ▲ | `status-pool-disabled` | warning |
| Exhausted | ◌ | `status-pool-exhausted` | neutral glyph, muted text |
| Near limit | ◑ | `status-pool-near` | info |

Needs me applies to tokens expiring within 7 days, to Boxes with no heartbeat, to a pending Ask and to a Job with a pending Ask (ADR-0101). It applies to no other Job. The Running pulse stops under `prefers-reduced-motion: reduce`.

Disabled, Exhausted and Near limit apply only to Credential Pool members and their limit windows (ADR-0086, `docs/design/credential-pools.md`). A pool table sorts Disabled, Exhausted, Near limit, then Done labelled "OK", then Inactive labelled "No data". Pool rows are the one exception to one-line rows: the Credential cell stacks the label over the fingerprint in a 48px row.

## Components

Defined in `input.css`: `sidebar`, `sidebar-group-label`, `sidebar-link`, `sidebar-footer`, `mobile-menu`, `empty-state`, `secret-block`, `meta-grid` (a `dl` with 12px muted labels and 14px or mono values), `notice-info`, `notice-success`, `notice-warning`, `notice-error`, `tab-strip`, `num` (right-aligned numeric cell) and the table rules. Tables have no zebra striping: rows have a 1px bottom border and a hover surface. The `table-zebra` class is neutralised in `input.css` until pages stop using it.

## Rules

- Tailwind scans `crates/fleet-server/src/web` for class names. Every class is a literal string in Rust source. A name built at runtime (`format!("btn-{x}")`) is invisible to Tailwind and ships unstyled.
- Regenerate `crates/fleet-server/assets/ui.css` with `mise run css` and commit it. CI runs the build and fails on any diff. `mise run css:check` verifies locally.
- Use daisyUI 5 names: `fieldset` and `label`. `form-control` and the `*-bordered` variants are gone.
- The CSP is strict: no inline `style` attributes, no inline `<script>`. Style through classes and the stylesheet, script through files under `assets/`.
- The daisyUI plugin files are vendored under `crates/fleet-server/ui/vendor/`. See its README to update them.
