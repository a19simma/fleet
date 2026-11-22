import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { fixtureAsks } from '#lib/asks/fixtures.js';
import { ANSWER_ERRORS, submitAnswer } from './answer.js';
import { askSource, fixtureSource, useAskSource } from './source.js';

const NOW = 1_800_000_000_000;
const caller = { user: 'ada', session: 's', csrf: 'c' };

beforeEach(() => useAskSource(fixtureSource(() => NOW)));
afterEach(() => useAskSource(fixtureSource(() => NOW)));

const pick = (key: string): string => JSON.stringify({ outcome: 'pick', key });

describe('submitAnswer', () => {
	it('sends a pick and records it', async () => {
		const res = await submitAnswer(caller, 'd-text', '1', pick('b'));
		expect(res.ok).toBe(true);
		expect((await askSource().get(caller, 'd-text'))?.state).toBe('answered');
	});

	it('refuses a stale version with fixed text and leaves the ask open', async () => {
		const res = await submitAnswer(caller, 'd-text', '9', pick('b'));
		expect(res).toEqual({ ok: false, status: 409, error: ANSWER_ERRORS.stale });
		expect((await askSource().get(caller, 'd-text'))?.state).toBe('open');
	});

	it.each([
		['not json', '{'],
		['unknown outcome', JSON.stringify({ outcome: 'nuke' })],
		['server-only expired', JSON.stringify({ outcome: 'expired' })],
		['plan outcome on a decision', JSON.stringify({ outcome: 'approve' })],
		['over-long note', JSON.stringify({ outcome: 'pick', key: 'a', note: 'x'.repeat(501) })],
		['array body', '[]']
	])('refuses %s with 400 and no side effect', async (_name, body) => {
		const res = await submitAnswer(caller, 'd-text', '1', body);
		expect(res.ok).toBe(false);
		if (!res.ok) expect(res.status).toBe(400);
		expect((await askSource().get(caller, 'd-text'))?.state).toBe('open');
	});

	it('echoes no client text and refuses an oversize body or a bad version', async () => {
		const huge = await submitAnswer(caller, 'd-text', '1', 'x'.repeat(20_000));
		expect(huge).toEqual({ ok: false, status: 400, error: ANSWER_ERRORS.bad });
		expect((await submitAnswer(caller, 'd-text', '1e3', pick('a'))).ok).toBe(false);
	});

	it('is 404 for an unknown ask and refuses a fourth reroll', async () => {
		expect(await submitAnswer(caller, 'nope', '1', pick('a'))).toMatchObject({ ok: false, status: 404 });
		const reroll = JSON.stringify({ outcome: 'reroll' });
		for (const v of ['1', '2', '3']) expect((await submitAnswer(caller, 'd-text', v, reroll)).ok).toBe(true);
		expect(await submitAnswer(caller, 'd-text', '4', reroll)).toMatchObject({ ok: false, status: 400 });
		expect(fixtureAsks(NOW).length).toBeGreaterThan(0);
	});

	it('refuses a pick whose key is not an option of the ask', async () => {
		expect(await submitAnswer(caller, 'd-text', '1', pick('zzz'))).toMatchObject({ ok: false, status: 400 });
		expect((await askSource().get(caller, 'd-text'))?.state).toBe('open');
	});

	it.each([
		['an unknown step key', { stepEdits: [{ key: 'nope', action: 'skip' }], decisionAnswers: [] }],
		[
			'a repeated step key',
			{
				stepEdits: [
					{ key: 's1', action: 'skip' },
					{ key: 's1', action: 'skip' }
				],
				decisionAnswers: []
			}
		],
		['an unknown decision key', { stepEdits: [], decisionAnswers: [{ decisionKey: 'nope', key: 'a' }] }]
	])('refuses a steer with %s', async (_name, body) => {
		const plan = await askSource().get(caller, 'p-plan');
		expect(plan?.kind).toBe('plan');
		const res = await submitAnswer(caller, 'p-plan', String(plan?.version), JSON.stringify({ outcome: 'steer', ...body }));
		expect(res).toMatchObject({ ok: false, status: 400 });
	});

	it('refuses to approve a plan while its decisions are open', async () => {
		const plan = await askSource().get(caller, 'p-plan');
		const res = await submitAnswer(caller, 'p-plan', String(plan?.version), JSON.stringify({ outcome: 'approve' }));
		expect(res).toEqual({ ok: false, status: 409, error: ANSWER_ERRORS.locked });
	});
});
