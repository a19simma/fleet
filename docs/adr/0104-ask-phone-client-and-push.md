# Ask phone client and push

Status: Proposed 2026-11-22. Updated 2026-11-26: the client is built and wired in code. The `fleet ask list`, `show` and `answer` commands are built and wired to `FleetAsks`. The inbox, review stack, manifest and service worker live under `ui/src/routes/(app)/decisions/` and pass tests on fixtures, and `grpcAskSource` wires them to `FleetAsks`, tested against fakes and not yet run against a live server. Push is built on the client, and ADR-0129 supersedes the subscription-storage bullet with the server sender. See `docs/asks-phone-readiness.md`. Builds on ADR-0042 and ADR-0072.

## Context

The owner answers Asks from a phone. The client needs a session that survives the installed app and a way to say that a Job waits, without sending the Ask text through an outside service.

## Decision

- **Client.** A mobile-first PWA route group `ui/src/routes/(app)/asks/` in the SvelteKit app, with a manifest and a service worker. The spec is `.workmux/ref/DESIGN-SPEC.md`, kept by the designer agent.
- **Auth.** The existing passkey session. On iOS the installed app has its own cookie jar, so the user signs in inside it once. No narrow phone token in alpha.
- **Gestures.** Right swipe picks or approves. Left swipe skips to the next card (client only). Up opens the steer sheet. Each gesture has a button for keyboard and screen reader use.
- **Answers wait for the server.** No optimistic update. Delivery is final.
- **Voice.** None. The text field takes the OS dictation.
- **Push.** None in Wave 1. Wave 2 adds Web Push with VAPID P-256, an empty payload and a deep link. The browser vendor sees that a notification went out and never its content. The service worker always shows a notification, because browsers revoke a subscription after repeated silent pushes. iOS needs 16.4 or later and the Home Screen install.
- **Subscription storage.** Superseded by ADR-0129: `push_subscription` holds the endpoint and keys sealed with `cred/seal.rs`, the VAPID key is an environment secret, and the sender adds no crate.
- **Needs me.** A pending Ask counts as Needs me, and so does a Job with one (`CONTEXT.md`, `DESIGN.md`).

## Alternatives rejected

- ntfy. One more host and a topic secret.
- A native app. A developer fee and a store review for an alpha.
- Email. A weak fit for a swipe.

## Consequences

- A stolen full API token can answer Asks. A narrow scope waits for a native app or ntfy action buttons.

## Unverified

- Web Push delivery on the installed iOS app. The constraints come from vendor documentation read by the architect, not from a run.
