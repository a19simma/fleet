import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import { readHostileRanges, renderModule } from '../../scripts/hostile-source.js';
import { isPlainText } from './text.js';

const ranges = readHostileRanges();
const isCc = (cp: number) => cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f);
const isJoiner = (cp: number) => cp >= 0x200c && cp <= 0x200f;
const inRanges = (cp: number) => ranges.some(([lo, hi]) => cp >= lo && cp <= hi);
const rejected = (cp: number) => (isCc(cp) || inRanges(cp)) && !isJoiner(cp);

describe('hostile-ranges.ts', () => {
	it('matches the Rust source byte for byte', () => {
		const path = fileURLToPath(new URL('./hostile-ranges.ts', import.meta.url));
		expect(readFileSync(path, 'utf8')).toBe(renderModule(ranges));
	});

	it('reads a non-empty sorted set holding the tag block', () => {
		expect(ranges.length).toBeGreaterThan(0);
		expect(ranges).toContainEqual([0xe0000, 0xe007f]);
		for (let i = 1; i < ranges.length; i++) expect(ranges[i]?.[0]).toBeGreaterThan(ranges[i - 1]?.[1] ?? Infinity);
	});
});

describe('isPlainText', () => {
	it('rejects every member of the ADR-0063 set except the joiners', () => {
		let members = 0;
		for (let cp = 0; cp <= 0x9f; cp++) if (isCc(cp)) expect(isPlainText(`a${String.fromCodePoint(cp)}b`), cp.toString(16)).toBe(false);
		for (const [lo, hi] of ranges) {
			for (let cp = lo; cp <= hi; cp++) {
				members++;
				expect(isPlainText(`a${String.fromCodePoint(cp)}b`), cp.toString(16)).toBe(isJoiner(cp));
			}
		}
		expect(members).toBeGreaterThan(0);
	});

	it('accepts every scalar outside the set', () => {
		const wrong: string[] = [];
		for (let cp = 0; cp <= 0x10ffff; cp++) {
			if (cp >= 0xd800 && cp <= 0xdfff) continue;
			if (isPlainText(String.fromCodePoint(cp)) === rejected(cp)) wrong.push(cp.toString(16));
		}
		expect(wrong).toEqual([]);
	});

	it.each([
		['plain', true],
		['', true],
		['ünïcødé ✓', true],
		['\u{1f469}\u{200d}\u{1f4bb}', true],
		['a\u{200c}b', true],
		['a\u{200f}b', true],
		['\u{2800}', true],
		['\u{fe0f}', true],
		['a\tb', false],
		['a\rb', false],
		['a\nb', false],
		['a\u0085b', false],
		['a\u{ad}b', false],
		['a\u{200b}b', false],
		['a\u{202e}b', false],
		['a\u{2028}b', false],
		['a\u{feff}b', false],
		['a\u{e0041}b', false]
	])('%j -> %s', (s, want) => {
		expect(isPlainText(s)).toBe(want);
	});
});
