# Box lifecycle: pause, resume and per-owner volumes

Status: Proposed 2026-11-22. Built, not wired: migration `0070_box_lifecycle.sql`, the `paused` state, `owner_volume`, the per-job checkpoint columns, their store methods (`ManagedBoxes::pause`, `resume`, `set_pause_deadline`, `OwnerVolumes`, `Checkpoints`), the `FleetBoxLifecycle.AckCheckpoint` RPC and the `ResumeInfo` message exist and `FLEET_BOXES_LIFECYCLE` is read, defaulting to off. No reaper pass, resume path or platform change calls them. fleetd checkpoints on an open Ask and builds the resume start behind the box config keys `lifecycle` and `resume_session` (default off); the server never sends `ResumeInfo` yet. Amends ADR-0088, ADR-0090, ADR-0091, ADR-0093 and ADR-0108. Builds on ADR-0021, ADR-0089 and ADR-0102.

## Context

ADR-0088 defers idle scale to zero, so a Managed Box pod stays until an admin deletes it and ten Users fill the node. ADR-0091 makes scratch (workdirs and Docker data) an ephemeral Block volume, and the cluster class keeps released volumes (`Retain`), so scratch leaks. A box that waits on an Ask (ADR-0102) holds a slot for as long as the User takes to answer.

## Decision

