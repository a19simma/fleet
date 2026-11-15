import { describe, expect, it } from 'vitest';
import { absolute, ago, duration, relative } from './time.js';

describe('time', () => {
	it('formats absolute times in UTC', () => {
		expect(absolute(0)).toBe('1970-01-01T00:00:00.000Z');
	});

	it('picks the unit at each boundary', () => {
		const table: [number, string][] = [
			[-5, '0s ago'],
			[0, '0s ago'],
			[59, '59s ago'],
			[60, '1m ago'],
			[3599, '59m ago'],
			[3600, '1h ago'],
			[86399, '23h ago'],
			[86400, '1d ago']
		];
		for (const [s, want] of table) expect(ago(s), String(s)).toBe(want);
	});

	it('measures relative to the given now', () => {
		expect(relative(1_000, 61_000)).toBe('1m ago');
	});

	it('formats durations', () => {
		const table: [number, string][] = [
			[0, '0s'],
			[59, '59s'],
			[60, '1m 00s'],
			[185, '3m 05s'],
			[3720, '1h 02m']
		];
		for (const [s, want] of table) expect(duration(s), String(s)).toBe(want);
	});
});
