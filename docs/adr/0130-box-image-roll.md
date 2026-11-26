# Box image roll

Status: Proposed 2026-11-26. Built and wired behind `FLEET_BOXES_ROLL_IMAGE` (default on): `PodInfo.image`, the drift test, `ManagedBoxes::begin_roll`, migration `0081`, the roll step of the reconcile pass, `MyBoxInfo.image_pending` and the `fleet box status` note. Postgres tests not run in the sandbox. The kube pod mapper and whether a pod delete returns before the pod is gone are unverified. Amends 0088, 0107 and 0126. Builds on 0111.

## Context

A managed box is a bare pod with `restartPolicy: Never`. Its image is set once at create from `FLEET_BOXES_IMAGE` (ADR-0107). A release pins a new digest in `infra/deployment.yaml`, but nothing compares a running pod with the configured image, so existing boxes keep the old image. The only way to move one was `fleet box delete` and `fleet box add`. That makes a new row and a new home volume `home-<box id>` (ADR-0126), so the User's Claude logins are not mounted and Jobs fail with "login directory is not available".

## Decision

- **Drift.** `PodInfo.image` is the image of the container named `box` in the pod spec, `None` when the pod has none. A pod drifts when its image has a `@sha256:` digest that differs from the digest of `BoxesConfig::image`. Only the digest is compared, so an admission webhook that rewrites the repository does not roll every box. A pod with no image, or an image with no digest, never drifts, so a mapper or webhook miss rolls no box.
- **Eligible box.** A `ready` row whose pod is `Running` and drifted. `Lifecycle::roll_blocked` skips a box with a `QUEUED` or `RUNNING` Job on it, which includes a Job parked on an open Ask, or with an open shell. Idle timers do not count.
- **One at a time.** The roll step starts at most one box per pass, the lowest id first. It starts none while a roll is unfinished or any row is `starting`.
- **Sequence.** `ManagedBoxes::begin_roll` moves the row `ready` to `creating`, clears the pod name and UID and closes the box tokens in one transaction. The step then deletes the pod and creates the new one with `start_pod`, the same tail a resume uses: ensure the home claim, ensure the scratch claim, create the pod, `record_pod`. The row keeps its id, name and home volume, so the logins stay mounted. The new pod enrols like a first start.
- **Persisted.** Migration `0081` adds `roll_started_at`, `roll_from_uid` and `roll_attempts` to `managed_box`. A `creating` row with `roll_started_at` set is mid-roll. `begin_roll` stamps it with the old pod's UID, and `record_pod` and every `set_state` clear it. The reconcile pass reads these rows each pass and leaves them to the roll step, so a restart or a new leader neither fails the row as an interrupted create nor starts the home volume clock. The backoff timer alone lives in memory and a restart resets it.
- **Atomic start.** `begin_roll` locks the row `FOR UPDATE`, runs the Job and shell check, then moves the row and closes the tokens in the same transaction. Every Job claim, scoped to an owner or not, takes the rows of the box name `FOR SHARE` and gets no Job from one that is mid-roll. A shell open already reads the row `FOR SHARE` in the transaction that inserts the session. A claim or open that commits first is seen by the check, and one that comes later waits for the roll.
- **In flight.** While the old pod is still listed (UID equal to `roll_from_uid`) the step deletes it again. A listed pod with another UID is the new pod whose `record_pod` failed: the step records it, unless its digest is readable and differs from the pin, which fails the roll at once and deletes the pod. The pod is deleted before the row changes state, so a failed delete leaves the roll in place and the next pass retries it. A create that answers `AlreadyExists` retries on the next pass and does not close the tokens again. Any other failure keeps the row `creating`, keeps the home claim, counts an attempt and retries with the resume backoff (5 s doubling to 300 s).
- **Bound.** A roll older than 900 seconds or with 8 counted attempts moves the row to `failed_start` with the reason `roll_failed`. The home volume clock does not start, so the home claim stays. The failed row no longer blocks the roll of other boxes.
- **No lifecycle needed.** The roll uses neither the `paused` state nor the volume clocks, so it works with `FLEET_BOXES_LIFECYCLE` off.
- **Flag.** `FLEET_BOXES_ROLL_IMAGE` is `on` or `off`, default on. Off leaves boxes on their image until they are deleted.
- **Visibility.** `MyBoxInfo.image_pending` is true for a box that drifted and waits, from the last reconcile pass of the server that answers. `fleet box status` appends a note to that row. `fleet box facts` already shows the image.
- **Delete then add.** It still makes a new box with a new home. The roll replaces that workflow.

## Alternatives rejected

- **Pause and resume.** The pause path needs `FLEET_BOXES_LIFECYCLE`, which is off in production, and starts the volume clocks.
- **A new `rolling` state.** The state machine and every `match` over it gain a state for a window of seconds. Three columns on the row carry the roll without one.
- **An in-memory roll marker.** A restart mid-roll made the next pass fail the row as an interrupted create and start the home expiry.
- **Reuse the home volume on `add` after `delete`.** The roll removes the need, and a reused volume carries state that the User deleted the box to drop.
- **Roll all drifted boxes in one pass.** One bad image would take down every box at once.

## Consequences

- A box with a Job on it, including one waiting on an Ask, keeps the old image until the Job ends. Inferred, not part of the design: an Ask can wait for hours.
- A roll interrupts the box for the time a pod takes to stop and start, and any Job claimed in the window between the busy check and the token close is lost to the lease reaper and retried. Inferred, not part of the design: the window is milliseconds.
- A server restart during a roll resumes it from the row. Rows left `creating` by a build before migration `0081` carry no roll stamp, so the first pass after the deploy fails them as `create_interrupted`. Accepted: Fleet is closed pre-alpha, and the home volume stays until its clock runs.
- A roll that cannot finish fails the row after 900 seconds or 8 attempts. The home volume stays and an operator decides. A pod whose image the mapper cannot read never rolls, so a broken mapper leaves boxes on their image.
- The start bound of 180 seconds counts from the last pod record, held in `starting_at` (migration `0082`), not from `created_at`. Release 0.6.22 counted from creation, so a rolled box failed as `start_timeout` on the pass after its roll began. A resumed box shared the bug.
- A release now ends at the pin. Boxes follow within a few passes of the new Deployment.
