import { localHref } from './console/index.js';

/** Where `/login?next=` points when the requested path is unsafe. */
export const DEFAULT_NEXT = '/jobs';

/** Longest `next` path kept, in UTF-16 code units. */
export const MAX_NEXT_LENGTH = 2048;

const MAX_DECODE_ROUNDS = 4;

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
