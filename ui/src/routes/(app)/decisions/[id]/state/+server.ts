import { error, json } from '@sveltejs/kit';
import { callerOf } from '#lib/server/asks/caller.js';
import { askSource } from '#lib/server/asks/source.js';
import { raise } from '#lib/server/rpc.js';
import type { RequestHandler } from './$types';

/** The current state of one ask for the review stack's reroll poll. Owner scoped through the source. */
export const GET: RequestHandler = async ({ locals, url, params }) => {
	try {
		const ask = await askSource().get(callerOf(locals, url), params.id);
		if (ask === undefined) error(404, 'Not found');
		return json(ask, { headers: { 'cache-control': 'no-store' } });
	} catch (err) {
		raise(err);
	}
};