- A `paused` Managed Box has no pod. The server deletes the pod on job-state timers, keeps the `managed_box` row, and keeps the owner's scratch claim and home volume until their own clocks run out. A fresh pod resumes the work from a checkpoint branch.
- Job states in this ADR: WORKING, WAITING_USER (an open Ask), WAITING_JOB, FINISHED and FAILURE exist in `docs/decisions.md` only. The code has `RUNNING` and the runner phase `AWAITING_INPUT` (ADR-0102). WAITING_USER means a `RUNNING` Job with an open Ask. Any other non-terminal Job state, WAITING_JOB included, keeps the pod.
- Timers, global config for now and per-user settings later: pause 10 minutes after the checkpoint ack of a WAITING_USER Job; pause 15 minutes after the last Job reaches FINISHED or FAILURE; scratch claim deleted 24 hours after the pod is gone; home volume deleted after 30 days idle.
- **Pause deadline.** Any `RUNNING` Job, any non-Ask non-terminal Job or an open Box shell (ADR-0090) means no deadline. Otherwise the deadline is the later of the two timers. The reaper stores it in `managed_box.pause_deadline_at`. A box pauses only when the deadline has passed and every Job on it has a checkpoint ack. The server never pauses without an ack.
- **State machine.** `ready` to `paused` (server reaper, deadline passed, acks present). `paused` to `creating` (the owner has a queued Job or answered an Ask, under the create advisory lock). `paused` to `gone` with retire reason `home_expired` at the home clock, or by admin delete. `ready` and `starting` to `lost` as today. `ManagedBoxes::set_state` refuses the first two moves: `pause` and `resume` own them because they change the owner's clocks.
- **Slots.** A paused box holds no slot and `count_live` skips it. It stays live for the unique index of ADR-0093, so its owner cannot add a second box. A resume with no free slot leaves the row `paused`, retries with backoff and reports "waiting for a free box slot".
- **`owner_volume`** holds one row per owner: `scratch_expires_at`, `home_expires_at`, `paused_at`. A pod that goes away sets scratch to now plus 24 hours and home to now plus 30 days; a pod created clears both. The reaper (5 second loop, timestamps from the Postgres clock) deletes scratch at its expiry and the home volume at its expiry. Each expiry clears the clock in a statement that rechecks `expires < now()`, and resume clears the clocks in the transaction that moves the row to `creating`, so an expiry that races a resume deletes nothing. Both run under the advisory lock.
- **Home expiry** moves the `paused` row to `gone`, fails a waiting Job with a fixed reason, marks the owner's remaining Claude logins `auth_failed`, and leaves the forge branch in place. `fleet box add` creates a new box afterwards.
- **Scratch** is one persistent claim per owner, `scratch-<id>` from the server-side owner id, shared by that owner's pods and Jobs. Same-user Jobs already share Docker (ADR-0091). The claim is ReadWriteOncePod if the lvm driver supports it (unverified, else ReadWriteOnce), Block, at most 8 GB. A resumed Job treats scratch as cache only and always clones the branch.
- **Checkpoint.** When a Job enters WAITING_USER, fleetd submits the Ask question first, then pushes a WIP branch and acks it with `AckCheckpoint` (branch, commit, Claude session id). The push is bounded to 120 seconds with 3 retries and backoff. fleetd owns only the push. A failed push sends no ack, the pod stays and the status line says so with a fixed text. The branch, commit and session id are validated once at the RPC boundary (`CheckpointBranch`, `CommitSha`, `ClaudeSessionId`). The columns live on `jobs` and survive a requeue.
- **Resume.** The server creates a fresh pod, fleetd claims the Job, receives `ResumeInfo`, clones the checkpoint branch and runs `claude --resume <session>` with the transcript from the home volume. Whether `--resume` works across pods is unverified. The fallback is a fresh `claude` with a continue prompt that carries the question, the answer and the branch. If the pod vanished before an ack, the Job is flagged `checkpoint_missing` and resumes from the base ref with the question and answer in the prompt.
- **Pause is a plain pod delete.** There is no Retire handshake. A Job that was running on the pod loses its lease and requeues (ADR-0021).
- **Feature flag** `FLEET_BOXES_LIFECYCLE` (`on` or `off`, default off, needs `FLEET_BOXES_IMAGE`). The data model migrates regardless of the flag.
- **Storage budget (ADR-0091).** 11 homes of 2 GB and 11 scratch claims of 8 GB, 88 GB of scratch in total. The ResourceQuota (ADR-0108) allows 24 PVCs and 11 pods. A pod admission policy allows PVC volumes named `^(home|scratch)-[0-9]+$`, and a claim policy requires scratch to be Block, at most 8 GB, ReadWriteOncePod and labelled with the owner.
- **Deleting scratch.** The class stays `Retain` because other workloads use it. To delete scratch the server patches the bound PV to `persistentVolumeReclaimPolicy: Delete`, then deletes the claim. Its ClusterRole holds `persistentvolumes` get and patch only, and a ValidatingAdmissionPolicy limits it to flipping that one field on PVs whose `claimRef.namespace` is `fleet-boxes` and whose class is `lvm-local-nvme`. A claim that is `Terminating` reads as absent.

## Alternatives rejected

- A Retire handshake before pause: it adds a protocol and a failure mode for no gain, since the lease already requeues a Job whose pod vanishes.
- Ephemeral scratch kept as is: it loses the Docker cache on every pause and still leaks on `Retain`.
- Per-user timers from the start: no User has asked, and a global default is enough to ship.
- A cluster-wide PV delete grant without a policy: a wider authority than the closed pre-alpha needs.

## Consequences

- Idle boxes free their slot, so more than ten Users can hold boxes. Inferred, not part of the design: the PVC quota of 24, not the slot cap, then bounds how many owners hold volumes, and a create that hits it is refused. Sizing that bound is open.
- Raw block residue may remain after a logical volume is reused. Accepted for pre-alpha. Inferred, not part of the design: homelab confirms whether the provisioner zeroes a released volume.
- A resume costs a pod start (10 to 17 seconds measured, ADR-0088) plus a clone, and may lose the in-process Claude state if `--resume` fails across pods.
- Docker data survives a pause only on scratch within 24 hours. `docker-data.sh` formats only a blank device (`blkid -p` finds no signature), runs `e2fsck -p` on an ext4 device and refuses any other signature.
- Homelab applies the quota, role and policy changes (ADR-0108) before the flag goes on.
