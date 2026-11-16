import { createRouterTransport } from '@connectrpc/connect';
import { createClient } from '@connectrpc/connect';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { Interceptor } from '@connectrpc/connect';
import { describe, expect, it, vi } from 'vitest';
import { FleetSession } from '#lib/gen/fleet/v1/fleet_pb.js';
import {
	CLIENT_HEADER,
	CLIENT_TOKEN_TTL_MS,
	CSRF_HEADER,
	SESSION_HEADER,
	clientIdentityInterceptor,
	credentialsInterceptor,
	readClientTokenFile,
	type CallCredentials
} from './grpc.js';

function identityClient(interceptors: Interceptor[], seen: Headers[]) {
	const transport = createRouterTransport(
		({ service }) => {
			service(FleetSession, {
				getSession: (_req, ctx) => {
					seen.push(new Headers(ctx.requestHeader));
					return {};
				}
			});
		},
		{ transport: { interceptors } }
	);
	return createClient(FleetSession, transport);
}

async function seenHeaders(credentials: CallCredentials): Promise<Headers> {
	let seen = new Headers();
	const transport = createRouterTransport(
		({ service }) => {
			service(FleetSession, {
				getSession: (_req, ctx) => {
					seen = new Headers(ctx.requestHeader);
					return {};
				}
			});
		},
		{ transport: { interceptors: [credentialsInterceptor(credentials)] } }
	);
	await createClient(FleetSession, transport).getSession({});
	return seen;
}

describe('credentialsInterceptor', () => {
	it('sends nothing for an anonymous call', async () => {
		const h = await seenHeaders({ kind: 'anonymous' });
		expect(h.has(SESSION_HEADER)).toBe(false);
		expect(h.has(CSRF_HEADER)).toBe(false);
	});

	it('sends only the session on a read', async () => {
		const h = await seenHeaders({ kind: 'read', session: 's1' });
		expect(h.get(SESSION_HEADER)).toBe('s1');
		expect(h.has(CSRF_HEADER)).toBe(false);
	});

	it('sends session and csrf on a mutation', async () => {
		const h = await seenHeaders({ kind: 'mutation', session: 's2', csrf: 'c2' });
		expect(h.get(SESSION_HEADER)).toBe('s2');
		expect(h.get(CSRF_HEADER)).toBe('c2');
	});
});

describe('clientIdentityInterceptor', () => {
	it('sets the client token on every call and never in authorization', async () => {
		const seen: Headers[] = [];
		const client = identityClient(
			[
				clientIdentityInterceptor(
					() => 'tok-a',
					() => 0
				)
			],
			seen
		);
		await client.getSession({});
		await client.getSession({});
		expect(seen.map((h) => h.get(CLIENT_HEADER))).toEqual(['tok-a', 'tok-a']);
		expect(seen.every((h) => !h.has('authorization'))).toBe(true);
	});

	it('serves the cache inside the window and rereads after it', async () => {
		let clock = 1000;
		let n = 0;
		const read = vi.fn(() => `tok-${String(++n)}`);
		const seen: Headers[] = [];
		const client = identityClient([clientIdentityInterceptor(read, () => clock)], seen);
		await client.getSession({});
		clock += CLIENT_TOKEN_TTL_MS - 1;
		await client.getSession({});
		clock += 1;
		await client.getSession({});
		expect(read).toHaveBeenCalledTimes(2);
		expect(seen.map((h) => h.get(CLIENT_HEADER))).toEqual(['tok-1', 'tok-1', 'tok-2']);
	});

	it('keeps the cached token when a reread fails and retries after another window', async () => {
		let clock = 0;
		let fail = false;
		const read = vi.fn(() => {
			if (fail) throw new Error('gone');
			return 'tok-a';
		});
		const seen: Headers[] = [];
		const client = identityClient([clientIdentityInterceptor(read, () => clock)], seen);
		await client.getSession({});
		fail = true;
		clock += CLIENT_TOKEN_TTL_MS;
		await client.getSession({});
		clock += 1;
		await client.getSession({});
		expect(read).toHaveBeenCalledTimes(2);
		clock += CLIENT_TOKEN_TTL_MS - 1;
		await client.getSession({});
		expect(read).toHaveBeenCalledTimes(3);
		expect(seen.map((h) => h.get(CLIENT_HEADER))).toEqual(['tok-a', 'tok-a', 'tok-a', 'tok-a']);
	});

	it('keeps the cached token when a reread is empty', async () => {
		let clock = 0;
		let token = 'tok-a';
		const seen: Headers[] = [];
		const client = identityClient(
			[
				clientIdentityInterceptor(
					() => token,
					() => clock
				)
			],
			seen
		);
		await client.getSession({});
		token = '  ';
		clock += CLIENT_TOKEN_TTL_MS;
		await client.getSession({});
		expect(seen.map((h) => h.get(CLIENT_HEADER))).toEqual(['tok-a', 'tok-a']);
	});

	it('fails the call when the token cannot be read', async () => {
		const seen: Headers[] = [];
		const client = identityClient(
			[
				clientIdentityInterceptor(
					() => {
						throw new Error('gone');
					},
					() => 0
				)
			],
			seen
		);
		await expect(client.getSession({})).rejects.toThrow();
		expect(seen).toHaveLength(0);
	});

	it('fails the call on an empty token', async () => {
		const seen: Headers[] = [];
		const client = identityClient(
			[
				clientIdentityInterceptor(
					() => '',
					() => 0
				)
			],
			seen
		);
		await expect(client.getSession({})).rejects.toThrow();
		expect(seen).toHaveLength(0);
	});

	it('never logs the token', async () => {
		const spies = (['log', 'info', 'warn', 'error', 'debug'] as const).map((m) => vi.spyOn(console, m).mockImplementation(() => undefined));
		const seen: Headers[] = [];
		const client = identityClient(
			[
				clientIdentityInterceptor(
					() => 'secret-tok',
					() => 0
				)
			],
			seen
		);
		await client.getSession({});
		const failing = identityClient(
			[
				clientIdentityInterceptor(
					() => ' ',
					() => 0
				)
			],
			seen
		);
		await failing.getSession({}).catch(() => undefined);
		for (const spy of spies) {
			expect(JSON.stringify(spy.mock.calls)).not.toContain('secret-tok');
			spy.mockRestore();
		}
	});
});

describe('readClientTokenFile', () => {
	const dir = mkdtempSync(join(tmpdir(), 'fleet-ui-token-'));

	it('reads and trims the token', () => {
		const path = join(dir, 'ok');
		writeFileSync(path, 'tok\n');
		expect(readClientTokenFile(path)).toBe('tok');
	});

	it('throws when the file is missing', () => {
		expect(() => readClientTokenFile(join(dir, 'missing'))).toThrow();
	});

	it('throws when the file is empty', () => {
		const path = join(dir, 'empty');
		writeFileSync(path, '\n');
		expect(() => readClientTokenFile(path)).toThrow('client token file is empty');
	});
});
