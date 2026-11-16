import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

const css = readFileSync(new URL('./tokens.css', import.meta.url), 'utf8');

function lightBlock(source: string): string {
	const start = source.indexOf('@media (prefers-color-scheme: light)');
	expect(start).toBeGreaterThanOrEqual(0);
	return source.slice(start);
}

function token(block: string, name: string): string {
	const match = new RegExp(`${name}:\\s*#([0-9a-fA-F]{6});`).exec(block);
	expect(match, name).not.toBeNull();
	return match?.[1] ?? '';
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

describe('light tokens', () => {
	const block = lightBlock(css);
	const line = token(block, '--color-line');

	for (const surface of ['--color-surface', '--color-sunken', '--color-hover']) {
		it(`border reaches 3:1 on ${surface}`, () => {
			expect(contrast(line, token(block, surface))).toBeGreaterThanOrEqual(3);
		});
	}
});
