import { requireSession } from '#lib/server/rpc.js';
import type { LayoutServerLoad } from './$types';

/** The signed-in user and CSRF token for the shell; signed out goes to `/login?next=`. */
export const load: LayoutServerLoad = ({ locals, url }) => {
	const s = requireSession(locals, url);
	return { user: { name: s.user.username, isAdmin: s.user.isAdmin }, csrf: s.csrfToken };
};
