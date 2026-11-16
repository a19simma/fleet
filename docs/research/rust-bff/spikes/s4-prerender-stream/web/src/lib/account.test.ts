import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';
import { isI64Id } from './api.js';
import { ACCOUNT_PATH, LABEL_BAD, MAX_LABEL, displayDate, loadAccount, parseLabel, tokenLabel } from './account.js';
import { AccountPage } from './account.svelte.js';

type FetchFn = typeof fetch;

interface Reply {
	readonly status: number;
	readonly body: unknown;
}

function stub(replies: Reply[], calls: Request[]): FetchFn {
	return (input, init) => {
		calls.push(new Request(new URL(String(input), 'http://s4.test'), init));
		const r = replies.shift() ?? { status: 500, body: '' };
		return Promise.resolve(new Response(typeof r.body === 'string' ? r.body : JSON.stringify(r.body), { status: r.status }));
	};
}

const ACCOUNT = {
	tokens: [
		{ id: '7', label: 'laptop', createdAt: '2026-01-01T00:00:00Z', revoked: false },
		{ id: '8', label: 'old', createdAt: '2025-01-01T00:00:00Z', revoked: true }
	],
	passkeys: [
		{ id: '3', createdAt: '2026-02-01T00:00:00Z', lastUsedAt: '2026-03-01T00:00:00Z' },
		{ id: '4', createdAt: '2026-02-02T00:00:00Z', lastUsedAt: null }
	]
};
const EMPTY = { tokens: [], passkeys: [] };
const SECRET = 'fleet_s3cr3t-value-xyz';

function deferred() {
	const calls: { url: string; settle: (r: Reply) => void }[] = [];
	const fn: FetchFn = (input) =>
		new Promise<Response>((resolve) => {
			calls.push({ url: String(input), settle: (r) => resolve(new Response(JSON.stringify(r.body), { status: r.status })) });
		});
	const page = new AccountPage(fn, () => 'csrf-1', () => {}, () => '/account');
	return { page, calls };
}

const tick = () => new Promise<void>((r) => setTimeout(r, 0));

function harness(replies: Reply[], signedIn = true) {
	const csrf = signedIn ? 'csrf-1' : undefined;
	const calls: Request[] = [];
	const navigated: string[] = [];
	const page = new AccountPage(stub(replies, calls), () => csrf, (href) => navigated.push(href), () => '/account');
	return { page, calls, navigated };
}

async function expectMutation(req: Request | undefined, path: string, body: unknown) {
	expect(req?.method).toBe('POST');
	expect(new URL(req?.url ?? '').pathname).toBe(path);
	expect(req?.headers.get('content-type')).toBe('application/json');
	expect(req?.headers.get('x-csrf-token')).toBe('csrf-1');
	expect(req?.credentials).toBe('same-origin');
	expect(await req?.text()).toBe(JSON.stringify(body));
}

