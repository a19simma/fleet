import { buildInbox } from '#lib/asks/inbox.js';
import { raise } from '#lib/server/rpc.js';
import { callerOf } from '#lib/server/asks/caller.js';
import { askSource } from '#lib/server/asks/source.js';
import type { PageServerLoad } from './$types';

/** The decision inbox: pending rows by deadline, and Recent for 24 hours. */
export const load = (async ({ locals, url }) => {
	const nowMs = Date.now();
	try {
		return { nowMs, inbox: buildInbox(await askSource().list(callerOf(locals, url)), nowMs) };
	} catch (err) {
		raise(err);
	}
}) satisfies PageServerLoad;
