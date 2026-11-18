import { describe, expect, test } from 'vitest';
import { DEFAULT_NEXT, loginHref, safeNext } from './next.js';
import { SESSION_PATH, loadSession } from './session.js';

type FetchFn = typeof fetch;

function stub(status: number, body: unknown, calls: Request[] = []): FetchFn {
	return (input, init) => {
		calls.push(new Request(new URL(String(input), 'http://s4.test'), init));
		return Promise.resolve(new Response(typeof body === 'string' ? body : JSON.stringify(body), { status }));
	};
}

const GOOD = { user: { id: '7', name: 'alice', isAdmin: true }, csrf: 'tok-1' };

describe('loadSession', () => {
	test('session_signed_in_returns_user_admin_and_csrf', async () => {
		const calls: Request[] = [];
		const r = await loadSession(stub(200, GOOD, calls), '/jobs');
		expect(r).toEqual({ kind: 'signed-in', session: GOOD });
		expect(calls).toHaveLength(1);
		expect(new URL(calls[0]?.url ?? '').pathname).toBe(SESSION_PATH);
		expect(calls[0]?.method).toBe('GET');
		expect(calls[0]?.credentials).toBe('same-origin');
		expect(calls[0]?.cache).toBe('no-store');
	});

	test('session_401_redirects_to_login_with_encoded_next', async () => {
		const r = await loadSession(stub(401, ''), '/jobs/j-1?tab=log');
		expect(r).toEqual({ kind: 'signed-out', href: '/login?next=%2Fjobs%2Fj-1%3Ftab%3Dlog' });
	});

	test('session_401_with_hostile_path_falls_back_to_default_next', async () => {
		const r = await loadSession(stub(401, ''), '//evil.test/x');
		expect(r).toEqual({ kind: 'signed-out', href: `/login?next=${encodeURIComponent(DEFAULT_NEXT)}` });
	});

	test('session_503_is_unavailable', async () => {
		expect(await loadSession(stub(503, ''), '/jobs')).toEqual({ kind: 'error', status: 503 });
	});

	test('session_network_failure_is_unavailable', async () => {
		const fail: FetchFn = () => Promise.reject(new TypeError('network'));
		expect(await loadSession(fail, '/jobs')).toEqual({ kind: 'error', status: 503 });
	});

	test('session_other_status_is_500', async () => {
		for (const status of [400, 403, 404, 500, 502]) {
			expect(await loadSession(stub(status, GOOD), '/jobs')).toEqual({ kind: 'error', status: 500 });
		}
	});

	test('session_malformed_body_fails_closed_as_500', async () => {
		const bad: unknown[] = [
			'not json',
			null,
			[],
			{},
			{ user: GOOD.user },
			{ csrf: 'x' },
			{ user: { name: 'a', isAdmin: 'true' }, csrf: 'x' },
			{ user: { name: 1, isAdmin: false }, csrf: 'x' },
			{ user: { name: 'a', isAdmin: false }, csrf: '' },
			{ user: { name: 'a', isAdmin: false }, csrf: 7 },
			{ user: null, csrf: 'x' },
			{ user: { name: 'a', isAdmin: false }, csrf: 'x' },
			...['', '0', '07', '-1', '+1', '1.5', '1e3', ' 7', '7 ', '7\n', '\u0667', '9223372036854775808', 'x'].map((id) => ({
				user: { id, name: 'a', isAdmin: false },
				csrf: 'x'
			})),
			{ user: { id: 7, name: 'a', isAdmin: false }, csrf: 'x' }
		];
		for (const body of bad) {
			const text = typeof body === 'string' ? body : JSON.stringify(body);
			expect(await loadSession(stub(200, text), '/jobs'), text).toEqual({ kind: 'error', status: 500 });
		}
	});

	test('session_drops_unknown_fields', async () => {
		const r = await loadSession(stub(200, { ...GOOD, extra: 1, user: { ...GOOD.user, extra: 'u' } }), '/jobs');
		expect(r).toEqual({ kind: 'signed-in', session: GOOD });
	});

	test('session_abort_reports_aborted', async () => {
		const ctl = new AbortController();
		ctl.abort();
		const f: FetchFn = (_i, init) =>
			init?.signal?.aborted === true ? Promise.reject(new DOMException('a', 'AbortError')) : stub(200, GOOD)(_i, init);
		expect(await loadSession(f, '/jobs', ctl.signal)).toEqual({ kind: 'aborted' });
	});
});

describe('safeNext hostile input', () => {
	const refused: [string, string][] = [
		['empty', ''],
		['absolute https', 'https://evil.test/'],
		['absolute http', 'http://evil.test'],
		['protocol relative', '//evil.test'],
		['triple slash', '///evil.test'],
		['backslash', '/\\evil.test'],
		['leading backslash', '\\\\evil.test'],
		['javascript', 'javascript:alert(1)'],
		['javascript after slash-less', ' javascript:alert(1)'],
		['data url', 'data:text/html,x'],
		['relative', 'jobs'],
		['CR', '/jobs\rLocation: x'],
		['LF', '/jobs\nx'],
		['CRLF', '/jobs\r\nSet-Cookie: a=b'],
		['NEL', '/jobs\u0085x'],
		['U+2028', '/jobs x'],
		['tab', '/\t/evil.test'],
		['space', '/ /evil.test'],
		['NUL', '/jobs\u0000'],
		['bidi override', '/jobs‮'],
		['zero width', '/​/evil.test'],
		['encoded slash', '/%2Fevil.test'],
		['encoded slash upper', '/%2fevil.test'],
		['encoded backslash', '/%5Cevil.test'],
		['encoded CRLF', '/jobs%0D%0Ax'],
		['double encoded slash', '/%252Fevil.test'],
		['bad percent', '/jobs%E0%A4%A'],
		['login loop', '/login'],
		['login loop query', '/login?next=/jobs'],
		['over long', `/${'a'.repeat(2048)}`]
	];
	for (const [name, input] of refused) {
		test(`safe_next_refuses_${name.replaceAll(' ', '_')}`, () => {
			expect(safeNext(input)).toBe(DEFAULT_NEXT);
		});
	}

	const accepted = ['/jobs', '/jobs/j-1?tab=log', '/boxes#x', '/', '/loginx', `/${'a'.repeat(2047)}`, '/caf%C3%A9'];
	for (const input of accepted) {
		test(`safe_next_keeps_${input.slice(0, 20)}`, () => {
			expect(safeNext(input)).toBe(input);
		});
	}

	test('login_href_encodes_safe_next', () => {
		expect(loginHref('/jobs?a=1&b=2')).toBe('/login?next=%2Fjobs%3Fa%3D1%26b%3D2');
		expect(loginHref('https://evil.test')).toBe('/login?next=%2Fjobs');
	});
});