describe('loadAccount', () => {
	test('account_load_maps_tokens_and_passkeys', async () => {
		const calls: Request[] = [];
		const r = await loadAccount(stub([{ status: 200, body: ACCOUNT }], calls), '/account');
		expect(r).toEqual({
			kind: 'ok',
			account: {
				tokens: [
					{ id: '7', label: 'laptop', createdAt: '2026-01-01T00:00:00Z', status: 'done' },
					{ id: '8', label: 'old', createdAt: '2025-01-01T00:00:00Z', status: 'inactive' }
				],
				passkeys: [
					{ id: '3', name: 'Passkey 1', createdAt: '2026-02-01T00:00:00Z', lastUsedAt: '2026-03-01T00:00:00Z' },
					{ id: '4', name: 'Passkey 2', createdAt: '2026-02-02T00:00:00Z', lastUsedAt: 'Never' }
				]
			}
		});
		expect(new URL(calls[0]?.url ?? '').pathname).toBe(ACCOUNT_PATH);
		expect(calls[0]?.method).toBe('GET');
		expect(calls[0]?.cache).toBe('no-store');
	});

	test('account_load_empty_lists', async () => {
		expect(await loadAccount(stub([{ status: 200, body: EMPTY }], []), '/account')).toEqual({ kind: 'ok', account: { tokens: [], passkeys: [] } });
	});

	test('account_load_401_redirects_to_login', async () => {
		expect(await loadAccount(stub([{ status: 401, body: { error: 'unauthenticated' } }], []), '/account')).toEqual({
			kind: 'signed-out',
			href: '/login?next=%2Faccount'
		});
	});

	test('account_load_error_statuses', async () => {
		for (const [status, want] of [[503, 503], [403, 403], [404, 404], [500, 500], [418, 500]] as const) {
			expect(await loadAccount(stub([{ status, body: { error: 'x', message: 'm' } }], []), '/account')).toEqual({ kind: 'error', status: want });
		}
	});

	test('account_load_bad_shape_is_500', async () => {
		for (const body of [{ tokens: [{ id: 7 }], passkeys: [] }, { tokens: [] }, 'nope', { tokens: [], passkeys: [{ id: '1', createdAt: 'x', lastUsedAt: 3 }] }]) {
			expect(await loadAccount(stub([{ status: 200, body }], []), '/account')).toEqual({ kind: 'error', status: 500 });
		}
	});
});

describe('parseLabel', () => {
	test('label_trimmed_and_counted_in_chars', () => {
		expect(parseLabel('  ci  ')).toBe('ci');
		expect(parseLabel('😀'.repeat(MAX_LABEL))).toBe('😀'.repeat(MAX_LABEL));
		expect(parseLabel('a'.repeat(MAX_LABEL))).toBe('a'.repeat(MAX_LABEL));
	});

	test('label_rejects_empty_long_and_hostile', () => {
		for (const bad of ['', '   ', 'a'.repeat(MAX_LABEL + 1), '😀'.repeat(MAX_LABEL + 1), 'a\nb', 'a‮b', 'a\u0000b']) {
			expect(parseLabel(bad), JSON.stringify(bad)).toBeUndefined();
		}
	});

	test('account_id_shape', () => {
		expect(isI64Id('1')).toBe(true);
		expect(isI64Id('9223372036854775807')).toBe(true);
		for (const bad of ['0', '01', '-1', '9223372036854775808', '1a', '', '1/../x']) expect(isI64Id(bad), bad).toBe(false);
	});
});

