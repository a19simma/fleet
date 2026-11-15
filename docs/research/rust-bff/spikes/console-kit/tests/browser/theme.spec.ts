/**
 * Colour tokens resolve per `prefers-color-scheme`. With emulation disabled
 * (`colorScheme: null`) and no preference set, Chromium reports light, so the dark
 * palette applies only to an explicit dark preference.
 *
 * @module
 */
import { expect, test, type Page } from '@playwright/test';
import { normaliseColour, tokenPalettes } from './helpers.js';

const KEYS = ['--color-surface', '--color-fg', '--color-success', '--color-error'] as const;

async function computed(page: Page, scheme: 'dark' | 'light' | null): Promise<Record<string, string>> {
	await page.emulateMedia({ colorScheme: scheme });
	await page.goto('/StatusBadge.html');
	await expect(page.locator('#root[data-mounted="true"]')).toBeAttached();
	return page
		.evaluate((keys) => {
			const s = getComputedStyle(document.documentElement);
			return Object.fromEntries(keys.map((k) => [k, s.getPropertyValue(k).trim()]));
		}, KEYS)
		.then((r) => Object.fromEntries(Object.entries(r).map(([k, v]) => [k, normaliseColour(v)])));
}

function expected(palette: Map<string, string>): Record<string, string> {
	return Object.fromEntries(KEYS.map((k) => [k, palette.get(k) ?? 'missing']));
}

test('dark scheme uses the default palette', async ({ page }) => {
	expect(await computed(page, 'dark')).toEqual(expected(tokenPalettes().dark));
});

test('no preference matches the light query in Chromium, so it gets the light palette', async ({ page }) => {
	await page.emulateMedia({ colorScheme: null });
	await page.goto('/StatusBadge.html');
	expect(await page.evaluate(() => matchMedia('(prefers-color-scheme: light)').matches)).toBe(true);
	expect(await computed(page, null)).toEqual(expected(tokenPalettes().light));
});

test('light scheme uses the light palette and differs from dark', async ({ page }) => {
	const { dark, light } = tokenPalettes();
	const got = await computed(page, 'light');
	expect(got).toEqual(expected(light));
	for (const k of KEYS) expect(got[k], k).not.toEqual(dark.get(k));
});
