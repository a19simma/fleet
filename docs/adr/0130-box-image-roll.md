# Box image roll

Status: Proposed 2026-11-26. Built and wired behind `FLEET_BOXES_ROLL_IMAGE` (default on): `PodInfo.image`, the drift test, `ManagedBoxes::begin_roll`, `Lifecycle::roll_blocked`, the roll step of the reconcile pass, `MyBoxInfo.image_pending` and the `fleet box status` note. Postgres tests not run in the sandbox. The kube pod mapper and whether a pod delete returns before the pod is gone are unverified. Amends 0088, 0107 and 0126. Builds on 0111.

## Context

A managed box is a bare pod with `restartPolicy: Never`. Its image is set once at create from `FLEET_BOXES_IMAGE` (ADR-0107). A release pins a new digest in `infra/deployment.yaml`, but nothing compares a running pod with the configured image, so existing boxes keep the old image. The only way to move one was `fleet box delete` and `fleet box add`. That makes a new row and a new home volume `home-<box id>` (ADR-0126), so the User's Claude logins are not mounted and Jobs fail with "login directory is not available".

## Decision

- **Drift.** `PodInfo.image` is the image of the container named `box` in the pod spec, `None` when the pod has none. A pod drifts when its image has a `@sha256:` digest that differs from the digest of `BoxesConfig::image`. Only the digest is compared, so an admission webhook that rewrites the repository does not roll every box. A pod with no image, or an image with no digest, never drifts.
- **Eligible box.** A `ready` row whose pod is `Running` and drifted. `Lifecycle::roll_blocked` skips a box with a `QUEUED` or `RUNNING` Job on it, which includes a Job parked on an open Ask, or with an open shell. Idle timers do not count.
- **One at a time.** The roll step starts at most one box per pass, the lowest id first. It starts none while a roll is unfinished or any row is `starting`.
- **Sequence.** `ManagedBoxes::begin_roll` moves the row `ready` to `creating`, clears the pod name and UID and closes the box tokens in one transaction. The step then deletes the pod and creates the new one with `start_pod`, the same tail a resume uses: ensure the home claim, ensure the scratch claim, create the pod, `record_pod`. The row keeps its id, name and home volume, so the logins stay mounted. The new pod enrols like a first start.
- **In flight.** The manager holds the ids of rolls in progress in memory. A `creating` row in that set is not an interrupted create, and the reconcile pass leaves it to the roll step. While the old pod is still listed the step deletes it again. A create that answers `AlreadyExists` retries on the next pass and does not close the tokens again. Any other failure keeps the row `creating`, keeps the home claim and retries with the resume backoff (5 s doubling to 300 s).
- **No lifecycle needed.** The roll uses neither the `paused` state nor the volume clocks, so it works with `FLEET_BOXES_LIFECYCLE` off.
- **Flag.** `FLEET_BOXES_ROLL_IMAGE` is `on` or `off`, default on. Off leaves boxes on their image until they are deleted.
- **Visibility.** `MyBoxInfo.image_pending` is true for a box that drifted and waits, from the last reconcile pass of the server that answers. `fleet box status` appends a note to that row. `fleet box facts` already shows the image.
- **Delete then add.** It still makes a new box with a new home. The roll replaces that workflow.

## Alternatives rejected

- **Pause and resume.** The pause path needs `FLEET_BOXES_LIFECYCLE`, which is off in production, and starts the volume clocks.
- **A `rolling` state or column.** A migration for a flag that lives for seconds. A restart in that window leaves a `creating` row that the next pass moves to `failed_start`, the same outcome as any interrupted create.
- **Reuse the home volume on `add` after `delete`.** The roll removes the need, and a reused volume carries state that the User deleted the box to drop.
- **Roll all drifted boxes in one pass.** One bad image would take down every box at once.

## Consequences

- A box with a Job on it, including one waiting on an Ask, keeps the old image until the Job ends. Inferred, not part of the design: an Ask can wait for hours.
- A roll interrupts the box for the time a pod takes to stop and start, and any Job claimed in the window between the busy check and the token close is lost to the lease reaper and retried. Inferred, not part of the design: the window is milliseconds.
- A server restart during a roll leaves a `creating` row with no pod. The next pass moves it to `failed_start` with the reason `create_interrupted`, and its home volume expires on the normal clock with the lifecycle on.
- A roll that cannot create its pod retries without limit and holds the row `creating`. The server log names the failure.
- A release now ends at the pin. Boxes follow within a few passes of the new Deployment.
