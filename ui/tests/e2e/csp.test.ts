import { expect, test, type Page } from '@playwright/test';

interface Violation {
	readonly directive: string;
	readonly source: string;
}

async function recordViolations(page: Page): Promise<() => Promise<Violation[]>> {
	await page.addInitScript(() => {
		document.addEventListener('securitypolicyviolation', (e) => {
			const w = window as unknown as { __csp?: { directive: string; source: string }[] };
			(w.__csp ??= []).push({ directive: e.violatedDirective, source: e.sourceFile });
		});
	});
	return () =>
		page.evaluate(() => (window as unknown as { __csp?: Violation[] }).__csp ?? []);
}

function isKitAnnouncer(v: Violation): boolean {
	return v.directive === 'style-src-attr' && new URL(v.source).pathname.startsWith('/_app/immutable/');
}

test('state, class toggle and fade run under the nonce CSP', async ({ page }) => {
	const violations = await recordViolations(page);
	const response = await page.goto('/spike/csp');
	expect(response?.status()).toBe(200);
	const header = response?.headers()['content-security-policy'] ?? '';
	expect(header).toMatch(/script-src 'self' 'nonce-[^']+'/);
	expect(header).toMatch(/style-src 'self'( 'nonce-[^']+')?;/);
	expect(header).toContain("frame-ancestors 'none'");
	expect(header).not.toMatch(/unsafe-(inline|eval)/);
	expect(response?.headers()['cache-control']).toBe('no-store');

	await page.getByTestId('inc').click();
	await page.getByTestId('inc').click();
	await expect(page.getByTestId('inc')).toHaveText('Count 2');
	await expect(page.getByTestId('bar')).toHaveCSS('width', '30px');

	await page.getByTestId('toggle').click();
	await expect(page.getByTestId('bar')).toHaveClass(/active/);
	await expect(page.getByTestId('faded')).toBeVisible();
	await page.getByTestId('toggle').click();
	await expect(page.getByTestId('faded')).toHaveCount(0);

	await expect(page.locator('#svelte-announcer')).toHaveCSS('position', 'absolute');
	await expect(page.locator('#svelte-announcer')).toHaveCSS('width', '1px');

	const seen = await violations();
	expect(seen.filter((v) => !isKitAnnouncer(v))).toEqual([]);
	expect(seen.filter(isKitAnnouncer).length).toBeLessThanOrEqual(1);
});

test('a style: directive renders an SSR style attribute that the CSP blocks', async ({ page }) => {
	const violations = await recordViolations(page);
	await page.goto('/spike/csp-style');
	await page.getByTestId('grow').click();
	await expect(page.getByTestId('bar')).toHaveCSS('width', '20px');
	const fromDocument = (await violations()).filter(
		(v) => v.directive === 'style-src-attr' && new URL(v.source).pathname === '/spike/csp-style'
	);
	expect(fromDocument.length).toBe(1);
});
