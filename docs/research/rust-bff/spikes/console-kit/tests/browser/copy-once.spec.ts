/**
 * CopyOnce clears its live message and waits a frame before writing the result, and a late failure never overwrites a newer success.
 *
 * @module
 */
import { expect, test, type Page } from '@playwright/test';

interface Harness {
	clip: { resolve: () => void; reject: (e: Error) => void }[];
	frames: FrameRequestCallback[];
}

async function setup(page: Page): Promise<void> {
	await page.addInitScript(() => {
		const h: Harness = { clip: [], frames: [] };
		Object.defineProperty(globalThis, '__copy', { value: h });
		Object.defineProperty(navigator, 'clipboard', {
			value: {
				writeText: () =>
					new Promise<void>((resolve, reject) => {
						h.clip.push({ resolve, reject });
					})
			}
		});
		globalThis.requestAnimationFrame = (cb) => h.frames.push(cb);
	});
	await page.goto('/CopyOnce.html');
	await expect(page.locator('#root[data-mounted="true"]')).toBeAttached();
}

const run = (page: Page, fn: (h: Harness) => void) => page.evaluate(`(${fn.toString()})(globalThis.__copy)`);

const count = (page: Page, key: keyof Harness) =>
	page.evaluate((k) => (globalThis as unknown as { __copy: Harness }).__copy[k].length, key);

test('live text goes empty, then Copied after one frame, on every copy', async ({ page }) => {
	await setup(page);
	const live = page.locator('#root [aria-live="polite"]');
	const button = page.locator('#root').getByRole('button', { name: 'Copy' });
	for (let i = 0; i < 2; i++) {
		await button.click();
		await expect.poll(() => count(page, 'clip')).toBe(1);
		await run(page, (h) => {
			h.clip.shift()?.resolve();
		});
		await expect.poll(() => count(page, 'frames')).toBe(1);
		await expect(live).toHaveText('');
		await run(page, (h) => {
			h.frames.shift()?.(0);
		});
		await expect(live).toHaveText('Copied');
	}
});

test('a first copy that rejects late leaves Copied from the second', async ({ page }) => {
	await setup(page);
	const live = page.locator('#root [aria-live="polite"]');
	const button = page.locator('#root').getByRole('button', { name: 'Copy' });
	await button.click();
	await button.click();
	await expect.poll(() => count(page, 'clip')).toBe(2);
	await run(page, (h) => {
		h.clip[1]?.resolve();
	});
	await expect.poll(() => count(page, 'frames')).toBe(1);
	await run(page, (h) => {
		h.frames.shift()?.(0);
	});
	await expect(live).toHaveText('Copied');
	await run(page, (h) => {
		h.clip[0]?.reject(new Error('denied'));
	});
	await page.evaluate(() => new Promise((r) => setTimeout(r, 50)));
	await run(page, (h) => {
		for (const f of h.frames.splice(0)) f(0);
	});
	await page.evaluate(() => new Promise((r) => setTimeout(r, 50)));
	await expect(live).toHaveText('Copied');
});

test('an overtaken copy writes nothing once its frame fires', async ({ page }) => {
	await setup(page);
	const live = page.locator('#root [aria-live="polite"]');
	const button = page.locator('#root').getByRole('button', { name: 'Copy' });
	await button.click();
	await expect.poll(() => count(page, 'clip')).toBe(1);
	await run(page, (h) => {
		h.clip.shift()?.reject(new Error('denied'));
	});
	await expect.poll(() => count(page, 'frames')).toBe(1);
	await button.click();
	await expect.poll(() => count(page, 'clip')).toBe(1);
	await run(page, (h) => {
		h.clip.shift()?.resolve();
	});
	await expect.poll(() => count(page, 'frames')).toBe(2);
	await run(page, (h) => {
		h.frames.shift()?.(0);
	});
	await page.evaluate(() => new Promise((r) => setTimeout(r, 50)));
	await expect(live).toHaveText('');
	await run(page, (h) => {
		h.frames.shift()?.(0);
	});
	await expect(live).toHaveText('Copied');
});
