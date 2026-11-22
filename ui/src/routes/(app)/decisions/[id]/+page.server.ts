import { error, redirect } from '@sveltejs/kit';
import { callerOf } from '#lib/server/asks/caller.js';
import { askSource } from '#lib/server/asks/source.js';
import { raise } from '#lib/server/rpc.js';
import type { PageServerLoad } from './$types';

/** A deep link. A pending ask opens the stack on its card; any other state reads on its own. A child opens under its plan. */
export const load = (async ({ locals, url, params }) => {
	const nowMs = Date.now();
	let ask;
	try {
		ask = await askSource().get(callerOf(locals, url), params.id);
	} catch (err) {
		raise(err);
	}
	if (ask === undefined) error(404, 'Not found');
	if (ask.state === 'open') {
		const focus = ask.parentId ?? ask.id;
		redirect(303, `/decisions/review?focus=${encodeURIComponent(focus)}`);
	}
	return { nowMs, ask };
}) satisfies PageServerLoad;
