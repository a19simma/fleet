import { buildInbox } from '#lib/asks/inbox.js';
import { requireSession } from '#lib/server/rpc.js';
import { askSource } from '#lib/server/asks/source.js';
import type { LayoutServerLoad } from './$types';

/** The signed-in user, CSRF token and pending ask count for the shell; signed out goes to `/login?next=`. */
export const load: LayoutServerLoad = async ({ locals, url }) => {
	const s = requireSession(locals, url);
	let pending: number | undefined;
	try {
		pending = buildInbox(await askSource().list({ user: s.user.username, session: s.id }), Date.now()).pending.length;
	} catch {
		pending = undefined;
	}
	return { user: { name: s.user.username, isAdmin: s.user.isAdmin }, csrf: s.csrfToken, pending };
};
