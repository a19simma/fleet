/**
 * Token contrast: neutral control borders, the light line border, sidebar hover and the strong link shade.
 *
 * @module
 */
import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

const css = readFileSync(new URL('./tokens.css', import.meta.url), 'utf8');
const LIGHT = '@media (prefers-color-scheme: light)';

function blocks(source: string): { dark: string; light: string } {
	const start = source.indexOf(LIGHT);
	expect(start).toBeGreaterThanOrEqual(0);
	return { dark: source.slice(0, start), light: source.slice(start) };
}

function token(block: string, name: string): string {
	const match = new RegExp(`${name}:\\s*#([0-9a-fA-F]{6});`).exec(block);
	expect(match, name).not.toBeNull();
	return match?.[1]?.toLowerCase() ?? '';
}

function channel(value: number): number {
	const c = value / 255;
	return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

function luminance(hex: string): number {
	const part = (i: number): number => channel(parseInt(hex.slice(i, i + 2), 16));
	return 0.2126 * part(0) + 0.7152 * part(2) + 0.0722 * part(4);
}

function contrast(a: string, b: string): number {
	const la = luminance(a);
	const lb = luminance(b);
	return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
}

const themes = Object.entries(blocks(css));

describe('light line border', () => {
	const light = blocks(css).light;

	it('is #88919b', () => {
		expect(token(light, '--color-line')).toBe('88919b');
	});

	it.each([
		['white', 'ffffff'],
		['sunken', 'f6f8fa']
	])('reaches 3.00:1 on %s', (_name, bg) => {
		expect(contrast(token(light, '--color-line'), bg)).toBeGreaterThanOrEqual(3);
	});
});

describe.each(themes)('%s theme', (theme, block) => {
	for (const surface of ['--color-surface', '--color-sunken', '--color-hover']) {
		it(`neutral control border reaches 3:1 on ${surface}`, () => {
			expect(contrast(token(block, '--color-neutral'), token(block, surface))).toBeGreaterThanOrEqual(3);
		});
	}

	it('nav hover differs from surface, sunken and row hover', () => {
		const nav = token(block, '--color-nav-hover');
		for (const other of ['--color-surface', '--color-sunken', '--color-hover']) {
			expect(nav, other).not.toBe(token(block, other));
		}
	});

	it('nav hover sits a visible step away from the sunken sidebar', () => {
		const nav = token(block, '--color-nav-hover');
		const sunken = token(block, '--color-sunken');
		expect(contrast(nav, sunken)).toBeGreaterThanOrEqual(1.08);
		if (theme === 'light') expect(luminance(nav)).toBeLessThan(luminance(sunken));
		else expect(luminance(nav)).toBeGreaterThan(luminance(token(block, '--color-hover')));
	});

	it('text reaches 4.5:1 on nav hover', () => {
		expect(contrast(token(block, '--color-fg'), token(block, '--color-nav-hover'))).toBeGreaterThanOrEqual(4.5);
	});

	it('on-link text reaches 4.5:1 on the strong link shade', () => {
		expect(contrast(token(block, '--color-on-link'), token(block, '--color-link-strong'))).toBeGreaterThanOrEqual(4.5);
	});

	it('strong link shade is darker than the link', () => {
		expect(luminance(token(block, '--color-link-strong'))).toBeLessThan(luminance(token(block, '--color-link')));
	});
});
