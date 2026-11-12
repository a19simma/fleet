import { error, redirect } from '@sveltejs/kit';
import { PAGE_MESSAGES } from '#lib/server/rpc.js';
import type { LayoutServerLoad } from './$types';

/** The signed-in user and CSRF token for the shell; signed out goes to `/login?next=`. */
export const load: LayoutServerLoad = ({ locals, url }) => {
	const s = locals.session;
	if (s.kind === 'unavailable') error(503, PAGE_MESSAGES[503]);
	if (s.kind === 'signed-out') {
		redirect(303, `/login?next=${encodeURIComponent(url.pathname + url.search)}`);
	}
	return { user: { name: s.user.username, isAdmin: s.user.isAdmin }, csrf: s.csrfToken };
};
