# Web UI redesign: light/dark themes, three-group nav, asset scripts

Status: Accepted 2026-11-12. Amends ADR-0051 and section 3 of ADR-0062.

The web UI grew page by page into one dark console with a flat list of nav links. This ADR fixes the theme, type, grid, navigation, URLs and script policy for the redesign. The status vocabulary and the visual tokens live in `DESIGN.md`.

## Decision

### Theme and type (amends ADR-0051)

ADR-0051 chose a single dark console theme. The UI now has a light and a dark theme.

- The theme follows `prefers-color-scheme`. When the OS states no preference, the theme is dark.
- There is no toggle, no cookie and no new route.
- The root font size is 16px and spacing uses a 4px grid.
- The UI font is a sans family. Ids, hashes and logs use a mono family.
- Generated CSS stays committed (ADR-0051).

### Scripts (amends ADR-0062 section 3)

ADR-0062 section 3 says the job page stays server-rendered with no new JS. That rule now allows one exception: a script file under `assets/`, served by its own `include_str!` route, may provide jump-to-failure on the job page. Inline script stays forbidden. The CSP stays `script-src 'self'`.

### Navigation

The sidebar has three groups:

- **Run**: Jobs, Boxes, Work, Pitfalls.
- **Setup**: Profiles, Environments, Repositories, Remotes, Credentials and Platform layer. The admin-only Catalog entry left with the Catalog (ADR-0078).
- **Access**: Tokens.

Account and Sign out sit in the sidebar footer.

### URLs

- `/hosts` becomes `/remotes`. The old GET path redirects. The old POST paths keep working and answer with a 308.
- The Tokens area has two URLs, `/tokens` and `/box-tokens`, under one Tokens nav entry with shared tabs.

### Status vocabulary

The closed set of seven statuses (Needs me, Failed, Lost, Running, Queued, Done, Inactive), their glyphs, the unknown mapping and the sort order are defined in `DESIGN.md`, not here.

### Archive tab

A job is archived when it is in a terminal state and finished more than 7 days ago. The rule is derived at read time. It needs no migration.

### Box token page note

Revoking a per-Box `fbx_` token (ADR-0069) makes that token fail with `UNAUTHENTICATED` on its next call. A request already past authentication finishes. A Box running on the static shared `FLEET_TOKEN` pool is not affected by a revoke. The `/box-tokens` page states this beside the revoke action.

## Consequences

- Every page needs both palettes. `mise run css:check` covers the regenerated CSS.
- Links and bookmarks to `/hosts` keep working through the redirect. Forms that post to the old paths keep working through the 308.
- A second script needs its own asset file and route. Nothing else about the CSP changes.
