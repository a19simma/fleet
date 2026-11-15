import { loginHref } from './session.js';

/** Outcome of one `GET` on a BFF read endpoint. */
export type GetResult =
	| { readonly kind: 'ok'; readonly body: unknown }
	| { readonly kind: 'signed-out'; readonly href: string }
	| { readonly kind: 'error'; readonly status: 403 | 404 | 500 | 503 }
	| { readonly kind: 'aborted' };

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
 * Reads JSON from `apiPath` for the page at `path` (pathname plus search).
 *
 * 401 becomes a sign-in redirect; 403, 404 and 503 keep their status; a network failure reads as
 * 503; any other status or a body that is not JSON reads as 500.
 */
export async function getJson(fetchFn: typeof fetch, apiPath: string, path: string, signal?: AbortSignal): Promise<GetResult> {
	let res: Response;
	try {
		res = await fetchFn(apiPath, {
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
	if (res.status === 403 || res.status === 404 || res.status === 503) return { kind: 'error', status: res.status };
	if (res.status !== 200) return { kind: 'error', status: 500 };
	try {
		return { kind: 'ok', body: await res.json() };
	} catch {
		return signal?.aborted === true ? { kind: 'aborted' } : { kind: 'error', status: 500 };
	}
}
