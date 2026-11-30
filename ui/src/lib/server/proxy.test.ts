import { createServer, type Server, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterEach, describe, expect, it } from 'vitest';
import { isProxied, MAX_PROXY_PATH, proxyRequest, type ProxyContext } from './proxy.js';

const opts: ProxyContext = { origin: new URL('https://fleet.example'), clientAddress: '203.0.113.9' };

let server: Server | undefined;
let release: (() => void) | undefined;

async function upstream(handler: (path: string, res: ServerResponse) => void): Promise<URL> {
	const s = createServer((req, res) => handler(req.url ?? '', res));
	server = s;
	await new Promise<void>((resolve) => s.listen(0, '127.0.0.1', resolve));
	const { port } = s.address() as AddressInfo;
	return new URL(`http://127.0.0.1:${port}`);
}

afterEach(async () => {
	release?.();
	release = undefined;
	const s = server;
	server = undefined;
	if (s !== undefined) {
		s.closeAllConnections();
		await new Promise<void>((resolve) => s.close(() => resolve()));
	}
});

describe('isProxied', () => {
	it.each([
		['/passkey/login/start', true],
		['/static/passkey.js', true],
		['/jobs/new', true],
		['/jobs/new/__data.json', true],
		['/logout', true],
		['/work', true],
		['/box-tokens', true],
		['/account/device-code', true],
		['/spike/csp', true],
		['/decisions', false],
		['/decisions/review', false],
		['/decisions/review/__data.json', false],
		['/decisions/d-1', false],
		['/decisions/d-1/state', false],
		['/decisions/d-1/x', true],
		['/manifest.webmanifest', false],
		['/service-worker.js', false],
		[`/asks/a-1/v/2/img/${'a'.repeat(64)}`, false],
		['/asks/a-1/v/2/img/short', true],
		['/telemetry', false],
		['/telemetry/x', true],
		['/jobs', false],
		['/jobs/__data.json', false],
		['/jobs/j-1', false],
		['/jobs/j-1/timing', false],
		['/jobs/j-1/timing/log', false],
		['/jobs/j-1/__data.json', false],
		['/boxes', false],
		['/boxes/__data.json', false],
		['/account', false],
		['/tokens', false],
		['/login', false],
		['/__data.json', false],
		['/jobs-other', true],
		['/', false],
		['/healthz', false],
		['/readyz', false],
		['/_app/immutable/x.js', false],
		['/jobs/j-1/shell/c-1/log', true],
		['/jobs/j-1/shell/c-1/log/__data.json', true],
		['/jobs/j-1/other', true],
		['/@vite/client', true],
		['/node_modules/x.js', true],
		['/src/app.css', true]
	])('%s -> %s', (path, expected) => {
		expect(isProxied(path)).toBe(expected);
	});
});