describe('AccountPage', () => {
	const stores: Record<string, ReturnType<typeof vi.fn>> = {};
	beforeEach(() => {
		for (const name of ['localStorage', 'sessionStorage']) {
			const setItem = vi.fn();
			stores[name] = setItem;
			vi.stubGlobal(name, { setItem, getItem: vi.fn(), removeItem: vi.fn(), clear: vi.fn(), key: vi.fn(), length: 0 });
		}
	});
	afterEach(() => {
		vi.unstubAllGlobals();
		vi.restoreAllMocks();
	});

	test('account_page_load_sets_account', async () => {
		const { page } = harness([{ status: 200, body: ACCOUNT }]);
		await page.load();
		expect(page.account?.tokens).toHaveLength(2);
		expect(page.loadError).toBeUndefined();
	});

	test('account_page_load_401_navigates_to_login', async () => {
		const { page, navigated } = harness([{ status: 401, body: { error: 'unauthenticated' } }]);
		await page.load();
		expect(navigated).toEqual(['/login?next=%2Faccount']);
	});

	test('account_page_load_503_sets_error', async () => {
		const { page } = harness([{ status: 503, body: { error: 'unavailable', message: 'x' } }]);
		await page.load();
		expect(page.loadError).toBe(503);
	});

	test('create_token_sends_headers_and_shows_secret_once', async () => {
		const logs = [vi.spyOn(console, 'log'), vi.spyOn(console, 'info'), vi.spyOn(console, 'warn'), vi.spyOn(console, 'error'), vi.spyOn(console, 'debug')];
		const { page, calls } = harness([
			{ status: 200, body: { label: 'ci', secret: SECRET } },
			{ status: 200, body: ACCOUNT }
		]);
		await page.create('  ci ');
		await expectMutation(calls[0], '/api/tokens', { label: 'ci' });
		expect(new URL(calls[1]?.url ?? '').pathname).toBe(ACCOUNT_PATH);
		expect(page.created).toEqual({ label: 'ci', secret: SECRET });
		page.dismissToken();
		expect(page.created).toBeUndefined();
		expect(JSON.stringify({ account: page.account, loadError: page.loadError, pending: page.pending, errors: page.errors, created: page.created, device: page.device })).not.toContain(SECRET);
		for (const s of Object.values(stores)) expect(s).not.toHaveBeenCalled();
		for (const l of logs) expect(l).not.toHaveBeenCalled();
		expect(calls.map((c) => c.url).join(' ')).not.toContain(SECRET);
	});

	test('create_token_keeps_secret_and_account_when_reload_fails', async () => {
		const { page } = harness([
			{ status: 200, body: ACCOUNT },
			{ status: 200, body: { label: 'ci', secret: SECRET } },
			{ status: 503, body: { error: 'unavailable' } }
		]);
		await page.load();
		expect(await page.create('ci')).toBe(true);
		expect(page.loadError).toBeUndefined();
		expect(page.account?.tokens).toHaveLength(2);
		expect(page.created).toEqual({ label: 'ci', secret: SECRET });
		expect(page.reloadFailed).toBe(true);
	});

	test('device_code_survives_failed_reload_after_revoke', async () => {
		const { page } = harness([
			{ status: 200, body: ACCOUNT },
			{ status: 200, body: { url: 'https://fleet.test/enroll/abc', minutes: 10 } },
			{ status: 200, body: { revoked: true } },
			{ status: 500, body: { error: 'internal' } },
			{ status: 200, body: EMPTY }
		]);
		await page.load();
		await page.deviceCode();
		await page.revoke('7');
		expect(page.loadError).toBeUndefined();
		expect(page.device?.url).toBe('https://fleet.test/enroll/abc');
		expect(page.reloadFailed).toBe(true);
		await page.load();
		expect(page.reloadFailed).toBe(false);
	});

	test('pending_tracks_each_write_by_key', async () => {
		const { page, calls } = deferred();
		const revoke = page.revoke('7');
		const device = page.deviceCode();
		expect([...page.pending].sort()).toEqual(['device', 'revoke-7']);
		calls[1]?.settle({ status: 200, body: { url: 'https://fleet.test/enroll/abc', minutes: 10 } });
		await device;
		expect([...page.pending]).toEqual(['revoke-7']);
		calls[0]?.settle({ status: 200, body: { revoked: true } });
		await tick();
		expect(page.pending.size).toBe(0);
		calls[2]?.settle({ status: 200, body: EMPTY });
		await revoke;
	});

	test('post_write_reloads_apply_only_the_newest', async () => {
		const { page, calls } = deferred();
		const a = page.revoke('7');
		const b = page.revoke('8');
		calls[0]?.settle({ status: 200, body: { revoked: true } });
		calls[1]?.settle({ status: 200, body: { revoked: true } });
		await tick();
		expect(calls.map((c) => new URL(c.url, 'http://s4.test').pathname)).toEqual(['/api/tokens/7/revoke', '/api/tokens/8/revoke', ACCOUNT_PATH, ACCOUNT_PATH]);
		calls[3]?.settle({ status: 200, body: EMPTY });
		await b;
		calls[2]?.settle({ status: 200, body: ACCOUNT });
		await a;
		expect(page.account).toEqual({ tokens: [], passkeys: [] });
	});

	test('create_token_bad_label_sends_nothing', async () => {
		const { page, calls } = harness([]);
		await page.create('a'.repeat(MAX_LABEL + 1));
		expect(calls).toHaveLength(0);
		expect(page.errors.create).toBe(LABEL_BAD);
	});

	test('create_token_server_error_shows_message', async () => {
		const { page } = harness([{ status: 400, body: { error: 'bad request', message: 'Label is too long or empty' } }]);
		await page.create('ci');
		expect(page.errors.create).toBe('Label is too long or empty');
		expect(page.created).toBeUndefined();
	});

	test('create_token_hostile_server_message_falls_back', async () => {
		const { page } = harness([{ status: 500, body: { error: 'internal', message: 'a‮b' } }]);
		await page.create('ci');
		expect(page.errors.create).toBe('Could not create the token');
	});

	test('revoke_sends_empty_object_and_reloads', async () => {
		const { page, calls } = harness([
			{ status: 200, body: { revoked: true } },
			{ status: 200, body: EMPTY }
		]);
		await page.revoke('7');
		await expectMutation(calls[0], '/api/tokens/7/revoke', {});
		expect(page.account).toEqual({ tokens: [], passkeys: [] });
		expect(page.errors.revoke).toBeUndefined();
	});

	test('revoke_bad_id_sends_nothing', async () => {
		const { page, calls } = harness([]);
		await page.revoke('../x');
		expect(calls).toHaveLength(0);
		expect(page.errors.revoke).toBe('Could not revoke the token');
	});

	test('delete_passkey_success_reloads', async () => {
		const { page, calls } = harness([
			{ status: 200, body: { deleted: true } },
			{ status: 200, body: ACCOUNT }
		]);
		await page.deletePasskey('3');
		await expectMutation(calls[0], '/api/passkeys/3/delete', {});
		expect(page.errors.passkey).toBeUndefined();
		expect(page.account?.passkeys).toHaveLength(2);
	});

	test('delete_only_passkey_shows_server_message', async () => {
		const { page, calls } = harness([{ status: 500, body: { error: 'internal', message: 'You cannot delete your only passkey.' } }]);
		await page.deletePasskey('3');
		expect(calls).toHaveLength(1);
		expect(page.errors.passkey).toBe('You cannot delete your only passkey.');
	});

	test('device_code_shows_url_and_minutes', async () => {
		const { page, calls } = harness([{ status: 200, body: { url: 'https://fleet.test/enroll/abc', minutes: 10 } }]);
		await page.deviceCode();
		await expectMutation(calls[0], '/api/device-codes', {});
		expect(page.device).toEqual({ url: 'https://fleet.test/enroll/abc', minutes: 10 });
		page.dismissDevice();
		expect(page.device).toBeUndefined();
	});

	test('device_code_bad_reply_shows_fallback', async () => {
		const { page } = harness([{ status: 200, body: { url: 5 } }]);
		await page.deviceCode();
		expect(page.device).toBeUndefined();
		expect(page.errors.device).toBe('Could not create a device code');
	});

	test('mutation_401_navigates_to_login', async () => {
		const { page, navigated } = harness([{ status: 401, body: { error: 'unauthenticated' } }]);
		await page.revoke('7');
		expect(navigated).toEqual(['/login?next=%2Faccount']);
	});

	test('mutation_without_csrf_sends_nothing', async () => {
		const { page, calls } = harness([], false);
		await page.deviceCode();
		expect(calls).toHaveLength(0);
		expect(page.errors.device).toBe('Could not create a device code');
	});

	test('network_failure_shows_fallback', async () => {
		const calls: Request[] = [];
		const page = new AccountPage(() => Promise.reject(new TypeError('net')), () => 'csrf-1', () => undefined, () => '/account');
		await page.deletePasskey('3');
		expect(calls).toHaveLength(0);
		expect(page.errors.passkey).toBe('Could not delete the passkey');
	});
});

describe('account display', () => {
	test('account_token_label_reads_active_or_revoked', () => {
		expect(tokenLabel('done')).toBe('Active');
		expect(tokenLabel('inactive')).toBe('Revoked');
	});

	test('account_display_date_formats_iso_and_keeps_bad_input', () => {
		expect(displayDate('2026-01-02T03:04:05Z')).toBe('2026-01-02 03:04 UTC');
		expect(displayDate('2026-01-02T03:04:05.678+02:00')).toBe('2026-01-02 01:04 UTC');
		expect(displayDate('not a date')).toBe('not a date');
		expect(displayDate('')).toBe('');
	});
});
