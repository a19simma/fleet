# Box set per user

Status: Proposed 2026-11-24. Built in the server and CLI: migration `0076`, the cap in the store and manager, `ListMyBoxes`, the optional box name on `GetMyBox`, the shell home target and `fleet exec --box`. Not built: pod and volume builders for a second box, reconciler creation on demand, claim by any owned box, login seeding. Not run against a database in the sandbox. Amends 0087, 0088 and 0093. Builds on 0109.

## Context

A hosted box runs one Job at a time (ADR-0109), so a User who wants several Jobs at once on one login set needs several boxes. Migration `0060` allowed one live Managed Box per owner through the partial unique index `managed_box_one_live_per_owner`, and every owner lookup in the server assumed a single row. Fleet is closed pre-alpha. The sandbox node fits about 8 to 10 boxes.

## Decision

- **A box set.** A User owns up to `MAX_BOXES_PER_USER` (3) live Managed Boxes. A row is live in any state except `gone`, `failed_start` and `lost`. A `paused` row counts, so pausing a box does not free a place.
- **One enforcement point.** Migration `0076` drops `managed_box_one_live_per_owner` and adds the trigger `managed_box_cap` on `INSERT`. The trigger takes `pg_advisory_xact_lock` on the owner, counts the owner's live rows and raises `unique_violation` on constraint `managed_box_live_cap` when the count is already at the cap. Concurrent adds of one owner queue on the lock, so the second sees the first one's row after it commits. The constant lives in the trigger and in `MAX_BOXES_PER_USER`, and a test adds up to the cap and one more.
- **Keys and names.** `managed_box.id` stays the key and `managed_box_name_key` keeps names unique across all owners. A box keeps its name for life.
- **Refusal.** An add at the cap answers `ALREADY_EXISTS` with the fixed text `you already have the most boxes allowed (3)`. The audit outcome stays `already_has_box`. The error variant keeps the name `OwnerHasLiveBox`, which now reads "the owner is at the cap".
- **Reads.** `ListMyBoxes` returns every live box of the caller. `GetMyBox` takes an optional box name. With no name and one live box it answers as before. With no name and several it answers `FAILED_PRECONDITION` with a fixed text that lists the caller's own box names, oldest first. A name that is not the caller's answers `NOT_FOUND`, the same as an unknown name.
- **Calls that assumed one box.** The shell home target with an empty box name follows the same rule: one live box opens, several refuse with the list. `fleet exec` filters its picker with `--box <name>`. `fleet box setup` and `fleet box facts` take a box name. The box facts RPC already took a name and refused an empty name over several boxes (ADR-0110).
- **Access.** Nothing changes about who may reach which box. A named box is checked against the caller's id first, as before, and a box of another User answers as an unknown name.
- **Creation.** Only `AddMyBox` and `CreateManagedBox` insert rows in this change. The reconciler never creates a box on its own here.

## Alternatives rejected

- **A cap read from a table or setting.** The cap is a closed pre-alpha constant. A table makes the trigger depend on a second row to lock.
- **A deferred constraint trigger.** It checks at commit and lets two transactions both pass. The advisory lock closes that.
- **Counting only non-paused rows.** A paused row keeps a name, a home volume and a place in the list, and resumes without a count check.
- **A new error variant for the cap.** It renames an audit outcome and a client-visible code with no new behaviour.

## Consequences

- Two `AddMyBox` calls of one User race on the advisory lock and one of them gets the refusal text. Different Users never wait on each other.
- The per-User add window of `DEFAULT_ADDS_PER_USER` (3) equals the cap. A User who fills the set uses the whole hourly window.
- Inferred, not part of the design: the home and scratch volumes are `home-<owner id>` and `scratch-<owner id>`, `ReadWriteOncePod` (ADR-0111, the homelab admission policy allows only these two names). A second pod of one owner cannot mount them while the first runs, so a second box needs per-box volume names, which the pod and volume lane has to add together with the admission policy. Until then a second box starts and fails to start.
- The lifecycle queries keyed by owner (`has_active_pod`, `paused_name`) and the owner volume clocks still treat the owner as one unit. The lane that builds per-box volumes revisits them.
- Login fan-out (ADR-0121) no longer needs to drop the index in its tests.
