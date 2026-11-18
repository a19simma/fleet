/**
 * Tailwind utilities from `console.css` apply in the fixture build: row heights,
 * sidebar width, the `lg` breakpoint and `sr-only`, per DESIGN.md.
 *
 * @module
 */
import { expect, test, type Locator, type Page } from '@playwright/test';

const WIDE = { width: 1440, height: 900 };
const NARROW = { width: 390, height: 844 };

async function open(page: Page, name: string, size: { width: number; height: number }): Promise<void> {
	await page.setViewportSize(size);
	await page.goto(`/${name}.html`);
	await expect(page.locator('[data-mounted="true"]')).toBeAttached();
}

function style(locator: Locator, prop: string): Promise<string> {
	return locator.evaluate((el, p) => getComputedStyle(el).getPropertyValue(p), prop);
}

test('sidebar is 224px with 32px nav links and no menu at 1440', async ({ page }) => {
	await open(page, 'Sidebar', WIDE);
	const aside = page.locator('aside');
	await expect(aside).toBeVisible();
	expect((await aside.boundingBox())?.width).toBe(224);
	const link = aside.getByRole('link', { name: 'Boxes' });
	expect(await style(link, 'height')).toBe('32px');
	await expect(page.locator('details.mobile-menu')).toBeHidden();
});

test('at 390 the wide nav is hidden and the menu shows', async ({ page }) => {
	await open(page, 'Sidebar', NARROW);
	await expect(page.locator('aside')).toBeHidden();
	await expect(page.locator('details.mobile-menu')).toBeVisible();
	expect(await style(page.locator('details.mobile-menu > summary'), 'height')).toBe('44px');
});

test('skip link is visually hidden until focused', async ({ page }) => {
	await open(page, 'Sidebar', WIDE);
	const skip = page.getByRole('link', { name: 'Skip to content' });
	expect(await style(skip, 'position')).toBe('absolute');
	expect(await style(skip, 'overflow')).toBe('hidden');
	expect(await style(skip, 'clip-path')).toBe('inset(50%)');
	await page.keyboard.press('Tab');
	await expect(skip).toBeFocused();
	expect(await style(skip, 'clip-path')).toBe('none');
	expect(await style(skip, 'padding-inline-start')).toBe('12px');
	expect(await style(skip, 'padding-inline-end')).toBe('12px');
	expect(await style(skip, 'padding-block-start')).toBe('8px');
	expect(await style(skip, 'padding-block-end')).toBe('8px');
	expect((await skip.boundingBox())?.width ?? 0).toBeGreaterThan(24);
});

test('page header title is 20px on a 28px line', async ({ page }) => {
	await open(page, 'PageHeader', WIDE);
	const h1 = page.getByRole('heading', { level: 1, name: 'Boxes' });
	expect(await style(h1, 'font-size')).toBe('20px');
	expect(await style(h1, 'line-height')).toBe('28px');
	expect(await style(h1, 'font-weight')).toBe('600');
});

test('table body rows are 36px with a solid header rule', async ({ page }) => {
	await open(page, 'Table', WIDE);
	const row = page.locator('table').first().locator('tbody > tr').first();
	expect((await row.boundingBox())?.height).toBe(36);
	expect(await style(page.locator('table').first().locator('thead tr'), 'border-bottom-style')).toBe('solid');
});

test('fixture build ships Tailwind as a stylesheet file, not inline style', async ({ page }) => {
	await open(page, 'Sidebar', WIDE);
	const sheets = await page.evaluate(() =>
		Array.from(document.styleSheets).map((s) => ({ href: s.href, inline: s.ownerNode instanceof HTMLStyleElement }))
	);
	expect(sheets.some((s) => s.inline)).toBe(false);
	expect(sheets.filter((s) => s.href?.endsWith('.css')).length).toBeGreaterThan(0);
});

test('numeric table cells are right-aligned tabular numerals under their header', async ({ page }) => {
	await open(page, 'Table', WIDE);
	const table = page.getByRole('table', { name: 'Boxes' });
	const headers = table.locator('thead th');
	await expect(headers).toHaveCount(2);
	const numHead = headers.nth(1);
	const textHead = headers.nth(0);
	const numCells = table.locator('tbody tr > td:nth-child(2)');
	const textCells = table.locator('tbody tr > td:nth-child(1)');
	await expect(numCells).toHaveCount(2);
	await expect(textCells).toHaveCount(2);
	expect(['right', 'end']).toContain(await style(numHead, 'text-align'));
	const headBox = await numHead.boundingBox();
	const headRange = await numHead.evaluate((el) => {
		const r = document.createRange();
		r.selectNodeContents(el);
		return r.getBoundingClientRect().right;
	});
	for (const cell of await numCells.all()) {
		expect(['right', 'end']).toContain(await style(cell, 'text-align'));
		expect(await style(cell, 'font-variant-numeric')).toContain('tabular-nums');
		const right = await cell.evaluate((el) => {
			const r = document.createRange();
			r.selectNodeContents(el);
			return r.getBoundingClientRect().right;
		});
		expect(headBox).not.toBeNull();
		expect(Math.abs(right - headRange)).toBeLessThanOrEqual(1);
	}
	expect(['left', 'start']).toContain(await style(textHead, 'text-align'));
	for (const cell of await textCells.all()) {
		expect(['left', 'start']).toContain(await style(cell, 'text-align'));
		expect(await style(cell, 'font-variant-numeric')).not.toContain('tabular-nums');
	}
});

test('meta grid labels and mono values are 12px on a 16px line', async ({ page }) => {
	await open(page, 'MetaGrid', WIDE);
	const dts = page.locator('dl dt');
	expect(await dts.count()).toBeGreaterThan(0);
	for (const dt of await dts.all()) {
		expect(await style(dt, 'font-size')).toBe('12px');
		expect(await style(dt, 'line-height')).toBe('16px');
	}
	const mono = page.locator('dl dd.font-mono');
	expect(await mono.count()).toBeGreaterThan(0);
	for (const dd of await mono.all()) {
		expect(await style(dd, 'font-size')).toBe('12px');
		expect(await style(dd, 'line-height')).toBe('16px');
	}
});

test('notice glyph shares the first line with a long unbroken string at 390', async ({ page }, info) => {
	await open(page, 'Notice', NARROW);
	const notice = page.locator('#root [data-kind]').filter({ hasText: 'box_a1b2' });
	await expect(notice).toHaveCount(1);
	const glyph = notice.locator('span[aria-hidden="true"]');
	const glyphTop = (await glyph.boundingBox())?.y;
	const textTop = await notice.evaluate((el) => {
		const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
		for (let n = walker.nextNode(); n !== null; n = walker.nextNode()) {
			if (n.textContent?.includes('box_a1b2') === true) {
				const r = document.createRange();
				r.selectNodeContents(n);
				return r.getClientRects()[0]?.top ?? null;
			}
		}
		return null;
	});
	await page.screenshot({ path: info.outputPath('notice-390.png'), fullPage: true });
	expect(glyphTop).toBeDefined();
	expect(textTop).not.toBeNull();
	expect(Math.abs((glyphTop ?? 0) - (textTop ?? 0))).toBeLessThanOrEqual(4);
	expect(await notice.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
	expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
});
