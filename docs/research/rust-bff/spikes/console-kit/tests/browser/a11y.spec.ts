/**
 * Landmark, id and navigation checks on every fixture page, plus an axe run.
 *
 * @module
 */
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { COMPONENTS, KIT } from './helpers.js';

const PAGES = ['index', ...COMPONENTS] as const;
const ADR = join(KIT, '..', '..', '..', '..', 'adr', '0070-web-ui-redesign.md');

/** Sidebar groups from the ADR-0070 Navigation section, as `[group, labels]` pairs in order. */
function adrNavigation(): [string, string[]][] {
	const text = readFileSync(ADR, 'utf8');
	const section = /^### Navigation\n([\s\S]*?)^### /m.exec(text)?.[1];
	if (section === undefined) throw new Error('ADR-0070 has no Navigation section');
	const groups: [string, string[]][] = [];
	for (const m of section.matchAll(/^- \*\*(\w+)\*\*: (.+)\.$/gm)) {
		const labels = (m[2] ?? '').split(/, (?:and )?/).map((l) => l.replace(/ for admins$/, '').trim());
		groups.push([m[1] ?? '', labels]);
	}
	return groups;
}

async function open(page: Page, name: string): Promise<void> {
	await page.goto(`/${name}.html`);
	if (name !== 'index') await expect(page.locator('#root[data-mounted="true"]')).toBeAttached({ timeout: 5000 });
}

test('ADR parser yields three groups', () => {
	expect(adrNavigation().map(([g]) => g)).toEqual(['Run', 'Setup', 'Access']);
	expect(adrNavigation()[1]?.[1]).toContain('Catalog');
});

for (const name of PAGES) {
	test(`${name} has one main, unique ids, uniquely named navs`, async ({ page }) => {
		await open(page, name);
		expect(await page.locator('main').count()).toBe(1);
		const ids = await page.evaluate(() => [...document.querySelectorAll('[id]')].map((e) => e.id));
		expect(ids.filter((id, i) => ids.indexOf(id) !== i)).toEqual([]);
		const names = await page.locator('nav').evaluateAll((navs) => navs.map((n) => n.getAttribute('aria-label') ?? ''));
		expect(new Set(names).size).toBe(names.length);
	});

	test(`${name} has no axe landmark or duplicate-id violations`, async ({ page }) => {
		await open(page, name);
		const { violations } = await new AxeBuilder({ page }).analyze();
		const ids = violations.map((v) => v.id).filter((id) => id.startsWith('landmark') || id.startsWith('duplicate-id'));
		expect(ids).toEqual([]);
	});
}

/** Components that render their own `h1`, so a page with several instances has several. */
const OWN_H1 = new Set(['ErrorState', 'PageHeader']);

for (const name of COMPONENTS) {
	test(`${name} fixture passes axe page-has-heading-one`, async ({ page }) => {
		await open(page, name);
		const { violations } = await new AxeBuilder({ page }).withRules(['page-has-heading-one']).analyze();
		expect(violations.map((v) => v.id)).toEqual([]);
	});

	test(`${name} fixture has exactly one h1 unless the component renders its own`, async ({ page }) => {
		test.skip(OWN_H1.has(name), 'component renders an h1 per instance');
		await open(page, name);
		await expect(page.locator('h1')).toHaveCount(1);
	});

	test(`${name} fixture has no horizontal overflow at 390px`, async ({ page }) => {
		await page.setViewportSize({ width: 390, height: 844 });
		await open(page, name);
		const widths = await page.evaluate(() => [document.documentElement.scrollWidth, document.documentElement.clientWidth]);
		expect(widths[0]).toBeLessThanOrEqual(widths[1] ?? 0);
	});

	test(`${name} fixture content is inset from the viewport edge`, async ({ page }) => {
		test.skip(name === 'Sidebar', 'Sidebar owns the page layout and its own padding');
		await open(page, name);
		const left = await page.locator(`#root [data-fixture="${name}"]`).evaluate((el) => parseFloat(getComputedStyle(el).paddingLeft));
		expect(left).toBeGreaterThanOrEqual(16);
	});
}

for (const name of ['Field', 'Select']) {
	test(`${name} fixture is capped at the form width`, async ({ page }) => {
		await open(page, name);
		await expect(page.locator(`#root [data-fixture="${name}"]`)).toHaveClass(/max-w-content-form/);
	});
}

test('Sidebar narrow layout has no axe landmark violations', async ({ page }) => {
	await page.setViewportSize({ width: 500, height: 800 });
	await open(page, 'Sidebar');
	await page.locator('summary').click();
	const { violations } = await new AxeBuilder({ page }).analyze();
	expect(violations.map((v) => v.id).filter((id) => id.startsWith('landmark') || id.startsWith('duplicate-id'))).toEqual([]);
});

test('Sidebar groups and links match ADR-0070 Navigation', async ({ page }) => {
	await open(page, 'Sidebar');
	const nav = page.locator('aside nav');
	const got = await nav
		.locator('ul')
		.evaluateAll((uls) =>
			uls.map((ul) => [
				document.getElementById(ul.getAttribute('aria-labelledby') ?? '')?.textContent?.trim() ?? '',
				[...ul.querySelectorAll('a')].map((a) => a.textContent.trim())
			])
		);
	expect(got).toEqual(adrNavigation());
});

test('index uses the kit font and background', async ({ page }) => {
	const style = (p: Page) =>
		p.evaluate(() => {
			const s = getComputedStyle(document.body);
			return { font: s.fontFamily, bg: s.backgroundColor };
		});
	await open(page, 'Button');
	const kit = await style(page);
	await open(page, 'index');
	const index = await style(page);
	expect(index.font).not.toMatch(/Times/);
	expect(index).toEqual(kit);
});

test('CopyOnce fixture passes axe heading-order', async ({ page }) => {
	await open(page, 'CopyOnce');
	const { violations } = await new AxeBuilder({ page }).withRules(['heading-order']).analyze();
	expect(violations.map((v) => v.id)).toEqual([]);
});

test('index passes axe target-size', async ({ page }) => {
	await open(page, 'index');
	const { violations } = await new AxeBuilder({ page }).withRules(['target-size']).analyze();
	expect(violations.map((v) => v.id)).toEqual([]);
});

for (const [name, link] of [
	['EmptyState', 'Create token'],
	['ErrorState', 'Retry']
] as const) {
	test(`${name} ${link} link is at least 24px tall`, async ({ page }) => {
		await open(page, name);
		const box = await page.locator('#root').getByRole('link', { name: link }).boundingBox();
		expect(box?.height ?? 0).toBeGreaterThanOrEqual(24);
	});
}

test('ErrorState fixture shows Retry only once, for 503', async ({ page }) => {
	await open(page, 'ErrorState');
	await expect(page.locator('#root').getByRole('link', { name: 'Retry' })).toHaveCount(1);
});

test('NeedsJs fixture mounts within 5 s', async ({ page }) => {
	await open(page, 'NeedsJs');
	await expect(page.locator('#root [data-fixture="NeedsJs"]')).toBeAttached();
});
