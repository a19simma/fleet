import { createRouterTransport } from '@connectrpc/connect';
import { createClient } from '@connectrpc/connect';
import { describe, expect, it } from 'vitest';
import { FleetSession } from '#lib/gen/fleet/v1/session_seam_pb.js';
import { CSRF_HEADER, SESSION_HEADER, credentialsInterceptor, type CallCredentials } from './grpc.js';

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
