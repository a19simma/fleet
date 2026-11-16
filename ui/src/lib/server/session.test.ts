import { Code, ConnectError, type ConnectRouter } from '@connectrpc/connect';
import { connectNodeAdapter } from '@connectrpc/connect-node';
import { createServer, type Http2Server } from 'node:http2';
import type { AddressInfo } from 'node:net';
import { afterEach, describe, expect, it } from 'vitest';
import { FleetSession } from '#lib/gen/fleet/v1/fleet_pb.js';
import { CLIENT_HEADER, SESSION_HEADER, clientIdentityInterceptor } from './grpc.js';
import { grpcSessionClient } from './session.js';

let server: Http2Server | undefined;

const identity = clientIdentityInterceptor(() => 'client-tok');

async function serve(routes: (router: ConnectRouter) => void): Promise<URL> {
	const s = createServer(connectNodeAdapter({ routes, grpc: true, connect: false, grpcWeb: false }));
	server = s;
	await new Promise<void>((resolve) => s.listen(0, '127.0.0.1', resolve));
	const { port } = s.address() as AddressInfo;
	return new URL(`http://127.0.0.1:${port}`);
}

afterEach(async () => {
	const s = server;
	server = undefined;
	if (s !== undefined) await new Promise<void>((resolve) => s.close(() => resolve()));
});

describe('grpcSessionClient', () => {
	it('resolves a session over h2c and forwards the session id', async () => {
		let seen: string | null = null;
		let client: string | null = null;
		const url = await serve((r) =>
			r.service(FleetSession, {
				getSession: (_req, ctx) => {
					seen = ctx.requestHeader.get(SESSION_HEADER);
					client = ctx.requestHeader.get(CLIENT_HEADER);
					return { userId: 7n, username: 'ada', isAdmin: true, csrf: 'tok' };
				}
			})
		);
		const out = await grpcSessionClient(url, identity).getSession('sid-1');
		expect(seen).toBe('sid-1');
		expect(client).toBe('client-tok');
		expect(out).toEqual({
			kind: 'signed-in',
			user: { userId: 7n, username: 'ada', isAdmin: true },
			csrfToken: 'tok'
		});
	});

	it('maps Unauthenticated to signed-out', async () => {
		const url = await serve((r) =>
			r.service(FleetSession, {
				getSession: () => {
					throw new ConnectError('no', Code.Unauthenticated);
				}
			})
		);
		expect(await grpcSessionClient(url, identity).getSession('x')).toEqual({ kind: 'signed-out' });
	});

	it('maps Internal to unavailable', async () => {
		const url = await serve((r) =>
			r.service(FleetSession, {
				getSession: () => {
					throw new ConnectError('boom', Code.Internal);
				}
			})
		);
		expect(await grpcSessionClient(url, identity).getSession('x')).toEqual({ kind: 'unavailable' });
	});

	it('probe is ready when the server answers Unimplemented', async () => {
		const url = await serve(() => undefined);
		expect(await grpcSessionClient(url, identity).probe()).toBe(true);
	});

	it('probe is not ready when the client token cannot be read', async () => {
		const url = await serve(() => undefined);
		const broken = clientIdentityInterceptor(() => {
			throw new Error('gone');
		});
		expect(await grpcSessionClient(url, broken).probe()).toBe(false);
	});

	it('probe is not ready when nothing listens', async () => {
		const url = await serve(() => undefined);
		const s = server;
		server = undefined;
		if (s !== undefined) await new Promise<void>((resolve) => s.close(() => resolve()));
		expect(await grpcSessionClient(url, identity).probe()).toBe(false);
	});
});
