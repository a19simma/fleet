import { describe, expect, it } from 'vitest';
import { csp } from '../../csp.js';

describe('csp config', () => {
	it('uses nonce mode', () => {
		expect(csp.mode).toBe('nonce');
	});

	it('has exactly the designed directives', () => {
		expect(csp.directives).toEqual({
			'default-src': ['self'],
			'script-src': ['self'],
			'style-src': ['self'],
			'img-src': ['self'],
			'object-src': ['none'],
			'base-uri': ['none'],
			'form-action': ['self'],
			'frame-ancestors': ['none']
		});
	});

	it('never allows unsafe-inline or unsafe-eval', () => {
		const sources = Object.values(csp.directives).flat().map(String);
		expect(sources).not.toContain('unsafe-inline');
		expect(sources).not.toContain('unsafe-eval');
		expect(JSON.stringify(csp)).not.toMatch(/unsafe-(inline|eval)/);
	});
});
