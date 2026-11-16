# Layer ownership and visibility

Status: Proposed 2026-11-15. Built: the server enforces these rules in the `FleetLayers` RPCs, the worker read `FleetWorker.GetJobLayers` and the web layer pages. Builds on ADR-0069 and ADR-0080. Amends ADR-0069.

ADR-0080 adds the Platform layer and the Box layer. Boxes have no owner column; ownership of a Box name exists only through the per-Box token of ADR-0069. This ADR says who edits and who reads each layer. Points marked "Architect recommendation, taken under the 2026-11-15 decision" were not answered by the user.

## Decision

### Platform layer

- Only an Admin edits it. The user decided this.
- Every signed-in User reads it. Architect recommendation, taken under the 2026-11-15 decision.

### Box layer

- A Box layer is keyed by `(user_id, box name)`. Architect recommendation, taken under the 2026-11-15 decision.
- Only the User who holds an active ADR-0069 per-Box token for that Box name edits it. The user decided the Box owner edits it; the token as proof of ownership is the architect recommendation, taken under the 2026-11-15 decision.
- Only that User reads it. Any other caller gets `NOT_FOUND`, the same as a missing layer, so a read does not reveal another User's layer. Architect recommendation, taken under the 2026-11-15 decision.
- A per-Box token never writes a layer: layer writes are client-scope RPCs, and a per-Box token yields no `Caller` (ADR-0069).

### fleetd reads

Architect recommendation, taken under the 2026-11-15 decision: fleetd reads the pinned layer texts through a lease-bound worker read. It carries the Box, lease and Job-owner checks of ADR-0033, ADR-0035 and ADR-0069, like `GetProfileBlob`.

## Consequences

- A token revoked and re-issued under the same Box name to another User does not carry the first User's Box layer: the key holds the `user_id`.
- An Admin has no read of another User's Box layer through the client RPCs.
- Inferred, not part of the design: a User whose per-Box token expired keeps the stored Box layer but cannot edit it until a new token for that name is issued.
