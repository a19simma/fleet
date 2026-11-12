import { describe, expect, it } from 'vitest';
import { isHttpsUrl, localHref } from './safe-href.js';

describe('localHref', () => {
	it('keeps local paths and drops everything else', () => {
		const table: [string, string | undefined][] = [
			['/jobs', '/jobs'],
			['/jobs?a=1#x', '/jobs?a=1#x'],
			['//evil.test', undefined],
			['/\\evil.test', undefined],
			['https://evil.test', undefined],
			['javascript:alert(1)', undefined],
			['jobs', undefined],
			['', undefined],
			['/a\r\nb', undefined],
			['/a\u0000', undefined],
			['/a b', undefined]
		];
		for (const [href, want] of table) expect(localHref(href), JSON.stringify(href)).toBe(want);
	});
});

describe('isHttpsUrl', () => {
	it('accepts only https', () => {
		expect(isHttpsUrl('https://git.test/pr/1')).toBe(true);
		expect(isHttpsUrl('http://git.test/pr/1')).toBe(false);
		expect(isHttpsUrl('javascript:alert(1)')).toBe(false);
		expect(isHttpsUrl('HTTPS://git.test/')).toBe(true);
		expect(isHttpsUrl('not a url')).toBe(false);
	});
});
