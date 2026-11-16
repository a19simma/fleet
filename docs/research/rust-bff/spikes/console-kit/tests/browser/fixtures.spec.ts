/**
 * Every component has a fixture page that mounts with zero CSP violations.
 *
 * @module
 */
import { existsSync } from 'node:fs';
import { expect, test } from '@playwright/test';
import { COMPONENTS, collectViolations, fixtureFiles } from './helpers.js';
import { NONCE_PLACEHOLDER } from '../../fixtures/nonce.mjs';
import { COMPONENT_COUNT } from '../../src/test/scan.js';

test('components dir lists every component', () => {
	expect(COMPONENTS).toHaveLength(COMPONENT_COUNT);
});

for (const name of COMPONENTS) {
	test(`${name} has fixture sources`, () => {
		for (const f of fixtureFiles(name)) expect(existsSync(f), f).toBe(true);
	});

	test(`${name} fixture mounts with zero CSP violations`, async ({ page }) => {
		const violations = await collectViolations(page);
		const res = await page.goto(`/${name}.html`);
		expect(res?.status()).toBe(200);
		expect(res?.headers()['content-security-policy']).toContain("style-src-attr 'none'");
		await expect(page.locator('#root[data-mounted="true"]')).toBeAttached();
		await expect(page.locator(`#root [data-fixture="${name}"]`)).toBeAttached();
		await page.waitForLoadState('networkidle');
		expect(await violations()).toEqual([]);
	});
}

for (const control of ['style-attr', 'inline-script']) {
	test(`collector reports the ${control} control`, async ({ page }) => {
		const violations = await collectViolations(page);
		await page.goto(`/__control/${control}.html`);
		await expect(page.locator('#ok')).toBeAttached();
		await expect.poll(async () => (await violations()).length).toBeGreaterThan(0);
	});
}

test('control route matches the pathname and ignores the query', async ({ page }) => {
	const violations = await collectViolations(page);
	const res = await page.goto('/__control/style-attr.html?x=1');
	expect(res?.status()).toBe(200);
	await expect(page.locator('#ok')).toBeAttached();
	await expect.poll(async () => (await violations()).length).toBeGreaterThan(0);
});

test('inline script text containing <script is served unaltered', async ({ page, request }) => {
	const body = await (await request.get('/inline-probe.html')).text();
	expect(body).toContain("dataset.probe = '<script>';");
	const violations = await collectViolations(page);
	await page.goto('/inline-probe.html');
	await expect(page.locator('html')).toHaveAttribute('data-probe', '<script>');
	expect(await violations()).toEqual([]);
});

test('served HTML never carries the nonce placeholder', async ({ request }, info) => {
	const res = await request.get('/Button.html');
	const body = await res.text();
	expect(body).not.toContain(NONCE_PLACEHOLDER);
	const attrs = [...body.matchAll(/\snonce="([^"]*)"/g)].map((m) => m[1]);
	if (info.project.name === 'nonce') {
		const live = /'nonce-([A-Za-z0-9+/=]{24})'/.exec(res.headers()['content-security-policy'] ?? '')?.[1];
		expect(attrs.length).toBeGreaterThan(1);
		for (const a of attrs) expect(a).toBe(live);
	} else {
		expect(attrs).toEqual([]);
	}
});

test('nonce differs per response in nonce mode', async ({ request }, info) => {
	test.skip(info.project.name !== 'nonce', 'nonce mode only');
	const a = (await request.get('/Button.html')).headers()['content-security-policy'];
	const b = (await request.get('/Button.html')).headers()['content-security-policy'];
	expect(a).toMatch(/'nonce-[A-Za-z0-9+/=]{24}' 'strict-dynamic'/);
	expect(a).not.toEqual(b);
});

test('hash mode allows self scripts only', async ({ request }, info) => {
	test.skip(info.project.name !== 'hash', 'hash mode only');
	const csp = (await request.get('/Button.html')).headers()['content-security-policy'];
	expect(csp).toMatch(/script-src 'self'(?: 'sha256-[A-Za-z0-9+/=]+')*;/);
	expect(csp).not.toContain('unsafe');
});

test('server refuses paths outside the build', async ({ request }) => {
	for (const p of ['/..%2fpackage.json', '/%2e%2e/package.json', '/assets/..%5c..%5cpackage.json']) {
		expect((await request.get(p)).status(), p).toBe(404);
	}
});
