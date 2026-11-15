import { localHref } from './console/index.js';

/** The BFF endpoint the shell reads the signed-in user from. */
export const SESSION_PATH = '/api/session';

/** Where `/login?next=` points when the requested path is unsafe. */
export const DEFAULT_NEXT = '/jobs';

/** Longest `next` path kept, in UTF-16 code units. */
export const MAX_NEXT_LENGTH = 2048;

const MAX_DECODE_ROUNDS = 4;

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
	| { readonly kind: 'error'; readonly status: 500 | 503 }
	| { readonly kind: 'aborted' };

function isRecord(v: unknown): v is Record<string, unknown> {
	return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function parseSession(v: unknown): Session | undefined {
	if (!isRecord(v) || !isRecord(v.user)) return undefined;
	const { name, isAdmin } = v.user;
	const { csrf } = v;
	if (typeof name !== 'string' || typeof isAdmin !== 'boolean') return undefined;
	if (typeof csrf !== 'string' || csrf === '') return undefined;
	return { user: { name, isAdmin }, csrf };
}

/**
 * `path` when it is a same-origin path safe to return to after sign-in, else {@link DEFAULT_NEXT}.
 *
 * Refuses absolute and protocol-relative URLs, backslashes, whitespace and control or bidi
 * characters, `/login` itself, and any of those hidden behind percent-encoding.
 */
export function safeNext(path: string): string {
	if (path.length > MAX_NEXT_LENGTH) return DEFAULT_NEXT;
	let current = path;
	for (let round = 0; round < MAX_DECODE_ROUNDS; round += 1) {
		const local = localHref(current);
		if (local === undefined || local.includes('\\')) return DEFAULT_NEXT;
		const route = local.split(/[?#]/u, 1)[0] ?? '';
		if (route === '/login' || route.startsWith('/login/')) return DEFAULT_NEXT;
		let decoded: string;
		try {
			decoded = decodeURIComponent(current);
		} catch {
			return DEFAULT_NEXT;
		}
		if (decoded === current) return path;
		current = decoded;
	}
	return DEFAULT_NEXT;
}

/** The sign-in page that returns to `path` afterwards. */
export function loginHref(path: string): string {
	return `/login?next=${encodeURIComponent(safeNext(path))}`;
}

/**
 * Reads the session for the page at `path` (pathname plus search).
 *
 * 401 becomes a sign-in redirect, 503 and network failure read as unavailable, any other
 * status or a body off the {@link Session} shape reads as 500.
 */
export async function loadSession(fetchFn: typeof fetch, path: string, signal?: AbortSignal): Promise<SessionResult> {
	let res: Response;
	try {
		res = await fetchFn(SESSION_PATH, {
			method: 'GET',
			credentials: 'same-origin',
			cache: 'no-store',
			headers: { accept: 'application/json' },
			signal
		});
	} catch {
		return signal?.aborted === true ? { kind: 'aborted' } : { kind: 'error', status: 503 };
	}
	if (res.status === 401) return { kind: 'signed-out', href: loginHref(path) };
	if (res.status === 503) return { kind: 'error', status: 503 };
	if (res.status !== 200) return { kind: 'error', status: 500 };
	let body: unknown;
	try {
		body = await res.json();
	} catch {
		return signal?.aborted === true ? { kind: 'aborted' } : { kind: 'error', status: 500 };
	}
	const session = parseSession(body);
	return session === undefined ? { kind: 'error', status: 500 } : { kind: 'signed-in', session };
}
