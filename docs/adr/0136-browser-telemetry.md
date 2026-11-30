# ADR-0136: Browser telemetry

Status: Proposed 2026-11-30. Built in fleet-ui behind `FLEET_TELEMETRY_ENABLED` (default off): the client, the `/telemetry` ingest route, the OTLP forwarder and `traceparent` propagation into gRPC. Not built: fleet-server reading `traceparent`, an exported fleet-ui server span, sampling of successful requests, stack traces. Not run against a live Alloy, Loki or Tempo. Builds on ADR-0104, ADR-0129 and ADR-0134. Distinct from the Job telemetry of ADR-0029, ADR-0030 and ADR-0055.

## Context

A push toggle on a phone failed with a 409 and nobody could read the browser console, so the failure was invisible. fleet-ui runs on phones and needs errors, failed requests and traces in our own Loki and Tempo, not a SaaS.

Research of 2026-11-30 (links in `.workmux/REPORT.md`):

- The OpenTelemetry JS browser path is in motion: `sdk-trace-web` is removed, `instrumentation-fetch` is deprecated, and its replacements (`@opentelemetry/browser-sdk` 0.9.1, `browser-instrumentation` 0.12.1) are 0.x experimental. The logs exporter is 0.301.x and experimental. The SDK id generator uses `Math.random()`.
- Faro 2.15.0 sends one JSON body to an Alloy `faro.receiver`. It pulls in OTel for traces, and no bundle size is verified.
- PostHog batches on a 3 s timer, flushes with `sendBeacon` on unload, retries only status 0 and 5xx with jittered backoff, keeps the queue in memory and rate-limits on the client.
- Alloy and Collector receivers need CORS for a cross-origin page and have no per-client rate limit or attribute allowlist. `sendBeacon` queues at most 64 KiB, sets no headers and sends cookies.
- fleet-server exports no traces today. `tracing_subscriber::fmt` only.

## Decision

