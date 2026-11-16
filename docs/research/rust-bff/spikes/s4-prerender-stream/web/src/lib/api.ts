import { loginHref } from './next.js';

const MAX_I64 = 9_223_372_036_854_775_807n;

/** Statuses a page error carries. */
export type ErrorStatus = 403 | 404 | 500 | 503;

/** A page error with `status`. */
export interface HttpError<S extends ErrorStatus = ErrorStatus> {
	readonly kind: 'error';
	readonly status: S;
}

/** Outcome of one `GET` on a BFF read endpoint. */
export type GetResult =
	| { readonly kind: 'ok'; readonly body: unknown }
	| { readonly kind: 'signed-out'; readonly href: string }
	| HttpError
	| { readonly kind: 'aborted' };

/** Outcome of one request before its body is read. */
export type Sent =
	| { readonly kind: 'reply'; readonly res: Response }
	| { readonly kind: 'signed-out'; readonly href: string }
	| { readonly kind: 'unreachable' }
	| { readonly kind: 'aborted' };

/** The page error for `status`. */
export function httpError<S extends ErrorStatus>(status: S): HttpError<S> {
	return { kind: 'error', status };
}

/** True for a positive decimal i64 without leading zeros, the shape job, token and passkey ids take. */
export function isI64Id(id: string): boolean {
	return /^[1-9][0-9]{0,18}$/u.test(id) && BigInt(id) <= MAX_I64;
}

/** Narrows `v` to a plain object. */
export function isRecord(v: unknown): v is Record<string, unknown> {
	return typeof v === 'object' && v !== null && !Array.isArray(v);
}

/** True when `v` is a non-negative integer. */
export function isCount(v: unknown): v is number {
	return typeof v === 'number' && Number.isInteger(v) && v >= 0;
}

/** True when `v` is a string or null. */
export function isOptString(v: unknown): v is string | null {
	return v === null || typeof v === 'string';
}

/**
 * Sends `init` to `apiPath` same-origin and uncached for the page at `path`; `init` cannot change either.
 *
 * 401 becomes a sign-in redirect; a fetch that throws reads as aborted when `init.signal` fired,
 * else unreachable; any other status is a reply.
 */
export async function send(fetchFn: typeof fetch, apiPath: string, init: RequestInit, path: string): Promise<Sent> {
	let res: Response;
	try {
		res = await fetchFn(apiPath, { ...init, credentials: 'same-origin', cache: 'no-store' });
	} catch {
		return init.signal?.aborted === true ? { kind: 'aborted' } : { kind: 'unreachable' };
	}
	if (res.status === 401) return { kind: 'signed-out', href: loginHref(path) };
	return { kind: 'reply', res };
}

/**
 * Reads JSON from `apiPath` for the page at `path` (pathname plus search).
 *
 * 401 becomes a sign-in redirect; 403, 404 and 503 keep their status; a network failure reads as
 * 503; any other status or a body that is not JSON reads as 500.
 */
export async function getJson(fetchFn: typeof fetch, apiPath: string, path: string, signal?: AbortSignal): Promise<GetResult> {
	const sent = await send(fetchFn, apiPath, { method: 'GET', headers: { accept: 'application/json' }, signal }, path);
	if (sent.kind === 'unreachable') return httpError(503);
	if (sent.kind !== 'reply') return sent;
	const { res } = sent;
	if (res.status === 403 || res.status === 404 || res.status === 503) return httpError(res.status);
	if (res.status !== 200) return httpError(500);
	try {
		return { kind: 'ok', body: await res.json() };
	} catch {
		return signal?.aborted === true ? { kind: 'aborted' } : httpError(500);
	}
}
