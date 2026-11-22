import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

const css = readFileSync(new URL('../app.css', import.meta.url), 'utf8');

function tokens(block: string): Map<string, string> {
	const out = new Map<string, string>();
	for (const m of block.matchAll(/--color-([a-z-]+):\s*(#[0-9a-f]{6})/g)) out.set(m[1] ?? '', m[2] ?? '');
	return out;
}

const dark = tokens(css.slice(0, css.indexOf('@media (prefers-color-scheme: light)')));
const light = new Map([...dark, ...tokens(css.slice(css.indexOf('@media (prefers-color-scheme: light)'), css.indexOf('@layer base')))]);

function luminance(hex: string): number {
	const [r = 0, g = 0, b = 0] = [1, 3, 5].map((i) => {
		const c = parseInt(hex.slice(i, i + 2), 16) / 255;
		return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
	});
	return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function ratio(a: string, b: string): number {
	const [hi = 0, lo = 0] = [luminance(a), luminance(b)].sort((x, y) => y - x);
	return (hi + 0.05) / (lo + 0.05);
}

const THEMES = [
	['dark', dark],
	['light', light]
] as const;

describe.each(THEMES)('%s theme contrast', (_name, t) => {
	const get = (k: string): string => t.get(k) ?? '#000000';

	it.each([['success'], ['info'], ['neutral']])('swipe overlay %s on its surface chip is at least 3:1 (large text)', (tone) => {
		expect(ratio(get(tone), get('surface'))).toBeGreaterThanOrEqual(3);
	});

	it.each([['success'], ['info'], ['muted']])('diff mark %s on the sunken fill is at least 4.5:1', (tone) => {
		expect(ratio(get(tone), get('sunken'))).toBeGreaterThanOrEqual(4.5);
	});
});
