import type { Handle } from '@sveltejs/kit/hooks';
import { isProxied, proxyRequest } from './proxy.js';
import type { Rpc } from './rpc.js';
import { SESSION_COOKIE, type SessionClient } from './session.js';

/** Header a client-side mutating fetch must carry. */
export const CSRF_REQUEST_HEADER = 'x-csrf-token';

const MUTATING = new Set(['POST', 'PUT', 'PATCH', 'DELETE']);

const FORM_TYPES = ['application/x-www-form-urlencoded', 'multipart/form-data', 'text/plain'];

function isFormRequest(request: Request): boolean {
	const type = (request.headers.get('content-type') ?? '').split(';')[0]?.trim().toLowerCase() ?? '';
	return FORM_TYPES.includes(type);
}

/** Dependencies of {@link createHandle}, injected so tests use fakes. */
export interface HandleDeps {
	readonly sessions: SessionClient;
	readonly webUpstream: URL;
	readonly rpcFor: (sessionId: string) => Rpc;
}

/**
 * Builds the SvelteKit `handle` hook.
 *
 * Order: proxy unported and passkey paths to fleet-server, reject mutating
 * non-form requests without `x-csrf-token`, resolve the session into
 * `event.locals`, then mark HTML responses `no-store`. The hook never sets the
 * session cookie.
 */
export function createHandle(deps: HandleDeps): Handle {
	return async ({ event, resolve }) => {
		if (isProxied(event.url.pathname)) {
			return proxyRequest(event.request, deps.webUpstream);
		}
		const { request } = event;
		if (
			MUTATING.has(request.method) &&
			!isFormRequest(request) &&
			!request.headers.has(CSRF_REQUEST_HEADER)
		) {
			return new Response('Forbidden', { status: 403 });
		}
		event.locals.session = { kind: 'signed-out' };
		const sessionId = event.cookies.get(SESSION_COOKIE);
		if (sessionId !== undefined && sessionId !== '') {
			const lookup = await deps.sessions.getSession(sessionId);
			event.locals.session =
				lookup.kind === 'signed-in'
					? {
							kind: 'signed-in',
							id: sessionId,
							user: lookup.user,
							csrfToken: lookup.csrfToken,
							rpc: deps.rpcFor(sessionId)
						}
					: lookup;
		}
		const response = await resolve(event);
		if ((response.headers.get('content-type') ?? '').startsWith('text/html')) {
			response.headers.set('cache-control', 'no-store');
		}
		return response;
	};
}
