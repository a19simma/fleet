/**
 * The press variant fills buttons on hover and on press: danger turns error red, and Sign out takes the nav hover fill.
 *
 * @module
 */
import { expect, test, type Locator, type Page } from '@playwright/test';

async function colour(page: Page, name: string): Promise<string> {
	const hex = (await page.evaluate((n) => getComputedStyle(document.documentElement).getPropertyValue(n), name)).trim();
	const m = /^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i.exec(hex);
	if (m === null) throw new Error(`${name} is not a six-digit hex colour`);
	return `rgb(${[m[1], m[2], m[3]].map((h) => parseInt(h ?? '', 16)).join(', ')})`;
}

const fill = (el: Locator) => el.evaluate((n) => getComputedStyle(n).backgroundColor);

async function open(page: Page, name: string): Promise<void> {
	await page.goto(`/${name}.html`);
	await expect(page.locator('#root[data-mounted="true"]')).toBeAttached();
}

test('danger fills with error on hover and on press', async ({ page }) => {
	await open(page, 'Button');
	const error = await colour(page, '--color-error');
	const danger = page.locator('#root').getByRole('button', { name: 'Delete' });
	expect(await fill(danger)).not.toBe(error);
	await danger.hover();
	await expect.poll(() => fill(danger)).toBe(error);
	await page.mouse.down();
	await expect.poll(() => fill(danger)).toBe(error);
	await page.mouse.up();
});

test('Sign out fills with the nav hover colour on hover and on press', async ({ page }) => {
	await open(page, 'Sidebar');
	const nav = await colour(page, '--color-nav-hover');
	const signOut = page.locator('aside').getByRole('button', { name: 'Sign out' });
	expect(await fill(signOut)).not.toBe(nav);
	await signOut.hover();
	await expect.poll(() => fill(signOut)).toBe(nav);
	await page.mouse.down();
	await expect.poll(() => fill(signOut)).toBe(nav);
	await page.mouse.up();
});
