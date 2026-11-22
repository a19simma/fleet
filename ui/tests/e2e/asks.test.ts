import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { E2E_SESSION } from './fixtures.ts';

const VIEWPORTS = [
	{ width: 320, height: 640 },
	{ width: 390, height: 844 },
	{ width: 768, height: 1024 },
	{ width: 1280, height: 800 }
] as const;

async function open(page: Page, path = '/decisions/review'): Promise<void> {
	await page.setExtraHTTPHeaders({ cookie: `__Host-fleet_session=${E2E_SESSION}` });
	await page.goto(path);
	await expect(page.getByTestId('review')).toHaveAttribute('data-hydrated', 'true');
}

async function expectNoAxe(page: Page): Promise<void> {
	const result = await new AxeBuilder({ page }).analyze();
	expect(result.violations.map((v) => ({ id: v.id, nodes: v.nodes.map((n) => n.target.join(' ')) }))).toEqual([]);
}

for (const vp of VIEWPORTS) {
	test(`review stack fits and passes axe at ${vp.width}px`, async ({ page }) => {
		await page.setViewportSize(vp);
		await open(page, '/decisions/review?focus=d-text');
		await expect(page.getByTestId('question')).toBeVisible();
		const overflow = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
		expect(overflow).toBeLessThanOrEqual(0);
		for (const b of await page.getByTestId('action-bar').getByRole('button').all()) {
			const box = await b.boundingBox();
			expect(box?.height).toBeGreaterThanOrEqual(56);
			expect(box?.width).toBeGreaterThanOrEqual(44);
		}
		await expectNoAxe(page);
		await page.screenshot({ path: `test-results/shots/decision-${vp.width}.png` });
	});
}

test('keyboard: reject, accept, undo without a request', async ({ page }) => {
	await page.clock.install();
	const sent: string[] = [];
	page.on('request', (r) => r.url().includes('/decisions/review?/answer') && sent.push(r.url()));
	await open(page, '/decisions/review?focus=d-text');
	const first = await page.getByTestId('option').getAttribute('data-key');
	await page.getByTestId('card').focus();
	await page.keyboard.press('x');
	await expect(page.getByTestId('live')).toContainText('rejected');
	expect(await page.getByTestId('option').getAttribute('data-key')).not.toBe(first);
	await page.keyboard.press('Enter');
	await expect(page.getByTestId('undo-toast')).toBeVisible();
	await expect(page.getByTestId('undo-toast').getByRole('button', { name: 'Undo' })).toBeFocused();
	await expectNoAxe(page);
	await page.keyboard.press('Enter');
	await expect(page.getByTestId('undo-toast')).toHaveCount(0);
	await page.clock.fastForward(8000);
	expect(sent).toEqual([]);
});

test('swipe right past the threshold accepts and shows the overlay mid drag', async ({ page }) => {
	await page.clock.install();
	await page.setViewportSize({ width: 390, height: 844 });
	await open(page, '/decisions/review?focus=d-pair');
	const box = await page.getByTestId('card').boundingBox();
	if (box === null) throw new Error('no card');
	const y = box.y + box.height / 3;
	await page.mouse.move(box.x + 40, y);
	await page.mouse.down();
	await page.mouse.move(box.x + 120, y + 4, { steps: 6 });
	await expect(page.getByTestId('overlay')).toContainText('Accept');
	await page.mouse.move(box.x + 300, y + 4, { steps: 6 });
	await page.mouse.up();
	await expect(page.getByTestId('undo-toast')).toBeVisible();
	await page.getByTestId('undo-toast').getByRole('button', { name: 'Undo' }).click();
	await expect(page.getByTestId('undo-toast')).toHaveCount(0);
});

test('a short drag springs back and commits nothing', async ({ page }) => {
	await page.setViewportSize({ width: 390, height: 844 });
	await open(page, '/decisions/review?focus=d-text');
	const box = await page.getByTestId('card').boundingBox();
	if (box === null) throw new Error('no card');
	await page.mouse.move(box.x + 40, box.y + 100);
	await page.mouse.down();
	await page.mouse.move(box.x + 60, box.y + 100, { steps: 4 });
	await page.mouse.up();
	await expect(page.getByTestId('undo-toast')).toHaveCount(0);
	await expect(page.getByTestId('overlay')).toHaveCount(0);
});

test('rejecting every option shows No more options with Reroll and Defer, and passes axe', async ({ page }) => {
	await open(page, '/decisions/review?focus=d-text');
	const count = await page.locator('[data-chip]').count();
	await page.getByTestId('card').focus();
	for (let i = 0; i < count; i += 1) await page.keyboard.press('x');
	await expect(page.getByTestId('no-more')).toBeVisible();
	await expect(page.getByRole('button', { name: 'Reroll' })).toBeVisible();
	await expect(page.getByRole('button', { name: 'Defer' })).toBeVisible();
	await expectNoAxe(page);
});

