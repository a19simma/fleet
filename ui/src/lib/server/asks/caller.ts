import { requireSession } from '#lib/server/rpc.js';
import type { Caller } from './source.js';

/** The caller for a signed-in request; signed out redirects to login. */
export function callerOf(locals: App.Locals, url: URL, csrf?: string): Caller {
	const s = requireSession(locals, url);
	return csrf === undefined ? { user: s.user.username, session: s.id } : { user: s.user.username, session: s.id, csrf };
}