- **No SDK.** A hand-written client in `ui/src/lib/telemetry/` (about 2 kB) records four things: unhandled errors, `handleError` calls, failed fetches and the push toggle failure. It sends a private versioned envelope, not OTLP. The OTLP encoding lives on the server so a browser cannot forge resource attributes.
- **Ingest in fleet-ui.** `POST /telemetry` on the UI origin. No CORS and no CSP change. The route is outside the session group and takes no session: a signed-out device still reports login errors. The server forwards OTLP/HTTP JSON to `FLEET_OTLP_ENDPOINT` (`/v1/logs`, `/v1/traces`), which is an Alloy `otelcol.receiver.otlp`. The Faro format is not implemented.
- **Transport.** The client batches for 3 s, holds at most 50 events in memory and flushes on `pagehide` and `visibilitychange` with `sendBeacon`, falling back to `fetch` with `keepalive`. The body is `text/plain` JSON, which the CSRF check in `handle.ts` already admits as a form type, so no CSRF exemption is added. The route requires `Sec-Fetch-Site: same-origin` or an `Origin` equal to the public origin and drops the batch otherwise.
- **Always 204.** The route answers 204 when the flag is off, the body is bad, oversize or rate-limited, and when forwarding fails. A client never retries a rejected batch. The route reads at most `MAX_BODY_BYTES + 1` bytes, validates once through `parseBatch` and caps events per batch.
- **Limits.** Named constants in `ui/src/lib/telemetry/limits.ts`: body 32 KiB, 20 events per batch, 200 characters per message, 120 per route, 8 attributes. Token buckets per client address (burst 60, 60 per minute) and one global bucket (50 events per second). The client holds its own bucket (burst 30, 30 per minute) and reports the same error or failed fetch at most 5 times per session.
- **Attribute allowlist.** The server builds every OTLP attribute from a fixed list: `http.request.method`, `http.route`, `http.response.status_code`, `error.type`, `exception.message`, `browser.session.id`, `ui.page`. Anything else in the envelope is dropped. The one resource attribute is `service.name=fleet-ui-browser`, set by the server.
- **Scrubbing.** The client reports the route pattern (`/jobs/[id]`), never the URL, and never reads a request or response body, header or cookie. `scrub.ts` runs on the client and again on the server: it strips query strings and fragments, redacts `Bearer` values, JWT shapes, `session=` and `token=` pairs and runs of 20 or more hex or base64 characters, then truncates. Redaction runs before truncation. The session id in telemetry is a random per-tab UUID, never the session cookie and never a user id. No stack traces are sent. An error is the class name plus its message scrubbed and cut to 200 characters.
- **Trace join.** `tracedFetch` mints a 128-bit trace id and a 64-bit span id with `crypto.getRandomValues` and sets `traceparent` on same-origin requests. `handle` accepts a `traceparent` only when it matches `^00-[0-9a-f]{32}-[0-9a-f]{16}-0[01]$` with non-zero ids, drops `tracestate`, and keeps the header in an `AsyncLocalStorage`. A gRPC interceptor added in `fleetTransport` copies it into the call metadata. The proxy already forwards the header. The failed-fetch event carries the same ids, so Tempo shows the browser span, and the fleet-server request carries the same trace id.
- **Sampling.** Errors and failed fetches are exported in full, under the limits. Successful requests send `traceparent` but export no span: sampling of successes is unbuilt.
- **Failure.** Telemetry never breaks the app. Every client entry point catches, the queue is memory only, and a 4xx or three consecutive failures disable the client for the session. The telemetry request does not go through `tracedFetch`. Server-side, the forwarder has a 2 s timeout, a queue of 200 batches that drops the oldest, and a circuit breaker open for 30 s after a failure. A missing `FLEET_OTLP_ENDPOINT` turns the flag off. `serverConfig()` never fails server start for a telemetry setting.
- **Flag.** `FLEET_TELEMETRY_ENABLED=1` and `FLEET_OTLP_ENDPOINT` enable it. The server marks the page with `<meta name="fleet-telemetry" content="1">` and `hooks.client.ts` starts the client only then.

## Rejected

- **OTel browser SDK.** The packages are 0.x experimental, one is deprecated and one removed, and the bundle size is unverified. Revisit at 1.0: the envelope confines the swap to `client.ts` and `otlp.ts`.
- **Faro.** It adds OTel for traces, needs a `faro.receiver` and fixes the payload shape. `url` and `transports` conflict in its config.
- **Browser straight to Alloy.** Needs CORS, a CSP `connect-src`, and a public receiver with no per-client limit or allowlist, and `sendBeacon` credentials conflict with a wildcard origin.
- **Encoding OTLP in the browser.** It lets a client set resource attributes and trace identity for others.
- **A CSRF exemption for `/telemetry`.** `text/plain` already passes, and the route changes no state.
- **`handleFetch` for propagation.** It only wraps `event.fetch`, not Connect gRPC.

## Consequences

- The `traceparent` check lives in `handle.ts` and the interceptor in `grpc.ts`. Another lane edits `fleet-server` service wiring; this ADR touches no Rust.
- Until fleet-server reads `traceparent` and exports spans, Tempo shows the browser span with no child. Inferred, not part of the design: a Rust follow-up that reads the gRPC metadata and exports spans completes the join.
- fleet-ui needs an egress rule to Alloy and two env vars (`FLEET_TELEMETRY_ENABLED`, `FLEET_OTLP_ENDPOINT`). The homelab repo owns the receiver, the Loki and Tempo routes and the network policy (ADR-0108). `infra/` is unchanged and the flag defaults off.
- The flag is off, so nothing runs in the dev instance until the operator sets it.
- Unverified: a live Alloy, Loki and Tempo run, the OTLP JSON wrapper names beyond the spec text, and the sendBeacon `text/plain` behaviour on iOS Safari.
