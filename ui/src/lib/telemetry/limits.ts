/** Largest request body the ingest route reads, in bytes. */
export const MAX_BODY_BYTES = 32_768;

/** Most events one batch may carry. */
export const MAX_EVENTS_PER_BATCH = 20;

/** Longest error message kept, in characters. */
export const MAX_MSG = 200;

/** Longest error name kept, in characters. */
export const MAX_NAME = 60;

/** Longest route kept, in characters. */
export const MAX_ROUTE = 120;

/** Longest fetch duration kept, in milliseconds. */
export const MAX_DURATION_MS = 3_600_000;

/** Most events the browser holds before it drops the oldest. */
export const CLIENT_QUEUE_MAX = 50;

/** How long the browser waits to fill a batch, in milliseconds. */
export const CLIENT_BATCH_MS = 3000;

/** Events the browser may send in a burst. */
export const CLIENT_RATE_BURST = 30;

/** Events the browser may send per minute. */
export const CLIENT_RATE_PER_MIN = 30;

/** Times the browser reports the same error name and route in one session. */
export const CLIENT_DEDUPE_MAX = 5;

/** Consecutive failed sends after which the browser stops reporting. */
export const CLIENT_MAX_FAILURES = 3;

/** Events one client address may send in a burst. */
export const SERVER_IP_BURST = 60;

/** Events one client address may send per minute. */
export const SERVER_IP_PER_MIN = 60;

/** Events the server accepts per second across all clients. */
export const SERVER_GLOBAL_PER_SEC = 50;

/** Most client addresses the limiter tracks before it evicts the oldest. */
export const SERVER_LIMITER_KEYS = 10_000;

/** Batches the forwarder holds before it drops the oldest. */
export const FORWARD_QUEUE_MAX = 200;

/** Longest a forward to the OTLP endpoint may take, in milliseconds. */
export const FORWARD_TIMEOUT_MS = 2000;

/** How long the forwarder drops batches after a failure, in milliseconds. */
export const FORWARD_BREAKER_MS = 30_000;

/** Largest gap between an event time and the server clock the server trusts, in milliseconds. */
export const MAX_CLOCK_SKEW_MS = 86_400_000;
