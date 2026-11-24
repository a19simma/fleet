# Self-service Managed Box creation

Status: Proposed 2026-11-20. Built and wired: `AddMyBox` and `GetMyBox` in `crates/fleet-server/src/service/my_box.rs`, migration `0062_box_self_service.sql` (`box_user_audit`), `fleet box add`, `fleet box status` and the `fleet box setup` wizard that calls them (`crates/fleet-cli/src/setup.rs`). The partial unique index is migration 0060. Inferred, not part of the design: a call with boxes off writes no audit row. Amends ADR-0088 (Phase 2 adds self-service create). Builds on ADR-0042, ADR-0069 and ADR-0089. Amended by ADR-0105, ADR-0111 and ADR-0119 (the partial unique index of migration 0060 is replaced by a cap of three in migration 0077; `ListMyBoxes` and a box name on `GetMyBox` are added).

## Context

ADR-0088 built admin-only create: an admin runs `fleet box create` for a named User. A User who wants a Managed Box must ask an admin. The owner decided on 2026-11-20 that any signed-in User adds their own box with `fleet box add`, with no capability gate.

The admin RPCs carry a target user field. A self-service call must not carry one, because a field a client fills is a field a client can forge. The owner of the new box is the User behind the token.

## Decision

- **Open to every signed-in User.** No capability gate and no invitation. A User is signed in when the call carries a per-user API token.
- **Own RPC on a non-admin service.** `AddMyBox` and `GetMyBox` live on a new `FleetMyBox` service. The request holds no user field. The owner is the User behind the token. A Static Box token, a Per-Box token and the shared client token are refused, because none of them names a User who may own a box.
- **One live box per User, enforced by an index.** A partial unique index on `managed_box(owner_user_id) WHERE state NOT IN ('gone','failed_start','lost')` is the guard. The existing `OWNER_HAS_BOX` check gives the fixed refusal text on the common path, and `BoxManager::create_for_user` runs it before the slot cap, so a User with a box on a full node gets `ALREADY_EXISTS`. Under a race the index decides, and a test that drops the index goes red. A `failed_start` or `lost` box frees the index, so the User adds again.
- **Slot-full refusal reused.** `BoxManager::create_for_user` is the one create path. Ten active pods refuse the eleventh with the existing no-free-slot result. A paused box counts as live for the index below and does not count toward the ten (ADR-0111).
- **Rate limits.** 3 adds per User per hour and 20 adds per hour across all Users. Both are injected parameters of the service, set through `FleetService::with_my_box_limits`, with the defaults as constants. The windows are sliding windows like `cred::limiter`. Inferred, not part of the design: the windows live in process memory and reset on a server restart. An add refused for an existing box, a full node or a busy lock gives its add slot back. A separate per-User attempt window (`DEFAULT_ATTEMPTS_PER_USER`, 10 per hour, `MyBoxLimits::attempts_per_user`) is never refunded, so a flood of refused adds still ends in `RESOURCE_EXHAUSTED`. A User who already owns the most live boxes allowed is refused with `OwnerHasLiveBox` before any transaction or advisory lock. A call refused by a rate limit writes at most one `rate_limited` audit row per User per window.
- **Fixed refusals.** No client value reaches a `Status`.

| Refusal | Code |
|---|---|
| User already has a live box | `ALREADY_EXISTS` |
| No free box slot | `RESOURCE_EXHAUSTED` |
| Per-User or global rate limit | `RESOURCE_EXHAUSTED`, text distinct from no-free-slot |
| Boxes are off (`FLEET_BOXES_IMAGE` unset) | `FAILED_PRECONDITION` |
| Token names no User | `PERMISSION_DENIED` |

- **User audit table.** Every add that passes the boxes-on check writes a row to a new `box_user_audit` table, accepted or refused, except that a rate-limited refusal writes at most one row per User per window. An add holds at most two pool connections: a short transaction takes `FOR SHARE` on the User row and ends, the create runs, and the audit row is written in a fresh short transaction. The whole attempt, audit included, runs in a spawned task that the RPC awaits, so a dropped call still writes its audit row. The row holds the User id, the outcome, the box id when one exists and the time. It holds no client-supplied string. Admin create keeps its existing audit.
- **Idempotent CLI.** `fleet box add` prints the box name and state. On `ALREADY_EXISTS` it prints the existing box, "you already have box <name>", and exits 0. When the add was refused for a chosen name, the user has no live box, so the CLI reports that the name is not available.
- **Box names (amended 2026-11-23).** A box is named `sbx-` and the last six hex digits of a fresh UUIDv7, so a failed box does not advance a visible number. The tail is the random part; the leading digits are a timestamp. A clash on `managed_box_name_key` retries with a new UUID, up to 8 times. `fleet box add --name <name>` and `fleet box setup --name <name>` set the name instead: 1 to 24 bytes of `a-z`, `0-9` and hyphen, starting and ending with a letter or digit, not starting with `box-`, `sbx-` or `own-`. The name is also the pod name, so the grammar is a DNS label. It is validated once, in `AddMyBox`, with fixed refusal texts: `INVALID_ARGUMENT` for the rule and `ALREADY_EXISTS` for a name in use, which does not say who holds it. The `managed_box.id` integer stays the key; nothing derives it from the name. Names of existing boxes do not change (migration 0072).
- Delete stays admin-only. A User cannot delete their own box in Phase 2.

## Alternatives rejected

- A capability gate (`box-create`) granted by an admin. The owner decided against it: it keeps an admin in the path of every new User, and the ten-slot cap and the rate limits already bound the cost.
- A `user` field on the admin RPC, checked against the token. One service would hold two trust levels, and a missed check turns self-service into admin create.
- A lock-only guard for one box per User. A lock covers one server process and the reconciler. The index covers every writer.
- A waitlist or invitation. It adds state and an admin step for a node that has ten slots.

## Consequences

- Ten Users with active pods fill the node and the eleventh sees the no-free-slot refusal. A paused box frees its slot (ADR-0111); until the lifecycle flag is on, only an admin delete frees one.
- A User who repeats add and admin-delete cycles hits the per-User limit first. The global limit bounds the burst across Users.
- The refusal rows and the audit table give the signals a reviewer reads: adds per hour and refusals by kind.
- Open product question: whether a User may delete their own box. Phase 2 leaves it with admins.

## Amendment 2026-11-22 (ADR-0105)

`fleet box own` is a sibling of `fleet box add` for a box the user hosts. Self-service add for a Managed Box is unchanged (ADR-0105).

## Amendment 2026-11-22 (ADR-0111)

The eleventh-add refusal counts active pods. A `paused` box stays live for the unique index and holds no slot (ADR-0111).
