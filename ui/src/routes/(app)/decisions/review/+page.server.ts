import { fail } from '@sveltejs/kit';
import type { Ask } from '#lib/asks/types.js';
import { submitAnswer } from '#lib/server/asks/answer.js';
import { callerOf } from '#lib/server/asks/caller.js';
import { askSource } from '#lib/server/asks/source.js';
import { raise, requireSession } from '#lib/server/rpc.js';
import type { Actions, PageServerLoad } from './$types';

function field(data: FormData, name: string): string | undefined {
	const v = data.get(name);
	return typeof v === 'string' ? v : undefined;
}

/** The review stack: every pending ask by deadline, with `focus` first. Plans carry their children. */
export const load = (async ({ locals, url }) => {
	const nowMs = Date.now();
	try {
		const asks: readonly Ask[] = await askSource().list(callerOf(locals, url));
		const open = asks
			.filter((a) => a.parentId === undefined && a.state === 'open')
			.sort((a, b) => a.expiresAtMs - b.expiresAtMs || a.createdAtMs - b.createdAtMs);
		const full = await Promise.all(open.map((a) => askSource().get(callerOf(locals, url), a.id)));
		const items = full.filter((a): a is Ask => a !== undefined);
		const focus = url.searchParams.get('focus') ?? undefined;
		return {
			nowMs,
			items,
			focus: focus !== undefined && items.some((a) => a.id === focus) ? focus : undefined,
			children: url.searchParams.get('children') === '1'
		};
	} catch (err) {
		raise(err);
	}
}) satisfies PageServerLoad;

/** Answers one ask. The same action serves the swipe client and the no-JS form. */
export const actions = {
	answer: async ({ request, locals, url }) => {
		const data = await request.formData();
		const id = field(data, 'id');
		const csrf = field(data, 'csrf');
		if (id === undefined || csrf === undefined || csrf === '' || csrf !== requireSession(locals, url).csrfToken)
			return fail(400, { error: 'That answer was not accepted.' });
		const res = await submitAnswer(callerOf(locals, url, csrf), id, field(data, 'version'), field(data, 'outcome'));
		if (!res.ok) return fail(res.status, { error: res.error });
		return { ok: true as const, ask: res.ask };
	}
} satisfies Actions;
