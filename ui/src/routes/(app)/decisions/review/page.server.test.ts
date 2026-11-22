import { beforeEach, describe, expect, it } from 'vitest';
import { fixtureSource, useAskSource } from '#lib/server/asks/source.js';
import { actions } from './+page.server.ts';

function event(fields: Record<string, string>): Parameters<typeof actions.answer>[0] {
	const body = new FormData();
	for (const [k, v] of Object.entries(fields)) body.set(k, v);
	return {
		request: new Request('http://ui.test/decisions/review?/answer', { method: 'POST', body }),
		locals: { session: { kind: 'signed-in', id: 's', user: { username: 'ada' }, csrfToken: 'tok' } },
		url: new URL('http://ui.test/decisions/review?/answer')
	} as unknown as Parameters<typeof actions.answer>[0];
}

const fields = { id: 'd-text', version: '1', outcome: JSON.stringify({ outcome: 'pick', key: 'a' }) };

describe('answer action csrf', () => {
	beforeEach(() => useAskSource(fixtureSource()));

	it.each([
		['empty', ''],
		['wrong', 'other'],
		['missing', undefined]
	])('refuses a %s token with 400', async (_n, csrf) => {
		const res = await actions.answer(event(csrf === undefined ? fields : { ...fields, csrf }));
		expect(res).toMatchObject({ status: 400 });
	});

	it('accepts the session token', async () => {
		expect(await actions.answer(event({ ...fields, csrf: 'tok' }))).toMatchObject({ ok: true });
	});
});
