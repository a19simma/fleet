import { redirect } from '@sveltejs/kit';
import { callerOf } from '#lib/server/asks/caller.js';
import { askSource } from '#lib/server/asks/source.js';
import type { RequestHandler } from './$types';

/** The target of a tapped notification: the review stack, focused on the soonest-expiring pending ask. */
export const GET: RequestHandler = async ({ locals, url }) => {
	const open = (await askSource().list(callerOf(locals, url)))
		.filter((a) => a.parentId === undefined && a.state === 'open')
		.sort((a, b) => a.expiresAtMs - b.expiresAtMs);
	const first = open[0];
	redirect(303, first === undefined ? '/decisions' : `/decisions/review?focus=${encodeURIComponent(first.id)}`);
};
