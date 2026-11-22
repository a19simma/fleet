import { json } from '@sveltejs/kit';
import { callerOf } from '#lib/server/asks/caller.js';
import { askSource } from '#lib/server/asks/source.js';
import type { RequestHandler } from './$types';

/** What the service worker reads after a push: how many asks wait and, for one, its id and title. Needs the session. */
export const GET: RequestHandler = async ({ locals, url }) => {
	const open = (await askSource().list(callerOf(locals, url))).filter((a) => a.parentId === undefined && a.state === 'open');
	const only = open.length === 1 ? open[0] : undefined;
	return json(
		{
			count: open.length,
			...(only === undefined ? {} : { id: only.id, title: only.kind === 'plan' ? only.spec.summary : only.spec.question })
		},
		{ headers: { 'cache-control': 'no-store' } }
	);
};
