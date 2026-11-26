# Per-box volumes and lifecycle clocks

Status: Proposed 2026-11-24. Built: migration `0078`, `BoxId` and the per-box claim names in the pod and PVC builders, the platform calls keyed by box, the per-box `box_volume` clocks, and the expiry pass over boxes. Not wired to a cluster: the dev cluster has not run a second box. Not run against a database in the sandbox. Amends 0111 and 0119 (per-box, not per-owner, volumes and clocks). Builds on 0091 and 0108.

## Context

ADR-0119 lets a User own three boxes. ADR-0111 named the home and scratch claims `home-<owner id>` and `scratch-<owner id>`, both `ReadWriteOncePod`, and kept one `owner_volume` clock row per owner. A second pod of one owner cannot mount a `ReadWriteOncePod` claim that the first pod holds, so a second `fleet box add` ended `failed_start`. The cluster admission policy allows claim names that match `^(home|scratch)-[0-9]+$`, and a scratch claim must carry the label `fleet.simonmalm.com/owner` with the same number as its name.

## Decision

- **Names.** A box's volumes are `home-<box id>` and `scratch-<box id>`, where the number is `managed_box.id`. `BoxId` in `boxes/spec.rs` is the validated positive id and owns both names. `BoxSpec::new` takes the box name, the box id and the owner id. The pod still carries the owner digest label `fleet.dev/owner`.
- **Scratch label.** The claim label `fleet.simonmalm.com/owner` keeps its key, because the claim policy reads it, and now holds the box id. The policy compares it with the number in the claim name, so it passes unchanged. The key is a misnomer. Renaming it needs a policy change in the homelab repo, which has its own approval path.
- **Platform calls.** `delete_home_pvc`, `delete_scratch_pvc` and `get_pvc_state` take a `BoxId`. `FakePlatform` keys its claims and its `ReadWriteOncePod` hold check by box.
- **Clocks.** Migration `0078` drops `owner_volume` and creates `box_volume`, keyed by `box_id` with a foreign key to `managed_box`. A pod that goes away starts that box's scratch clock (24 hours) and home clock (30 days). A pod created or a resume clears them. `pause` and `resume` write the row of the box they move. `BoxVolumes` replaces `OwnerVolumes`, and the expiry lists return box ids.
- **Expiry.** The pass skips a box that has an active pod, deletes the box's scratch claim, or the scratch and home claims at the home clock, and moves that box's `paused` row to `gone` with the reason `home_expired`. Another box of the same owner is untouched.
- **Home expiry effects.** `expire_home_effects` takes the box id. It fails the `RUNNING` Jobs parked on that `paused` box and marks `auth_failed` the Claude logins whose `login_box` is that box. Before this change it marked every managed-home login of the owner.
- **Removed.** `Lifecycle::paused_name` has no caller left and is deleted.

## Alternatives rejected

- **Keep owner ids and switch the claims to `ReadWriteMany`.** A Block scratch claim cannot be shared by two guests at once, and the policy requires `ReadWriteOncePod`.
- **Number the volumes per owner and slot (`home-<owner>-<n>`).** The admission policy allows only `^(home|scratch)-[0-9]+$`, so it needs a homelab change for no gain over the row id.
- **A `box_id` column on `owner_volume` with the owner key kept.** Two rows of one owner break the primary key, and the owner key then means nothing.

## Consequences

- Scratch is no longer shared between the boxes of one owner. ADR-0091 and ADR-0111 said it was. Docker caches are per box, and a Job on the second box pulls its images again.
- Inferred, not part of the design: the PVC quota of 24 (ADR-0108) fits 12 boxes at two claims each. Three boxes per User on the 8 to 10 box sandbox node stay under it, but homelab confirms the number.
- The migration drops the old clock rows. A box that paused before it has a home volume `home-<owner id>` that no row names now. Fleet is closed pre-alpha, so the old claims are left for a manual cleanup, and a box resumed after the migration gets a new empty home.
- The pause plan and the resume check still read the owner's queued Jobs: a queued Job of the owner blocks the pause of every box and counts as work for every paused box. Claim by any owned box and on-demand creation (later lanes) decide the final rule.

## Amendment 2026-11-26 (ADR-0130)

An image roll recreates the pod on the same `home-<box id>` and scratch claims. `fleet box delete` then `fleet box add` still makes a new home (ADR-0130).
