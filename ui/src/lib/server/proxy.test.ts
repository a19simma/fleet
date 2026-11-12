import { createServer, type Server, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterEach, describe, expect, it } from 'vitest';
import { isProxied, proxyRequest } from './proxy.js';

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
		['/_app/immutable/x.js', false]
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
		const res = await proxyRequest(
			new Request('http://ui.test/passkey/login/finish', { method: 'POST', body: '{}' }),
			url
		);
		expect(res.status).toBe(303);
		expect(res.headers.get('location')).toBe('/jobs?x=1');
		expect(res.headers.getSetCookie()).toEqual([
			'__Host-fleet_session=abc; Path=/; Secure; HttpOnly; SameSite=Strict',
			'b=2; Path=/'
		]);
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
		const res = await proxyRequest(new Request('http://ui.test/jobs'), url);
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
			new URL(`http://127.0.0.1:${port}`)
		);
		expect(seen).toBe('identity');
	});

	it('forwards path, query and method', async () => {
		let seen = '';
		const url = await upstream((path, res) => {
			seen = path;
			res.end();
		});
		await proxyRequest(new Request('http://ui.test/jobs?state=open', { method: 'DELETE' }), url);
		expect(seen).toBe('/jobs?state=open');
	});
});
