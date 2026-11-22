# Boxes page visibility

Status: Accepted 2026-11-12. Amends the consequences of ADR-0069. Cites ADR-0015 and ADR-0052 as precedent. Amended by ADR-0105.

The Boxes page lists Boxes and their state. ADR-0069 binds each Box token to one User and makes Box names one global namespace. This ADR fixes who sees which Box.

## Decision

Each signed-in User sees only their own Boxes:

- Boxes whose active token the User issued.
- The names of the User's own active Box tokens that have no heartbeat, with state "never".

There is no cross-user visibility and no admin see-all path. A global platform admin section comes later and gets its own ADR. Job detail reached from `/boxes` follows the same own-only rule.

ADR-0015 (Fleet reads from the server) and ADR-0052 (profile ownership and visibility) are the precedent: reads are scoped to the owning User.

### Box state mapping

| Heartbeat state | Status |
| --- | --- |
| live and idle | Done |
| busy (a RUNNING job on the Box) | Running |
| lost | Lost |
| stale | Inactive |
| never | Needs me |
| unknown (no heartbeat) | Needs me |

Status words and glyphs are defined in `DESIGN.md`.

### Freshness

The page has no auto-refresh. It shows an "as of" stamp taken from the database clock and a Refresh link.

## Consequences

- ADR-0069 says Box names are one global namespace and that `ALREADY_EXISTS` reveals a taken name. That stays. The Boxes page adds no second way to learn another User's Box.
- A User who holds a name can see it as "never" until the Box first reports. A Box on the static shared token appears for no User, because no User issued a token for it.
- An admin cannot see another User's Boxes until the platform admin section and its ADR exist.

## Amendment 2026-11-22 (ADR-0105)

An own box shows to its owner only (ADR-0105).
