import { describe, expect, it } from 'vitest';
import { SERVER_LIMITER_KEYS } from '#lib/telemetry/limits.js';
import { KeyedLimiter } from './limiter.js';

describe('KeyedLimiter', () => {
	it('spends the burst, refuses past it and refills with time', () => {
		let t = 0;
		const limiter = new KeyedLimiter(10, 60, () => t);
		expect(limiter.take('a', 10)).toBe(true);
		expect(limiter.take('a', 1)).toBe(false);
		expect(limiter.take('b', 1)).toBe(true);
		t += 5000;
		expect(limiter.take('a', 5)).toBe(true);
		expect(limiter.take('a', 1)).toBe(false);
	});

	it('refuses a batch costlier than the whole burst and spends nothing', () => {
		const limiter = new KeyedLimiter(5, 60, () => 0);
		expect(limiter.take('a', 6)).toBe(false);
		expect(limiter.take('a', 5)).toBe(true);
	});

	it('evicts the oldest key past the cap', () => {
		const limiter = new KeyedLimiter(1, 0, () => 0);
		limiter.take('first', 1);
		for (let i = 0; i < SERVER_LIMITER_KEYS; i += 1) limiter.take(`k${i}`, 1);
		expect(limiter.take('first', 1)).toBe(true);
	});
});
