import { FORWARD_BREAKER_MS, FORWARD_QUEUE_MAX, FORWARD_TIMEOUT_MS } from '#lib/telemetry/limits.js';
import type { OtlpBody, OtlpRequests } from './otlp.js';

/** Sends OTLP/JSON requests to the collector; never throws and never waits on the caller. */
export interface Forwarder {
	submit(requests: OtlpRequests): void;
}

/** Dependencies of {@link createForwarder}, injected so tests use fakes. */
export interface ForwarderDeps {
	readonly endpoint: URL;
	readonly fetch: typeof fetch;
	readonly now: () => number;
}

interface Job {
	readonly path: string;
	readonly body: OtlpBody;
}

/**
 * Builds a forwarder that posts to `/v1/logs` and `/v1/traces` under the endpoint.
 *
 * Jobs wait in a queue of {@link FORWARD_QUEUE_MAX} that drops the oldest.
 * Each post has a {@link FORWARD_TIMEOUT_MS} timeout and is never retried. A
 * network failure, timeout or 5xx answer drops the queue and opens a breaker for
 * {@link FORWARD_BREAKER_MS}, during which `submit` drops its input. A 4xx answer drops only that job.
 */
export function createForwarder(deps: ForwarderDeps): Forwarder {
	const queue: Job[] = [];
	let draining = false;
	let openUntil = 0;
	const base = new URL(deps.endpoint.href.replace(/\/?$/, '/'));

	const post = async (job: Job): Promise<'ok' | 'drop' | 'trip'> => {
		try {
			const res = await deps.fetch(new URL(job.path.slice(1), base), {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify(job.body),
				redirect: 'manual',
				signal: AbortSignal.timeout(FORWARD_TIMEOUT_MS)
			});
			await res.body?.cancel().catch(() => undefined);
			if (res.ok) return 'ok';
			return res.status >= 500 ? 'trip' : 'drop';
		} catch {
			return 'trip';
		}
	};

	const drain = async (): Promise<void> => {
		draining = true;
		try {
			for (let job = queue.shift(); job !== undefined; job = queue.shift()) {
				if ((await post(job)) === 'trip') {
					queue.length = 0;
					openUntil = deps.now() + FORWARD_BREAKER_MS;
				}
			}
		} finally {
			draining = false;
		}
	};

	return {
		submit(requests) {
			if (deps.now() < openUntil) return;
			if (requests.logs !== undefined) queue.push({ path: '/v1/logs', body: requests.logs });
			if (requests.traces !== undefined) queue.push({ path: '/v1/traces', body: requests.traces });
			while (queue.length > FORWARD_QUEUE_MAX) queue.shift();
			if (!draining) void drain();
		}
	};
}