test('details sheet traps focus, closes with Escape and passes axe', async ({ page }) => {
	await open(page, '/decisions/review?focus=d-text');
	await page.getByTestId('details').click();
	await expect(page.getByRole('dialog', { name: 'Details' })).toBeVisible();
	await expectNoAxe(page);
	await page.keyboard.press('Escape');
	await expect(page.getByRole('dialog')).toHaveCount(0);
	await expect(page.getByTestId('details')).toBeFocused();
});

test('reroll sends at once, replaces the options and counts toward the cap', async ({ page }) => {
	await open(page, '/decisions/review?focus=d-three');
	await page.getByRole('button', { name: 'Reroll options' }).click();
	await expectNoAxe(page);
	await page.getByRole('button', { name: 'Confirm reroll' }).click();
	await expect(page.getByTestId('live')).toContainText('New options ready');
	await expect(page.getByRole('button', { name: 'Reroll options, 1 of 3 used' })).toBeVisible();
});

test('offline pauses answers with a banner', async ({ page, context }) => {
	await open(page, '/decisions/review?focus=d-text');
	await context.setOffline(true);
	await expect(page.getByText('Offline. Answers paused.').first()).toBeVisible();
	await expect(page.locator('[data-action=accept]')).toHaveAttribute('aria-disabled', 'true');
	await expectNoAxe(page);
	await context.setOffline(false);
});

const PLAN = '/decisions/review?focus=p-plan';

for (const vp of VIEWPORTS) {
	test(`plan card fits and passes axe at ${vp.width}px`, async ({ page }) => {
		await page.setViewportSize(vp);
		await open(page, PLAN);
		await expect(page.getByTestId('version-chip')).toHaveText('v2 of 2');
		const overflow = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
		expect(overflow).toBeLessThanOrEqual(0);
		for (const b of await page.getByTestId('action-bar').getByRole('button').all()) {
			const box = await b.boundingBox();
			expect(box?.height).toBeGreaterThanOrEqual(56);
		}
		await expectNoAxe(page);
		await page.screenshot({ path: `test-results/shots/plan-${vp.width}.png` });
	});
}

test('plan Approve is locked until the embedded decisions are answered', async ({ page }) => {
	await page.clock.install();
	await open(page, PLAN);
	const approve = page.locator('[data-action=approve]');
	await expect(approve).toHaveAttribute('aria-disabled', 'true');
	await expect(approve).toHaveAccessibleDescription('Answer 2 decisions first');
	await page.keyboard.press('Enter');
	await expect(page.getByTestId('undo-toast')).toHaveCount(0);
	await page.getByTestId('decisions-chip').click();
	await expect(page.getByTestId('breadcrumb')).toContainText('Plan v2');
	await expectNoAxe(page);
	for (let i = 0; i < 2; i += 1) {
		await page.locator('[data-action=accept]').click();
		await page.clock.fastForward(100);
	}
	await expect(page.getByTestId('decisions-chip')).toContainText('Decisions answered');
	await expect(approve).not.toHaveAttribute('aria-disabled', 'true');
	await approve.click();
	await expect(page.getByTestId('undo-toast').first()).toBeVisible();
});

test('steer sheet stages a note and marks, passes axe and restores after reload', async ({ page }) => {
	await open(page, PLAN);
	await page.keyboard.press('s');
	const sheet = page.getByRole('dialog', { name: /Steer plan v2/ });
	await expect(sheet).toBeVisible();
	await sheet.getByLabel('Note for the job').fill('Keep it small.');
	await sheet.getByTestId('mark-s1').getByText('Skip').click();
	await expectNoAxe(page);
	await sheet.getByLabel('Review step by step').check();
	await expect(sheet.getByText('Step 1 of')).toBeVisible();
	await expectNoAxe(page);
	await page.keyboard.press('Escape');
	await page.reload();
	await expect(page.getByTestId('review')).toHaveAttribute('data-hydrated', 'true');
	await expect(page.getByTestId('draft-chip')).toBeVisible();
});

test('versions tab shows the diff by step key and passes axe', async ({ page }) => {
	await open(page, PLAN);
	await page.keyboard.press('v');
	const sheet = page.getByRole('dialog', { name: 'Plan details' });
	await expect(sheet.getByRole('tab', { name: 'Versions', selected: true })).toBeVisible();
	await sheet
		.getByRole('button', { name: /Compare/ })
		.first()
		.click();
	await expect(sheet.getByText(/added/).first()).toBeVisible();
	await expectNoAxe(page);
	await page.screenshot({ path: 'test-results/shots/plan-diff.png' });
	await page.keyboard.press('Escape');
	await expect(page.getByRole('dialog')).toHaveCount(0);
});

test('reject sheet confirms with a reason and holds for undo', async ({ page }) => {
	await page.clock.install();
	await open(page, PLAN);
	await page.keyboard.press('x');
	const sheet = page.getByRole('dialog', { name: 'Reject plan' });
	await expectNoAxe(page);
	await sheet.getByLabel('Reason (optional)').fill('Too big.');
	await sheet.getByRole('button', { name: 'Reject plan' }).click();
	await expect(page.getByTestId('undo-toast')).toContainText('Rejected');
});
