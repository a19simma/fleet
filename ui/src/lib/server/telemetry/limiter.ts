import { SERVER_LIMITER_KEYS } from '#lib/telemetry/limits.js';

interface Bucket {
	tokens: number;
	at: number;
}

/**
 * A token bucket per key, with a cap on the keys it tracks.
 *
 * `take` spends `cost` tokens and answers whether they were there. The oldest
 * key is evicted past {@link SERVER_LIMITER_KEYS}, so a flood of addresses
 * cannot grow memory.
 */
export class KeyedLimiter {
	private readonly buckets = new Map<string, Bucket>();

	constructor(
		private readonly burst: number,
		private readonly perMinute: number,
		private readonly now: () => number
	) {}

	take(key: string, cost: number): boolean {
		const t = this.now();
		const found = this.buckets.get(key);
		const tokens = found === undefined ? this.burst : Math.min(this.burst, found.tokens + ((t - found.at) / 60_000) * this.perMinute);
		if (found !== undefined) this.buckets.delete(key);
		const ok = tokens >= cost;
		this.buckets.set(key, { tokens: ok ? tokens - cost : tokens, at: t });
		if (this.buckets.size > SERVER_LIMITER_KEYS) {
			const oldest = this.buckets.keys().next().value;
			if (oldest !== undefined) this.buckets.delete(oldest);
		}
		return ok;
	}
}
