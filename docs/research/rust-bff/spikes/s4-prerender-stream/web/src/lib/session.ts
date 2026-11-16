import { getJson, httpError, isRecord, type HttpError } from './api.js';

/** The BFF endpoint the shell reads the signed-in user from. */
export const SESSION_PATH = '/api/session';

/** Context key under which the `(app)` layout shares a getter for the current {@link Session}. */
export const SESSION_CONTEXT = Symbol('session');

/**
 * Body of a 200 from `GET /api/session`, the shape fleet-ui's `(app)/+layout.server.ts` returns.
 *
 * Signed out is 401 and an unreachable fleet-server is 503; neither has a body the client reads.
 */
export interface Session {
	readonly user: { readonly name: string; readonly isAdmin: boolean };
	readonly csrf: string;
}

/** What the shell does after asking for the session. */
export type SessionResult =
	| { readonly kind: 'signed-in'; readonly session: Session }
	| { readonly kind: 'signed-out'; readonly href: string }
	| HttpError<500 | 503>
	| { readonly kind: 'aborted' };

function parseSession(v: unknown): Session | undefined {
	if (!isRecord(v) || !isRecord(v.user)) return undefined;
	const { name, isAdmin } = v.user;
	const { csrf } = v;
	if (typeof name !== 'string' || typeof isAdmin !== 'boolean') return undefined;
	if (typeof csrf !== 'string' || csrf === '') return undefined;
	return { user: { name, isAdmin }, csrf };
}

/**
 * Reads the session for the page at `path` (pathname plus search).
 *
 * 401 becomes a sign-in redirect, 503 and network failure read as unavailable, any other
 * status or a body off the {@link Session} shape reads as 500.
 */
export async function loadSession(fetchFn: typeof fetch, path: string, signal?: AbortSignal): Promise<SessionResult> {
	const r = await getJson(fetchFn, SESSION_PATH, path, signal);
	if (r.kind === 'error') return httpError(r.status === 503 ? 503 : 500);
	if (r.kind !== 'ok') return r;
	const session = parseSession(r.body);
	return session === undefined ? httpError(500) : { kind: 'signed-in', session };
}
