import { createServer, type IncomingHttpHeaders, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import type { RequestEvent } from '@sveltejs/kit';
import { afterEach, describe, expect, it } from 'vitest';
import { createHandle } from './handle.js';
import { currentTraceparent } from './telemetry/context.js';
import type { SessionClient, SessionLookup } from './session.js';
import { testEvent } from './testing.js';

function fakeSessions(result: SessionLookup, calls: string[] = []): SessionClient {
	return {
		getSession: (id) => {
			calls.push(id);
			return Promise.resolve(result);
		},
		probe: () => Promise.resolve(true)
	};
}

const user = { userId: 1n, username: 'ada', isAdmin: false };
const signedInLookup: SessionLookup = { kind: 'signed-in', user, csrfToken: 'c' };
const origin = new URL('https://fleet.example');
const html = () => Promise.resolve(new Response('<p>x</p>', { headers: { 'content-type': 'text/html' } }));
const json = () => Promise.resolve(new Response('{}', { headers: { 'content-type': 'application/json' } }));

let server: Server | undefined;
const seen: { method: string; url: string; headers: IncomingHttpHeaders }[] = [];

async function upstream(): Promise<URL> {
	const s = createServer((req, res) => {
		seen.push({ method: req.method ?? '', url: req.url ?? '', headers: req.headers });
		res.end('upstream');
	});
	server = s;
	await new Promise<void>((resolve) => s.listen(0, '127.0.0.1', resolve));
	return new URL(`http://127.0.0.1:${(s.address() as AddressInfo).port}`);
}

afterEach(async () => {
	seen.length = 0;
	const s = server;
	server = undefined;
	if (s !== undefined) {
		s.closeAllConnections();
		await new Promise<void>((resolve) => s.close(() => resolve()));
	}
});

const jsonPost = (headers: Record<string, string> = {}): RequestInit => ({
	method: 'POST',
	headers: { 'content-type': 'application/json', ...headers },
	body: '{}'
});

describe('createHandle', () => {
	it('rejects a JSON POST without x-csrf-token', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
		let resolved = false;
		const res = await handle({
			event: testEvent('/', { init: jsonPost() }),
			resolve: () => {
				resolved = true;
				return html();
			}
		});
		expect(res.status).toBe(403);
		expect(resolved).toBe(false);
	});

	it.each(['/passkey/add/start', '/passkey/add/finish', '/work', '/jobs/new'])(
		'rejects a proxied JSON POST to %s without x-csrf-token before upstream sees it',
		async (path) => {
			const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
			const res = await handle({ event: testEvent(path, { init: jsonPost() }), resolve: html });
			expect(res.status).toBe(403);
			expect(seen).toEqual([]);
		}
	);

	it.each([
		'/passkey/login/start',
		'/passkey/login/finish',
		'/passkey/setup/start',
		'/passkey/setup/finish',
		'/passkey/enroll/start',
		'/passkey/enroll/finish'
	])('proxies the pre-session ceremony POST %s without x-csrf-token', async (path) => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
		const res = await handle({ event: testEvent(path, { init: jsonPost() }), resolve: html });
		expect(res.status).toBe(200);
		expect(seen.map((s) => s.url)).toEqual([path]);
	});

	it('proxies a passkey add POST that carries x-csrf-token', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
		const res = await handle({
			event: testEvent('/passkey/add/start', { init: jsonPost({ 'x-csrf-token': 't' }) }),
			resolve: html
		});
		expect(res.status).toBe(200);
		expect(seen[0]?.headers['x-csrf-token']).toBe('t');
	});

	it('forwards the peer address and configured origin, not client claims', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
		await handle({
			event: testEvent('/work', {
				init: { headers: { 'x-forwarded-for': '6.6.6.6', 'x-forwarded-host': 'evil.example' } },
				clientAddress: '198.51.100.4'
			}),
			resolve: html
		});
		expect(seen[0]?.headers['x-forwarded-for']).toBe('198.51.100.4');
		expect(seen[0]?.headers['x-forwarded-host']).toBe('fleet.example');
		expect(seen[0]?.headers['x-forwarded-proto']).toBe('https');
	});

	it('lets a JSON POST with x-csrf-token through', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
		const res = await handle({ event: testEvent('/', { init: jsonPost({ 'x-csrf-token': 't' }) }), resolve: html });
		expect(res.status).toBe(200);
	});

	it('lets a form POST through without the header', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
		const res = await handle({
			event: testEvent('/', {
				init: { method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded' }, body: 'a=1' }
			}),
			resolve: html
		});
		expect(res.status).toBe(200);
	});

	it('resolves the cookie into locals and marks HTML no-store', async () => {
		const calls: string[] = [];
		const handle = createHandle({ sessions: fakeSessions(signedInLookup, calls), webUpstream: await upstream(), origin });
		const ev = testEvent('/', { cookie: 'sid' });
		const res = await handle({ event: ev, resolve: html });
		expect(calls).toEqual(['sid']);
		expect(ev.locals.session).toEqual({ kind: 'signed-in', id: 'sid', user, csrfToken: 'c' });
		expect(res.headers.get('cache-control')).toBe('no-store');
		expect(res.headers.has('set-cookie')).toBe(false);
	});

	it.each<[string, RequestInit]>([
		['/jobs/__data.json', {}],
		['/account?/create', { method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded' }, body: 'a=1' }]
	])('marks signed-in %s no-store', async (path, init) => {
		const handle = createHandle({ sessions: fakeSessions(signedInLookup), webUpstream: await upstream(), origin });
		const res = await handle({ event: testEvent(path, { cookie: 'sid', init }), resolve: json });
		expect(res.headers.get('cache-control')).toBe('no-store');
	});

	it('leaves a signed-out data request cache headers alone', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
		const res = await handle({ event: testEvent('/login/__data.json'), resolve: json });
		expect(res.headers.has('cache-control')).toBe(false);
	});

	it('leaves a signed-in non-data GET alone', async () => {
		const handle = createHandle({ sessions: fakeSessions(signedInLookup), webUpstream: await upstream(), origin });
		const res = await handle({ event: testEvent('/healthz', { cookie: 'sid' }), resolve: json });
		expect(res.headers.has('cache-control')).toBe(false);
	});

	it('skips the lookup without a cookie and leaves non-HTML cache headers alone', async () => {
		const calls: string[] = [];
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }, calls), webUpstream: await upstream(), origin });
		const ev: RequestEvent = testEvent('/healthz');
		const res = await handle({ event: ev, resolve: () => Promise.resolve(new Response('ok')) });
		expect(calls).toEqual([]);
		expect(ev.locals.session).toEqual({ kind: 'signed-out' });
		expect(res.headers.has('cache-control')).toBe(false);
	});

	it('hands a valid traceparent to the request and drops a malformed one', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin });
		const good = `00-${'a'.repeat(32)}-${'b'.repeat(16)}-01`;
		const seenBy = async (value: string): Promise<string | undefined> => {
			let got: string | undefined;
			await handle({
				event: testEvent('/decisions', { init: { headers: { traceparent: value } } }),
				resolve: () => {
					got = currentTraceparent();
					return html();
				}
			});
			return got;
		};
		expect(await seenBy(good)).toBe(good);
		expect(await seenBy(`${good}-x`)).toBeUndefined();
		expect(await seenBy(`00-${'0'.repeat(32)}-${'b'.repeat(16)}-01`)).toBeUndefined();
	});

	it('skips the session lookup for the telemetry route', async () => {
		const calls: string[] = [];
		const handle = createHandle({ sessions: fakeSessions(signedInLookup, calls), webUpstream: await upstream(), origin });
		const res = await handle({
			event: testEvent('/telemetry', { init: { method: 'POST', body: '{}', headers: { 'content-type': 'text/plain' } }, cookie: 'sid' }),
			resolve: html
		});
		expect(res.status).toBe(200);
		expect(calls).toEqual([]);
		expect(seen).toEqual([]);
	});

	it('marks the page for telemetry only when the flag is set', async () => {
		const page = '<meta name="fleet-telemetry" content="0" />';
		const run = async (telemetry: boolean): Promise<string> => {
			const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }), webUpstream: await upstream(), origin, telemetry });
			let out = '';
			await handle({
				event: testEvent('/decisions'),
				resolve: (_event, opts) => {
					out = opts?.transformPageChunk?.({ html: page, done: true }) as string;
					return html();
				}
			});
			return out;
		};
		expect(await run(true)).toContain('content="1"');
		expect(await run(false)).toContain('content="0"');
	});
});
