/**
 * The NeedsJs fixture is server-rendered at build time: the warning shows without JavaScript and goes away on hydration.
 *
 * @module
 */
import { expect, test } from '@playwright/test';
import { collectViolations } from './helpers.js';

const WARNING = 'This page needs JavaScript.';

test('built NeedsJs page carries the server-rendered warning', async ({ request }) => {
	const body = await (await request.get('/NeedsJs.html')).text();
	expect(body).toMatch(/<main id="root" data-ssr>[\s\S]*This page needs JavaScript\.[\s\S]*<\/main>/);
	expect(body).not.toMatch(/\sstyle=/);
});

test.describe('without JavaScript', () => {
	test.use({ javaScriptEnabled: false });

	test('NeedsJs warning is visible with no style attribute and no CSP report', async ({ page }) => {
		const csp: string[] = [];
		page.on('console', (msg) => {
			if (/Content Security Policy/i.test(msg.text())) csp.push(msg.text());
		});
		const res = await page.goto('/NeedsJs.html');
		expect(res?.status()).toBe(200);
		await expect(page.locator('#root').getByText(WARNING)).toBeVisible();
		await expect(page.locator('#root [role="alert"]')).toHaveCount(1);
		await expect(page.locator('[style]')).toHaveCount(0);
		await expect(page.locator('#root[data-mounted="true"]')).toHaveCount(0);
		expect(csp).toEqual([]);
	});
});

test('with JavaScript the NeedsJs warning is gone after hydration and not duplicated', async ({ page }) => {
	const violations = await collectViolations(page);
	const hydration: string[] = [];
	page.on('console', (msg) => {
		if (/hydration/i.test(msg.text())) hydration.push(msg.text());
	});
	await page.addInitScript(() => {
		const seen: { node: Element | null } = { node: null };
		Object.defineProperty(globalThis, '__ssrNode', { value: seen });
		new MutationObserver((records, observer) => {
			for (const r of records) {
				for (const n of r.addedNodes) {
					if (n instanceof Element && n.matches('#root [data-fixture]')) {
						seen.node = n;
						observer.disconnect();
						return;
					}
				}
			}
		}).observe(document, { childList: true, subtree: true });
	});
	await page.goto('/NeedsJs.html');
	await expect(page.locator('#root[data-mounted="true"]')).toBeAttached();
	const kept = await page.evaluate(() => {
		const first = (globalThis as unknown as { __ssrNode: { node: Element | null } }).__ssrNode.node;
		return first !== null && first === document.querySelector('#root [data-fixture]');
	});
	expect(kept).toBe(true);
	expect(hydration).toEqual([]);
	await expect(page.locator('#root [data-fixture="NeedsJs"]')).toHaveCount(1);
	await expect(page.getByText(WARNING)).toHaveCount(0);
	await expect(page.locator('[style]')).toHaveCount(0);
	await page.waitForLoadState('networkidle');
	expect(await violations()).toEqual([]);
});
