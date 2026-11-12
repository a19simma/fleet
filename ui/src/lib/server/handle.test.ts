import type { RequestEvent } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import { createHandle } from './handle.js';
import type { SessionClient, SessionLookup } from './session.js';
import { fakeRpc } from './testing.js';

const rpc = fakeRpc({});
const rpcFor = (): typeof rpc => rpc;

function fakeSessions(result: SessionLookup, calls: string[]): SessionClient {
	return {
		getSession: (id) => {
			calls.push(id);
			return Promise.resolve(result);
		},
		probe: () => Promise.resolve(true)
	};
}

function event(path: string, init: RequestInit = {}, cookie?: string): RequestEvent {
	const request = new Request(`http://ui.test${path}`, init);
	const locals = {} as App.Locals;
	return {
		request,
		url: new URL(request.url),
		locals,
		cookies: { get: (name: string) => (name === '__Host-fleet_session' ? cookie : undefined) }
	} as unknown as RequestEvent;
}

const html = () => Promise.resolve(new Response('<p>x</p>', { headers: { 'content-type': 'text/html' } }));
const webUpstream = new URL('http://127.0.0.1:1');

describe('createHandle', () => {
	it('rejects a JSON POST without x-csrf-token', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }, []), webUpstream, rpcFor });
		let resolved = false;
		const res = await handle({
			event: event('/', { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{}' }),
			resolve: () => {
				resolved = true;
				return html();
			}
		});
		expect(res.status).toBe(403);
		expect(resolved).toBe(false);
	});

	it('lets a JSON POST with x-csrf-token through', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }, []), webUpstream, rpcFor });
		const res = await handle({
			event: event('/', {
				method: 'POST',
				headers: { 'content-type': 'application/json', 'x-csrf-token': 't' },
				body: '{}'
			}),
			resolve: html
		});
		expect(res.status).toBe(200);
	});

	it('lets a form POST through without the header', async () => {
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }, []), webUpstream, rpcFor });
		const res = await handle({
			event: event('/', {
				method: 'POST',
				headers: { 'content-type': 'application/x-www-form-urlencoded' },
				body: 'a=1'
			}),
			resolve: html
		});
		expect(res.status).toBe(200);
	});

	it('resolves the cookie into locals and marks HTML no-store', async () => {
		const calls: string[] = [];
		const user = { userId: 1n, username: 'ada', isAdmin: false };
		const handle = createHandle({
			sessions: fakeSessions({ kind: 'signed-in', user, csrfToken: 'c' }, calls),
			webUpstream,
			rpcFor
		});
		const ev = event('/', {}, 'sid');
		const res = await handle({ event: ev, resolve: html });
		expect(calls).toEqual(['sid']);
		expect(ev.locals.session).toEqual({ kind: 'signed-in', id: 'sid', user, csrfToken: 'c', rpc });
		expect(res.headers.get('cache-control')).toBe('no-store');
		expect(res.headers.has('set-cookie')).toBe(false);
	});

	it('skips the lookup without a cookie and leaves non-HTML cache headers alone', async () => {
		const calls: string[] = [];
		const handle = createHandle({ sessions: fakeSessions({ kind: 'signed-out' }, calls), webUpstream, rpcFor });
		const ev = event('/healthz');
		const res = await handle({ event: ev, resolve: () => Promise.resolve(new Response('ok')) });
		expect(calls).toEqual([]);
		expect(ev.locals.session).toEqual({ kind: 'signed-out' });
		expect(res.headers.has('cache-control')).toBe(false);
	});
});
