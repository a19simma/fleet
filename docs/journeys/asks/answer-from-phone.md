# Journey: answer a Job's Ask from a phone

Status: server half built. The Ask RPCs run against the store; fleetd and the phone UI are not built. Stage: alpha (docs/features.md).

- **User**: a signed-in fleet User with a passkey and a Job submitted with asks on.
- **Critical**: yes. Failure leaves a Job idle with a box slot held. The feature is alpha, so no probe and no SLO run yet.
- **Features spanned**: asks, phone client, job routing.
- **Journey test**: server half in `crates/fleet-server/tests/it/ask_rpc.rs` (`an_answer_from_the_phone_reaches_the_job_after_the_undo_window`), with a fake job client. The fleetd and UI halves are not written.

## Steps

| # | User does | User sees |
|---|---|---|
| 1 | Submits a Job with `fleet submit --ask` | Job id |
| 2 | The Job asks a Decision | The Job phase shows AWAITING_INPUT; the Asks list shows one card from the Job |
| 3 | Opens the app on the phone and swipes right on an option | The server reply, then the card leaves the list |
| 4 | Watches the Job | The Job continues with the chosen option |
| 5 | The Job submits a Plan | A plan card with steps, risks and embedded decisions |
| 6 | Steers: edits a step and approves | The Job follows the steer and carries on |
| 7 | Leaves a later Ask unanswered | At expiry a Decision takes its default; a Plan stops the Job and writes the plan to a file |

## Readiness review

| Item | Answer |
|---|---|
| Failure modes | Phone offline; stale version answered; Job ends with an open Ask (`cancelled`); box lost; Ask caps reached |
| Rollback | `ask_enabled` false in fleetd config; asks are opt-in per Job |
| Probe and SLO | None while alpha |
