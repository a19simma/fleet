import {
	CLIENT_BATCH_MS,
	CLIENT_DEDUPE_MAX,
	CLIENT_MAX_FAILURES,
	CLIENT_QUEUE_MAX,
	CLIENT_RATE_BURST,
	CLIENT_RATE_PER_MIN,
	MAX_EVENTS_PER_BATCH,
	MAX_MSG
} from './limits.js';
import { errorName, routePattern, scrubText } from './scrub.js';
import type { Batch, TelemetryEvent } from './schema.js';

/** How a batch leaves the page. */
export interface Transport {
	beacon(body: string): boolean;
	post(body: string): Promise<number>;
}

/** Dependencies of {@link createTelemetry}, injected so tests use fakes. */
export interface TelemetryDeps {
	readonly transport: Transport;
	readonly now: () => number;
	readonly sessionId: string;
	readonly setTimer: (fn: () => void, ms: number) => unknown;
	readonly clearTimer: (handle: unknown) => void;
}

/** The browser-side collector. Every method swallows its own failures. */
export interface Telemetry {
	record(event: TelemetryEvent): void;
	reportError(error: unknown, path: string): void;
	flush(unloading: boolean): void;
	readonly disabled: boolean;
}

/**
 * Builds the collector.
 *
 * Events wait in memory, at most {@link CLIENT_QUEUE_MAX}, oldest dropped, and
 * go out after {@link CLIENT_BATCH_MS} or when a batch fills. A token bucket
 * and a per-name, per-route count cap the volume. A 4xx answer, or
 * {@link CLIENT_MAX_FAILURES} failed sends in a row, switches it off for the
 * page's life. A batch is sent once and never retried.
 */
export function createTelemetry(deps: TelemetryDeps): Telemetry {
	const queue: TelemetryEvent[] = [];
	const seen = new Map<string, number>();
	let tokens = CLIENT_RATE_BURST;
	let refilledAt = deps.now();
	let failures = 0;
	let off = false;
	let timer: unknown;

	const take = (): boolean => {
		const t = deps.now();
		tokens = Math.min(CLIENT_RATE_BURST, tokens + ((t - refilledAt) / 60_000) * CLIENT_RATE_PER_MIN);
		refilledAt = t;
		if (tokens < 1) return false;
		tokens -= 1;
		return true;
	};

	const fail = (): void => {
		failures += 1;
		if (failures >= CLIENT_MAX_FAILURES) off = true;
	};

	const send = (batch: Batch, unloading: boolean): void => {
		const body = JSON.stringify(batch);
		try {
			if (unloading && deps.transport.beacon(body)) return;
			void deps.transport
				.post(body)
				.then((status) => {
					if (status >= 400 && status < 500) off = true;
					else if (status >= 500) fail();
					else failures = 0;
				})
				.catch(fail);
		} catch {
			fail();
		}
	};

	const flush = (unloading: boolean): void => {
		try {
			if (timer !== undefined) deps.clearTimer(timer);
			timer = undefined;
			if (off) queue.length = 0;
			while (queue.length > 0) {
				send({ v: 1, sid: deps.sessionId, events: queue.splice(0, MAX_EVENTS_PER_BATCH) }, unloading);
			}
		} catch {
			queue.length = 0;
		}
	};

	const record = (event: TelemetryEvent): void => {
		try {
			if (off) return;
			const key = event.k === 'error' ? `e ${event.name} ${event.route}` : `f ${event.method} ${event.route} ${event.status}`;
			const count = seen.get(key) ?? 0;
			if (count >= CLIENT_DEDUPE_MAX || (count === 0 && seen.size >= CLIENT_QUEUE_MAX * 4)) return;
			if (!take()) return;
			seen.set(key, count + 1);
			queue.push(event);
			while (queue.length > CLIENT_QUEUE_MAX) queue.shift();
			if (queue.length >= MAX_EVENTS_PER_BATCH) flush(false);
			else timer ??= deps.setTimer(() => flush(false), CLIENT_BATCH_MS);
		} catch {
			queue.length = 0;
		}
	};

	const reportError = (error: unknown, path: string): void => {
		try {
			const name = error instanceof Error ? error.name : typeof error;
			const message = error instanceof Error ? error.message : typeof error === 'string' ? error : '';
			record({ k: 'error', t: deps.now(), name: errorName(name), msg: scrubText(message, MAX_MSG), route: routePattern(path) });
		} catch {
			queue.length = 0;
		}
	};

	return {
		record,
		reportError,
		flush,
		get disabled() {
			return off;
		}
	};
}

let active: Telemetry | undefined;

/** Installs the collector `tracedFetch` and the hooks report to. */
export function useTelemetry(telemetry: Telemetry | undefined): void {
	active = telemetry;
}

/** The installed collector, if telemetry is on for this page. */
export function activeTelemetry(): Telemetry | undefined {
	return active;
}