describe('proxyRequest', () => {
	it('passes two Set-Cookie values and a 303 Location unchanged', async () => {
		const url = await upstream((_path, res) => {
			res.writeHead(303, {
				location: '/jobs?x=1',
				'set-cookie': ['__Host-fleet_session=abc; Path=/; Secure; HttpOnly; SameSite=Strict', 'b=2; Path=/']
			});
			res.end();
		});
		const res = await proxyRequest(new Request('http://ui.test/passkey/login/finish', { method: 'POST', body: '{}' }), url, opts);
		expect(res.status).toBe(303);
		expect(res.headers.get('location')).toBe('/jobs?x=1');
		expect(res.headers.getSetCookie()).toEqual(['__Host-fleet_session=abc; Path=/; Secure; HttpOnly; SameSite=Strict', 'b=2; Path=/']);
	});

	it('streams a chunked body before upstream finishes', async () => {
		const gate = new Promise<void>((resolve) => {
			release = resolve;
		});
		const url = await upstream((_path, res) => {
			res.writeHead(200, { 'content-type': 'text/plain' });
			res.write('first;');
			void gate.then(() => res.end('second'));
		});
		const res = await proxyRequest(new Request('http://ui.test/jobs'), url, opts);
		const body = res.body;
		if (body === null) throw new Error('missing body');
		const reader = body.getReader();
		const decoder = new TextDecoder();
		const first = await reader.read();
		expect(decoder.decode(first.value)).toBe('first;');
		release?.();
		let rest = '';
		for (let chunk = await reader.read(); !chunk.done; chunk = await reader.read()) {
			rest += decoder.decode(chunk.value);
		}
		expect(rest).toBe('second');
	});

	it('asks upstream for an uncompressed body', async () => {
		let seen: string | undefined;
		const s = createServer((req, res) => {
			seen = req.headers['accept-encoding'];
			res.end();
		});
		server = s;
		await new Promise<void>((resolve) => s.listen(0, '127.0.0.1', resolve));
		const { port } = s.address() as AddressInfo;
		await proxyRequest(
			new Request('http://ui.test/jobs', { headers: { 'accept-encoding': 'gzip, br' } }),
			new URL(`http://127.0.0.1:${port}`),
			opts
		);
		expect(seen).toBe('identity');
	});

	it('forwards path, query and method', async () => {
		let seen = '';
		const url = await upstream((path, res) => {
			seen = path;
			res.end();
		});
		await proxyRequest(new Request('http://ui.test/jobs?state=open', { method: 'DELETE' }), url, opts);
		expect(seen).toBe('/jobs?state=open');
	});

	const long = `/${'a'.repeat(MAX_PROXY_PATH)}`;
	it.each([
		['//evil.example/x'],
		['/\\evil.example/x'],
		['/%2F%2Fevil.example/x'],
		['/%2f%2fevil.example/x'],
		['/%5Cevil.example/x'],
		['/..//evil.example/x'],
		['/http://evil.example/x'],
		['/x%0D%0ALocation:%20http://evil.example'],
		['/x%0Aevil'],
		['/x%C2%85evil'],
		['/x%E2%80%A8evil'],
		['/x%E2%80%A9evil'],
		['/x%00evil'],
		['/x\u2028evil'],
		[long],
		['//[::1]/x'],
		['//a@evil.example/x']
	])('refuses %s with 400 and no upstream request', async (path) => {
		let hits = 0;
		const url = await upstream((_p, res) => {
			hits++;
			res.end();
		});
		const res = await proxyRequest(new Request(`http://ui.test${path}`), url, opts);
		expect(res.status).toBe(400);
		expect(await res.text()).toBe('Bad request');
		expect(hits).toBe(0);
	});

	it('accepts a path just under the length cap', async () => {
		let seen = '';
		const url = await upstream((p, res) => {
			seen = p;
			res.end();
		});
		const ok = `/${'a'.repeat(MAX_PROXY_PATH - 1)}`;
		const res = await proxyRequest(new Request(`http://ui.test${ok}`), url, opts);
		expect(res.status).toBe(200);
		expect(seen).toBe(ok);
	});

	it('replaces client forwarding headers and drops headers named in Connection', async () => {
		let seen: Record<string, string | string[] | undefined> = {};
		const s = createServer((req, res) => {
			seen = req.headers;
			res.end();
		});
		server = s;
		await new Promise<void>((resolve) => s.listen(0, '127.0.0.1', resolve));
		const { port } = s.address() as AddressInfo;
		await proxyRequest(
			new Request('http://ui.test/work', {
				headers: {
					'x-forwarded-for': '6.6.6.6',
					'x-forwarded-host': 'evil.example',
					'x-forwarded-proto': 'http',
					forwarded: 'for=6.6.6.6',
					'x-real-ip': '6.6.6.6',
					connection: 'x-secret, keep-alive',
					'x-secret': 's',
					'x-kept': 'k'
				}
			}),
			new URL(`http://127.0.0.1:${port}`),
			opts
		);
		expect(seen['x-forwarded-for']).toBe('203.0.113.9');
		expect(seen['x-forwarded-host']).toBe('fleet.example');
		expect(seen['x-forwarded-proto']).toBe('https');
		expect(seen['forwarded']).toBeUndefined();
		expect(seen['x-real-ip']).toBeUndefined();
		expect(seen['x-secret']).toBeUndefined();
		expect(seen['x-kept']).toBe('k');
	});

	it('drops response headers named in Connection', async () => {
		const url = await upstream((_p, res) => {
			res.writeHead(200, { connection: 'x-internal', 'x-internal': '1', 'x-kept': 'k' });
			res.end();
		});
		const res = await proxyRequest(new Request('http://ui.test/work'), url, opts);
		expect(res.headers.has('x-internal')).toBe(false);
		expect(res.headers.get('x-kept')).toBe('k');
	});

	it('marks HTML no-store and adds frame-ancestors when upstream sent no CSP', async () => {
		const url = await upstream((_p, res) => {
			res.writeHead(200, { 'content-type': 'text/html; charset=utf-8', 'cache-control': 'max-age=60' });
			res.end('<p>x</p>');
		});
		const res = await proxyRequest(new Request('http://ui.test/work'), url, opts);
		expect(res.headers.get('cache-control')).toBe('no-store');
		expect(res.headers.get('content-security-policy')).toBe("frame-ancestors 'none'");
	});

	it('keeps an upstream CSP on HTML', async () => {
		const url = await upstream((_p, res) => {
			res.writeHead(200, { 'content-type': 'text/html', 'content-security-policy': "default-src 'self'" });
			res.end();
		});
		const res = await proxyRequest(new Request('http://ui.test/work'), url, opts);
		expect(res.headers.get('content-security-policy')).toBe("default-src 'self'");
		expect(res.headers.get('cache-control')).toBe('no-store');
	});

	it('leaves non-HTML cache headers alone', async () => {
		const url = await upstream((_p, res) => {
			res.writeHead(200, { 'content-type': 'text/javascript', 'cache-control': 'max-age=60' });
			res.end();
		});
		const res = await proxyRequest(new Request('http://ui.test/static/passkey.js'), url, opts);
		expect(res.headers.get('cache-control')).toBe('max-age=60');
		expect(res.headers.has('content-security-policy')).toBe(false);
	});

	it('answers 503 with a fixed message when upstream is unreachable', async () => {
		const s = createServer();
		await new Promise<void>((resolve) => s.listen(0, '127.0.0.1', resolve));
		const { port } = s.address() as AddressInfo;
		await new Promise<void>((resolve) => s.close(() => resolve()));
		const res = await proxyRequest(new Request('http://ui.test/work'), new URL(`http://127.0.0.1:${port}`), opts);
		expect(res.status).toBe(503);
		expect(await res.text()).toBe('Fleet server is unreachable. Try again.');
	});

	it('aborts the upstream request when the client goes away', async () => {
		let closed = false;
		const url = await upstream((_p, res) => {
			res.on('close', () => {
				closed = true;
			});
		});
		const ac = new AbortController();
		const pending = proxyRequest(new Request('http://ui.test/work', { signal: ac.signal }), url, opts);
		await new Promise((r) => setTimeout(r, 100));
		ac.abort();
		await pending.catch(() => undefined);
		await expect.poll(() => closed, { timeout: 5000 }).toBe(true);
	});
});
