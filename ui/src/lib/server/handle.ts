import type { Handle } from '@sveltejs/kit/hooks';
import { isProxied, proxyRequest } from './proxy.js';
import { SESSION_COOKIE, type SessionClient } from './session.js';

/** Header a client-side mutating fetch must carry. */
export const CSRF_REQUEST_HEADER = 'x-csrf-token';

const MUTATING = new Set(['POST', 'PUT', 'PATCH', 'DELETE']);

const FORM_TYPES = ['application/x-www-form-urlencoded', 'multipart/form-data', 'text/plain'];

/**
 * Passkey ceremonies that run before a session exists, so the page has no
 * CSRF token to send. fleet-server checks each ceremony's own state.
 */
const PRE_SESSION_PATHS: ReadonlySet<string> = new Set([
	'/passkey/login/start',
	'/passkey/login/finish',
	'/passkey/setup/start',
	'/passkey/setup/finish',
	'/passkey/enroll/start',
	'/passkey/enroll/finish'
]);

function isFormRequest(request: Request): boolean {
	const type = (request.headers.get('content-type') ?? '').split(';')[0]?.trim().toLowerCase() ?? '';
	return FORM_TYPES.includes(type);
}

function needsCsrfHeader(request: Request, pathname: string): boolean {
	return (
		MUTATING.has(request.method) &&
		!isFormRequest(request) &&
		!PRE_SESSION_PATHS.has(pathname) &&
		!request.headers.has(CSRF_REQUEST_HEADER)
	);
}

/** Dependencies of {@link createHandle}, injected so tests use fakes. */
export interface HandleDeps {
	readonly sessions: SessionClient;
	readonly webUpstream: URL;
	readonly origin: URL;
}

/**
 * Builds the SvelteKit `handle` hook.
 *
 * Order: reject mutating non-form requests without `x-csrf-token` (the
 * pre-session passkey ceremonies excepted), proxy unported and passkey paths
 * to fleet-server, resolve the session into `event.locals`, then mark HTML
 * responses, and a signed-in user's data and action responses, `no-store`.
 * The hook never sets the session cookie.
 */
export function createHandle(deps: HandleDeps): Handle {
	return async ({ event, resolve }) => {
		const { request } = event;
		if (needsCsrfHeader(request, event.url.pathname)) {
			return new Response('Forbidden', { status: 403 });
		}
		if (isProxied(event.url.pathname)) {
			return proxyRequest(request, deps.webUpstream, {
				origin: deps.origin,
				clientAddress: event.getClientAddress()
			});
		}
		event.locals.session = { kind: 'signed-out' };
		const sessionId = event.cookies.get(SESSION_COOKIE);
		if (sessionId !== undefined && sessionId !== '') {
			const lookup = await deps.sessions.getSession(sessionId);
			event.locals.session = lookup.kind === 'signed-in' ? { ...lookup, id: sessionId } : lookup;
		}
		const response = await resolve(event);
		const html = (response.headers.get('content-type') ?? '').startsWith('text/html');
		const personal =
			event.locals.session.kind === 'signed-in' &&
			(event.url.pathname.endsWith('/__data.json') || MUTATING.has(request.method));
		if (html || personal) response.headers.set('cache-control', 'no-store');
		return response;
	};
}
