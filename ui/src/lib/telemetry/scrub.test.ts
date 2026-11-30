import { describe, expect, it } from 'vitest';
import { errorName, routePattern, scrubText } from './scrub.js';

const JWT = 'eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhZGEifQ.c2lnbmF0dXJl';

describe('scrubText', () => {
	it.each([
		['bearer', 'failed with Bearer abc.def-123 now', 'abc.def-123'],
		['jwt', `bad ${JWT} here`, JWT],
		['session pair', 'x session=deadbeef&y=1', 'deadbeef'],
		['csrf pair', 'x-csrf-token: s3cr3t-value', 's3cr3t-value'],
		['long hex', 'id 0123456789abcdef0123456789abcdef', '0123456789abcdef0123456789abcdef'],
		['email', 'sent to ada@example.com', 'ada@example.com'],
		['url query', 'GET https://fleet.example/jobs/x?next=/private#frag failed', 'next=/private'],
		['crlf', 'a\r\nSet-Cookie: s=1', '\r\n']
	])('removes %s', (_name, input, leaked) => {
		expect(scrubText(input, 200)).not.toContain(leaked);
	});

	it('redacts a secret that straddles the cap before truncating', () => {
		const secret = 'Bearer ' + 'a'.repeat(30);
		const out = scrubText('x'.repeat(190) + secret, 200);
		expect(out).not.toMatch(/a{5}/);
	});

	it('leaves no lone surrogate, including one cut at the cap', () => {
		expect(scrubText('a\ud800b', 50)).toBe('a\ufffdb');
		expect(scrubText('ab😀', 3).isWellFormed()).toBe(true);
	});

	it('keeps an ordinary message', () => {
		expect(scrubText('Failed to fetch', 200)).toBe('Failed to fetch');
	});
});

describe('routePattern', () => {
	it.each([
		['/jobs/9f8e7d6c-1234', '/jobs/:id'],
		['/decisions/push?x=1#y', '/decisions/push'],
		['/a//b/%2e%2e/12', '/a/b/:id/:id'],
		['/', '/']
	])('maps %s to %s', (path, expected) => {
		expect(routePattern(path)).toBe(expected);
	});
});

describe('errorName', () => {
	it('keeps word characters and falls back to Error', () => {
		expect(errorName('TypeError')).toBe('TypeError');
		expect(errorName('<script>')).toBe('script');
		expect(errorName('\n ')).toBe('Error');
	});
});
