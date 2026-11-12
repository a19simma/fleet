import { describe, expect, it } from 'vitest';
import { isPlainText } from './text.js';

describe('isPlainText', () => {
	it.each([
		['plain', true],
		['', true],
		['ünïcødé ✓', true],
		['~', true],
		[' ', true],
		['a\u001fb', false],
		['a\u0000b', false],
		['a\rb', false],
		['a\nb', false],
		['a\u007fb', false],
		['a\u0085b', false],
		['a\u009fb', false],
		['a\u2028b', false],
		['a\u2029b', false]
	])('%j -> %s', (s, want) => {
		expect(isPlainText(s)).toBe(want);
	});
});
