# Report: ui telemetry

Status: research done, architect consulted next, nothing built yet.

## Research findings

Sources read 2026-11-30. Several doc hosts (svelte.dev, opentelemetry.io, posthog.com, grafana.com) refused fetches; claims come from GitHub source and are marked where unverified.

### OpenTelemetry JS in the browser (maintainer, source code)
- `@opentelemetry/sdk-trace-web` is removed in favour of `@opentelemetry/sdk-trace` ([README](https://github.com/open-telemetry/opentelemetry-js/blob/main/packages/opentelemetry-sdk-trace-web/README.md)). `instrumentation-fetch` is deprecated ([README](https://github.com/open-telemetry/opentelemetry-js/blob/main/experimental/packages/opentelemetry-instrumentation-fetch/README.md)).
- The replacements, `@opentelemetry/browser-sdk` 0.9.1 and `browser-instrumentation` 0.12.1, are 0.x: "This is an experimental package under active development" ([README](https://github.com/open-telemetry/opentelemetry-browser/blob/main/packages/sdk/README.md)). The logs exporter is 0.301.x, experimental.
- Same-origin fetches get `traceparent` with no allowlist ([migration guide](https://github.com/open-telemetry/opentelemetry-browser/blob/main/docs/migration-guide.md)).
- The SDK's browser id generator uses `Math.random()` ([source](https://github.com/open-telemetry/opentelemetry-js/blob/main/packages/sdk-trace/src/platform/browser/RandomIdGenerator.ts)).
- W3C: a server that continues a trace keeps `trace-id` and mints a new `parent-id`; all-zero ids are forbidden ([spec](https://www.w3.org/TR/trace-context/)).
- Unverified: real bundle size of the 3.x packages.

### Grafana Faro 2.15.0 (source code, official docs)
- Ships exceptions, logs, measurements, events, traces in one JSON POST ([const.ts](https://raw.githubusercontent.com/grafana/faro-web-sdk/main/packages/core/src/transports/const.ts)). Traces ride inside it as OTLP JSON ([faroTraceExporter.ts](https://raw.githubusercontent.com/grafana/faro-web-sdk/main/packages/web-tracing/src/faroTraceExporter.ts)).
- Backend: Alloy `faro.receiver` on `/collect`, logs to Loki, traces to otelcol, 5 MiB default cap, optional `api_key` ([docs](https://github.com/grafana/alloy/blob/main/docs/sources/reference/components/faro/faro.receiver.md)).
- Works without Grafana Cloud. `url` and `transports` are mutually exclusive in config ([makeCoreConfig.ts](https://raw.githubusercontent.com/grafana/faro-web-sdk/main/packages/web-sdk/src/config/makeCoreConfig.ts)).
- Bundle: blog-grade 22 to 69 kB gzip, unverified.

### PostHog posthog-js 1.456.2 (source code)
- 3 s timed batching, sendBeacon on unload, halve the body on beacon rejection ([request-queue.ts](https://raw.githubusercontent.com/PostHog/posthog-js/main/packages/browser/src/request-queue.ts), [request.ts](https://raw.githubusercontent.com/PostHog/posthog-js/main/packages/browser/src/request.ts)).
- Retry with jittered backoff on status 0 and 5xx, 4xx dropped, memory-only queue ([retry-queue.ts](https://raw.githubusercontent.com/PostHog/posthog-js/main/packages/browser/src/retry-queue.ts)).
- Client token bucket and a per-exception-type limiter ([rate-limiter.ts](https://raw.githubusercontent.com/PostHog/posthog-js/main/packages/browser/src/rate-limiter.ts)). Session id rotates on 30 min idle ([sessionid.ts](https://raw.githubusercontent.com/PostHog/posthog-js/main/packages/browser/src/sessionid.ts)).
- Borrow: batching, unload flush, retry policy, bucket, denylist plus `before_send`. Skip: autocapture, replay, flags, persisted queue.

### OTLP/HTTP ingest for browsers (official docs, source code)
- JSON uses lowerCamelCase, hex `traceId` (32) and `spanId` (16), integer enums, paths `/v1/traces` and `/v1/logs` ([OTLP spec](https://opentelemetry.io/docs/specs/otlp/)).
- sendBeacon queues at most 64 KiB, sets no headers, sends credentials ([MDN](https://raw.githubusercontent.com/mdn/content/main/files/en-us/web/api/navigator/sendbeacon/index.md), [otel-js#3062](https://github.com/open-telemetry/opentelemetry-js/issues/3062)).
- Collector and Alloy receivers need CORS config and have no per-client rate limiter (none found). Same-origin route needs neither.
- Unverified: int64 as JSON string wrapper names, fetch keepalive quota.

### SvelteKit 3.2.0 hooks (official docs, source code)
- `handleError({ kind, error, event })` on server and client; exporting your own drops the default `console.error` ([write_client_manifest.js](https://raw.githubusercontent.com/sveltejs/kit/@sveltejs/kit@3.2.0/packages/kit/src/core/sync/write_client_manifest.js)).
- `handleFetch` only wraps `event.fetch`, so it never sees Connect gRPC calls.
- Boot import failures skip `handleError`; add `window` `error` and `unhandledrejection` listeners in the client `init` hook ([#17893](https://github.com/sveltejs/kit/issues/17893)).
- No `hooks.client.ts` exists in `ui/` yet.

### Local facts
- fleet-server exports no traces today (`tracing_subscriber::fmt` only, `crates/fleet-server/src/main.rs:785`). The UI can join its own span to the browser trace; fleet-server joining needs a Rust follow-up outside this lane.
- The homelab repo is not present in this box, so the cluster side is unread.

Read more: official docs: [OTLP specification](https://opentelemetry.io/docs/specs/otlp/)


## Result

ADR: `docs/adr/0136-browser-telemetry.md` (Proposed). Decisions logged in `docs/decisions.md` with `By: agent`.

### Built (flag `FLEET_TELEMETRY_ENABLED`, default off)

- Browser client (`ui/src/lib/telemetry/`, `ui/src/hooks.client.ts`): captures unhandled errors, `handleError` for unknown errors, and failed fetches (method, route pattern, status, no bodies). Batches, flushes on pagehide, token bucket, dedupe, self-disables on 4xx or repeated failure. `pushClient` uses `tracedFetch`, so the push-toggle 409 is recorded.
- Ingest `POST /telemetry` (`ui/src/lib/server/telemetry/`): same-origin check, capped body, one validator (`parseBatch`), per-address and global limits, scrub, OTLP/JSON encode, forward. Always 204.
- Forwarder: bounded queue, 2 s timeout, no retry, no redirects, 30 s breaker on network error, timeout or 5xx. A 4xx drops one job.
- Trace join: browser mints `traceparent`, `handle` validates it and carries it by `AsyncLocalStorage`, a gRPC interceptor sends it to fleet-server.
- Review fixes applied: lone surrogates removed, breaker no longer trips on 4xx, per-address token charged before the body is parsed, `getClientAddress` failure answers 204, endpoint path prefix kept, http(s) endpoints only, `handleError` ignores 404 and `error()` kinds, aborted fetches skipped, fetch events deduped, server per-address burst raised to 60 to exceed the client burst.

### Verified

vitest, svelte-check, eslint, prettier, `infra/test-check-poll-loops.sh`, `infra/test-check-doc-links.sh`. The private scan shows one pre-existing hit, `crates/fleet-proto/tests/it/envelope_convert.rs:9`, unrelated to this change.

### Unverified

- No run against a live Alloy, Loki or Tempo.
- `sendBeacon` with `text/plain` on iOS Safari.
- Bundle size effect.
- `mise run ui:css:check` (needs a build; no new classes added).
- Cargo checks not run (no Rust changed).

### Known gaps from review, not fixed

- The same-origin check is a header filter, not authentication. A non-browser client can forge it. Limits bound the cost.
- Route cardinality: `routePattern` keeps any short lowercase segment. An allowlist of real routes would close it.
- Scrubber is heuristic: URL userinfo, IP literals and file paths are not redacted.
- Client trace and span ids are not authoritative.
- `Sec-Fetch-Site: same-site` and `Origin: null` refusals lack explicit tests.

### Homelab changes needed (not done here)

1. Alloy `otelcol.receiver.otlp` with an HTTP listener, reachable from fleet-ui.
2. Route logs to Loki and traces to Tempo.
3. Network policy: fleet-ui egress to Alloy.
4. fleet-ui env: `FLEET_TELEMETRY_ENABLED=1`, `FLEET_OTLP_ENDPOINT=<alloy base URL>` (in `infra/deployment-ui.yaml` and `networkpolicy.yaml`; `infra/` is unchanged here).
5. Optional: auth on the forward leg.
6. Confirm one trusted proxy sets `X-Forwarded-For` (`XFF_DEPTH=1`), or the per-address limit collapses or can be spoofed.

### Follow-ups

- fleet-server reads `traceparent` and exports spans (Rust, other lane); until then the join ends at fleet-ui.
- fleet-ui server span, success sampling, stacks, `CONTEXT.md` glossary entry.
- ADR cross-notes: "Distinct from" on 0029, 0030, 0055; "Amended by 0136" on 0134.
