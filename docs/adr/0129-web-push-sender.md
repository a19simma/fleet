# Web Push sender

Status: Proposed 2026-11-26. Built: migration `0079` (`push_subscription`), `FleetPush` (`Subscribe`, `Unsubscribe`, `ListMyDevices`), the sender in `crates/fleet-server/src/push.rs`, the trigger in `SubmitAsk`, and the UI register and unregister calls. Off until `FLEET_VAPID_PRIVATE_KEY` and `FLEET_VAPID_SUBJECT` are set. The tests that need Postgres did not run in the sandbox, and no push has reached a real device. Supersedes the subscription-storage bullet and the crate remark in ADR-0104. Builds on ADR-0040, ADR-0101 and ADR-0104.

## Context

ADR-0104 chose Web Push with an empty payload and left the server half open. The phone needs a notification when an agent submits a decision, and the Ask text must not leave the server. The sender makes outbound HTTPS requests to URLs a client supplied, so the endpoint is untrusted input.

## Decision

- **Storage.** `push_subscription` holds one row per user and endpoint. The endpoint, the `p256dh` key and the auth secret are sealed with `cred/seal.rs`, with the user, the endpoint hash and the field name in the AAD. `endpoint_hash` is SHA-256 of the endpoint and is the only plain column that identifies a device. A user holds at most 10 rows. Subscribing an endpoint that another user holds removes that user's row: a browser subscription belongs to one person at a time. Deleting the user cascades.
- **RPCs.** `FleetPush` is person scope and takes the session arm with a CSRF token. `Subscribe` parses the endpoint and keys once and stores them. `Unsubscribe` drops one endpoint. `ListMyDevices` returns an opaque device id, the push service host and the creation time, never the endpoint. Without a VAPID key every RPC answers `FAILED_PRECONDITION`.
- **Endpoint allowlist.** An endpoint must be `https`, a lowercase DNS host with no userinfo, port or fragment, and equal to its own URL serialisation. The host must be `fcm.googleapis.com`, `updates.push.services.mozilla.com`, or a subdomain of `push.apple.com` or `notify.windows.com`. Everything else is refused with a fixed message. The check runs again when a stored row is opened.
- **No private addresses.** The sender resolves the host once, requires every address to be global unicast, dials one of them on port 443, verifies the certificate for the host name and follows no redirect. An address that fails the check is never dialled.
- **Payload.** None. The request is a `POST` with `Content-Length: 0`, `TTL: 3600`, `Urgency: normal` and `Topic: fleet-asks`. The service worker fetches `/decisions/summary` after the push, so no job text leaves the server.
- **VAPID.** `Authorization: vapid t=<jwt>, k=<public key>`. The JWT is ES256 with `aud` set to the endpoint origin, `exp` 12 hours out and `sub` from `FLEET_VAPID_SUBJECT`. The private key is a PKCS#8 PEM in `FLEET_VAPID_PRIVATE_KEY`, read from the environment like the other server secrets and held in a redacting wrapper. The server logs the public key at start. `jsonwebtoken` with `rust_crypto` signs it, and a test verifies the signature with the public key.
- **Trigger.** `SubmitAsk` notifies the owner after a successful submit of a top-level ask or a reroll version. A child ask does not notify, and an idempotent replay does not notify. A second notification for the same user inside 30 seconds is dropped. At most 8 rounds run at once.
- **Delivery.** The send runs in a spawned task, so `SubmitAsk` never waits on it. Each endpoint gets up to 3 tries with doubling delay on a network failure, 429 or 5xx. A 404 or 410 deletes the subscription. Any other status is logged by code and host and not retried.
- **Crate.** No new crate. The sender reuses `jsonwebtoken`, `ring`, `pem`, `hyper` and `rustls`, which are already in the lockfile. This replaces the remark in ADR-0104 that the push crate goes through `cargo deny`.

## Consequences

- cert-manager creates Secret `fleet-vapid` from `infra/vapid-certificate.yaml`: an ECDSA P-256 key, PKCS#8, `rotationPolicy: Never`, in key `tls.key`. `FLEET_VAPID_SUBJECT` is a plain env value in `infra/deployment.yaml`. The Deployment reads the key as optional. The server refuses a SEC1 PEM.
- Deleting Secret `fleet-vapid` or changing the Certificate's key mints a new key and invalidates every subscription. Back the Secret up first.
- The `FLEET_VAPID_PUBLIC_KEY` the UI uses is the public key the server logs. A mismatch makes the push service refuse the subscription.
- The allowlist needs a code change to admit a new push vendor.
- Inferred, not part of the design: Safari on iOS pushes through `web.push.apple.com`, which the `push.apple.com` suffix covers.
- Accepted risk from the security review: a signed-in user who learns another user's endpoint URL can subscribe it and remove that user's row. The endpoint is a capability URL the browser keeps secret, and the loss is one device's notifications.
- Accepted risk: any label under `push.apple.com` or `notify.windows.com` passes the allowlist. Every resolved address must still be global unicast.
- The sealed keys are stored for a later payload push and no code reads them today. The key ring loads once at start, so the three sealed fields of a row share one key id.
