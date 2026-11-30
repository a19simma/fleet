import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { E2E_SESSION } from './fixtures.ts';

interface Violation {
	readonly directive: string;
	readonly source: string;
}

async function recordViolations(page: Page): Promise<() => Promise<Violation[]>> {
	await page.addInitScript(() => {
		document.addEventListener('securitypolicyviolation', (e) => {
			(window.__csp ??= []).push({ directive: e.violatedDirective, source: e.sourceFile });
		});
	});
	return () => page.evaluate(() => window.__csp ?? []);
}

function isKitAnnouncer(v: Violation): boolean {
	return v.directive === 'style-src-attr' && v.source !== '' && new URL(v.source).pathname.startsWith('/_app/immutable/');
}

async function signIn(page: Page): Promise<void> {
	await page.setExtraHTTPHeaders({ cookie: `__Host-fleet_session=${E2E_SESSION}` });
}

async function expectCleanCsp(read: () => Promise<Violation[]>): Promise<void> {
	const seen = await read();
	expect(seen.filter((v) => !isKitAnnouncer(v))).toEqual([]);
	expect(seen.filter(isKitAnnouncer).length).toBeLessThanOrEqual(1);
}

async function expectNoAxe(page: Page): Promise<void> {
	const result = await new AxeBuilder({ page }).analyze();
	const bad = result.violations.map((v) => ({ id: v.id, nodes: v.nodes.map((n) => n.target.join(' ')) }));
	expect(bad).toEqual([]);
}

interface PageCase {
	readonly path: string;
	readonly heading: RegExp;
	readonly signedIn: boolean;
}

const PAGES: readonly PageCase[] = [
	{ path: '/login', heading: /sign in/i, signedIn: false },
	{ path: '/decisions', heading: /decisions/i, signedIn: true },
	{ path: '/boxes', heading: /boxes/i, signedIn: true },
	{ path: '/jobs', heading: /jobs/i, signedIn: true },
	{ path: '/jobs/j-1', heading: /j-1/, signedIn: true },
	{ path: '/jobs/j-1/timing', heading: /timing of j-1/i, signedIn: true },
	{ path: '/account', heading: /account/i, signedIn: true }
];

for (const scheme of ['light', 'dark'] as const) {
	for (const p of PAGES) {
		test(`${p.path} renders under the nonce CSP with no axe findings (${scheme})`, async ({ page }) => {
			await page.emulateMedia({ colorScheme: scheme });
			if (p.signedIn) await signIn(page);
			const violations = await recordViolations(page);
			const res = await page.goto(p.path);
			expect(res?.status()).toBe(200);
			const csp = res?.headers()['content-security-policy'] ?? '';
			expect(csp).toMatch(/script-src 'self' 'nonce-[^']+'/);
			expect(csp).not.toMatch(/unsafe-(inline|eval)/);
			expect(csp).toContain("frame-ancestors 'none'");
			await expect(page.getByRole('heading', { level: 1, name: p.heading })).toBeVisible();
			await expectNoAxe(page);
			await expectCleanCsp(violations);
		});
	}
}

for (const p of PAGES) {
	test(`${p.path} does not scroll sideways at 360px`, async ({ page }) => {
		await page.setViewportSize({ width: 360, height: 640 });
		if (p.signedIn) await signIn(page);
		await page.goto(p.path);
		const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
		expect(overflow).toBe(0);
	});
}

test('a signed-out visit to a page redirects to login with next', async ({ page }) => {
	await page.goto('/jobs/j-1');
	await expect(page).toHaveURL(/\/login\?next=%2Fjobs%2Fj-1$/);
});

test('an unknown job is a 404 with fixed copy', async ({ page }) => {
	await signIn(page);
	const res = await page.goto('/jobs/nope');
	expect(res?.status()).toBe(404);
	await expect(page.getByText('job not found')).toHaveCount(0);
});

test('job detail jumps to the failed tool and toggles raw', async ({ page }) => {
	await signIn(page);
	await page.goto('/jobs/j-1');
	await page.getByRole('link', { name: 'Jump to failure' }).click();
	await expect(page).toHaveURL(/#e-\d+$/);
	await page.getByRole('link', { name: 'Raw' }).click();
	await expect(page.getByRole('region', { name: 'Raw transcript' })).toContainText('cargo test');
});

test('timing streams a running task log and announces the end', async ({ page }) => {
	await signIn(page);
	await page.goto('/jobs/j-1/timing');
	await page.getByRole('link', { name: 'c2' }).click();
	const log = page.getByRole('region', { name: 'Log of c2' });
	await expect(log).toContainText('live line 2');
	await expect(page.getByText('Ended', { exact: true })).toBeAttached();
});

test('account creates a token and shows the secret once', async ({ page }) => {
	await signIn(page);
	await page.goto('/account');
	await page.getByLabel('Label').fill('ci');
	await page.getByRole('button', { name: 'Create token' }).click();
	await expect(page.getByTestId('new-token-value')).toContainText('fleet_e2e_secret_');
	await expect(page.getByRole('heading', { name: 'New token: ci' })).toBeFocused();
	await page.reload();
	await expect(page.getByTestId('new-token-value')).toHaveCount(0);
});

test.describe('without JavaScript', () => {
	test.use({ javaScriptEnabled: false });

	for (const p of PAGES.filter((c) => c.signedIn)) {
		test(`${p.path} reads`, async ({ page }) => {
			await signIn(page);
			const res = await page.goto(p.path);
			expect(res?.status()).toBe(200);
			await expect(page.getByRole('heading', { level: 1, name: p.heading })).toBeVisible();
		});
	}

	test('login says passkeys need JavaScript', async ({ page }) => {
		await page.goto('/login');
		await expect(page.getByText('Passkey sign-in needs JavaScript in this browser.')).toBeVisible();
	});

	test('timing shows the server snapshot of a task', async ({ page }) => {
		await signIn(page);
		await page.goto('/jobs/j-1/timing?task=c2');
		await expect(page.getByRole('region', { name: 'Log of c2' })).toHaveText('snapshot');
	});

	test('jobs filter submits as a GET form', async ({ page }) => {
		await signIn(page);
		await page.goto('/jobs');
		await page.getByRole('textbox', { name: 'Repo' }).fill('org/app');
		await page.getByRole('button', { name: /apply|filter/i }).click();
		await expect(page).toHaveURL(/repo=org%2Fapp/);
	});

	test('account device code and passkey refusal work as form posts', async ({ page }) => {
		await signIn(page);
		await page.goto('/account');
		await page.getByRole('button', { name: 'Create a code for a new device' }).click();
		await expect(page.getByTestId('device-url-value')).toHaveText('http://127.0.0.1:3000/enroll/ABCD-1234');
		await expect(page.getByText('Adding a passkey needs JavaScript.')).toBeVisible();
	});
});
