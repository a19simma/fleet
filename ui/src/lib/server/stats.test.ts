import { describe, expect, it } from 'vitest';
import { seconds, stats, usd } from './stats.js';

describe('stats', () => {
	it('keeps present values in order and drops missing ones', () => {
		expect(
			stats([
				['A', '1'],
				['B', undefined],
				['C', '']
			])
		).toEqual([
			{ label: 'A', value: '1' },
			{ label: 'C', value: '' }
		]);
	});

	it('formats seconds and dollars', () => {
		expect(seconds(9_400)).toBe('9s');
		expect(seconds(9_500n)).toBe('10s');
		expect(usd(1.005)).toBe('$1.00');
		expect(usd(2)).toBe('$2.00');
	});
});
