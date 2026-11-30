import type { Handle } from '@sveltejs/kit/hooks';
import { isProxied, proxyRequest } from './proxy.js';
import { SESSION_COOKIE, type SessionClient } from './session.js';
import { withTraceparent } from './telemetry/context.js';
import { validTraceparent } from '#lib/telemetry/ids.js';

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
		MUTATING.has(request.method) && !isFormRequest(request) && !PRE_SESSION_PATHS.has(pathname) && !request.headers.has(CSRF_REQUEST_HEADER)
	);
}

/** Dependencies of {@link createHandle}, injected so tests use fakes. */
export interface HandleDeps {
	readonly sessions: SessionClient;
	readonly webUpstream: URL;
	readonly origin: URL;
	readonly telemetry?: boolean;
}

const TELEMETRY_PATH = '/telemetry';

const TELEMETRY_META_OFF = 'name="fleet-telemetry" content="0"';

const TELEMETRY_META_ON = 'name="fleet-telemetry" content="1"';

/**
 * Builds the SvelteKit `handle` hook.
 *
 * Order: reject mutating non-form requests without `x-csrf-token` (the
 * pre-session passkey ceremonies excepted), proxy unported and passkey paths
 * to fleet-server, resolve the session into `event.locals`, then mark HTML
 * responses, and a signed-in user's data and action responses, `no-store`.
 * The hook never sets the session cookie. A valid `traceparent` header stays
 * available to the gRPC calls of the request; anything else is dropped. The
 * telemetry route skips the session lookup, and HTML carries the telemetry
 * marker as 1 when `deps.telemetry` is set.
 */
export function createHandle(deps: HandleDeps): Handle {
	return ({ event, resolve }) =>
		withTraceparent(validTraceparent(event.request.headers.get('traceparent')), () => handleRequest(deps, event, resolve));
}

type Input = Parameters<Handle>[0];

async function handleRequest(deps: HandleDeps, event: Input['event'], resolve: Input['resolve']): Promise<Response> {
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
	const sessionId = event.url.pathname === TELEMETRY_PATH ? undefined : event.cookies.get(SESSION_COOKIE);
	if (sessionId !== undefined && sessionId !== '') {
		const lookup = await deps.sessions.getSession(sessionId);
		event.locals.session = lookup.kind === 'signed-in' ? { ...lookup, id: sessionId } : lookup;
	}
	const response = await resolve(event, {
		transformPageChunk: ({ html }) => (deps.telemetry === true ? html.replace(TELEMETRY_META_OFF, TELEMETRY_META_ON) : html)
	});
	const html = (response.headers.get('content-type') ?? '').startsWith('text/html');
	const personal =
		event.locals.session.kind === 'signed-in' && (event.url.pathname.endsWith('/__data.json') || MUTATING.has(request.method));
	if (html || personal) response.headers.set('cache-control', 'no-store');
	return response;
}
