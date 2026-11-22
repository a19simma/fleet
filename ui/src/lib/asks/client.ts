import { deserialize } from '$app/forms';
import type { Deliver, Fetcher } from './review.svelte.js';
import type { Ask } from './types.js';

const UNREACHABLE = 'Could not reach the server.';
const REFUSED = 'That answer was not accepted.';

/**
 * Whether `value` has the shape of an ask the server sent.
 *
 * The server validated the ask before sending it. This guard only protects the session from a malformed reply.
 */
function isAsk(value: unknown): value is Ask {
	if (typeof value !== 'object' || value === null) return false;
	const v = value as Record<string, unknown>;
	return typeof v['id'] === 'string' && (v['kind'] === 'decision' || v['kind'] === 'plan') && typeof v['version'] === 'number';
}

/** Sends outcomes through the review form action with the page's CSRF token. */
export function makeDeliver(csrf: string): Deliver {
	return async (ask, outcome) => {
		const body = new FormData();
		body.set('id', ask.id);
		body.set('csrf', csrf);
		body.set('version', String(ask.version));
		body.set('outcome', JSON.stringify(outcome));
		try {
			const res = await fetch('/decisions/review?/answer', {
				method: 'POST',
				body,
				keepalive: true,
				headers: { 'x-sveltekit-action': 'true' }
			});
			const result = deserialize(await res.text());
			if (result.type === 'success' && isAsk(result.data?.['ask'])) return { ok: true, ask: result.data['ask'] };
			if (result.type === 'failure' && typeof result.data?.['error'] === 'string') return { ok: false, error: result.data['error'] };
			return { ok: false, error: REFUSED };
		} catch {
			return { ok: false, error: UNREACHABLE };
		}
	};
}

/** Refetches one ask through the same-origin state route. */
export const fetchAsk: Fetcher = async (id) => {
	try {
		const res = await fetch(`/decisions/${encodeURIComponent(id)}/state`, { headers: { accept: 'application/json' } });
		if (!res.ok) return undefined;
		const body: unknown = await res.json();
		return isAsk(body) ? body : undefined;
	} catch {
		return undefined;
	}
};
