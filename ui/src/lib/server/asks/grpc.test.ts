import { create } from '@bufbuild/protobuf';
import { Code, ConnectError } from '@connectrpc/connect';
import { describe, expect, it } from 'vitest';
import {
	AnswerAskReplySchema,
	AskKind,
	AskState,
	AskSummarySchema,
	AskVersionSchema,
	GetAskReplySchema,
	type GetAskReply
} from '#lib/gen/fleet/v1/ask_pb.js';
import { fakeRpc, type FakeCall } from '#lib/server/testing.js';
import { grpcAskSource } from './grpc.js';

const caller = { user: 'ada', session: 's', csrf: 'tok' };

const summary = (id: string, kind: AskKind, version: number, extra: object = {}) =>
	create(AskSummarySchema, {
		askId: id,
		jobId: 'job-1',
		kind,
		state: AskState.OPEN,
		version,
		createdAtUnix: 1_800_000_000n,
		expiresAtUnix: 1_800_003_600n,
		title: 't',
		...extra
	});

const decision = (key: string, label: string) => ({
	key,
	question: `Which ${key}?`,
	why: 'because',
	options: [
		{ key: 'a', label, detail: 'd', consequence: 'c', image: { hash: 'h1', alt: 'alt' } },
		{ key: 'b', label: 'B', detail: 'd', consequence: 'c' }
	],
	recommended_key: 'a'
});

const plan = (label: string) =>
	JSON.stringify({
		kind: 'plan',
		summary: 'Do it',
		steps: [{ key: 's1', title: 'T', detail: 'D', files: ['a.rs'], risk: 'medium', depends_on: [] }],
		sections: [],
		risks: ['r'],
		open_decisions: [{ ...decision('db', label), affects_step_keys: ['s1'] }]
	});

const planReply: GetAskReply = create(GetAskReplySchema, {
	ask: summary('p1', AskKind.PLAN, 2),
	versions: [
		create(AskVersionSchema, {
			version: 2,
			specJson: plan('New'),
			createdAtUnix: 1_800_000_100n,
			images: [{ hash: 'h1', alt: 'alt', mime: 'image/png', width: 320, height: 200, bytes: 9 }]
		}),
		create(AskVersionSchema, {
			version: 1,
			specJson: plan('Old'),
			outcomeJson: JSON.stringify({ outcome: 'reroll', feedback: 'again' }),
			createdAtUnix: 1_800_000_000n
		})
	],
	children: [summary('c1', AskKind.DECISION, 2, { parentAskId: 'p1' })],
	decidedBy: 'user'
});

describe('grpcAskSource', () => {
	it('maps a plan with its children and history', async () => {
		const rpc = fakeRpc({
			asks: { getAsk: () => Promise.resolve(planReply) },
			jobs: { getJob: () => Promise.resolve({ box: 'build-box' }) } as never
		});
		const ask = await grpcAskSource(() => rpc).get(caller, 'p1');
		expect(ask?.kind).toBe('plan');
		if (ask?.kind !== 'plan') return;
		expect(ask).toMatchObject({ id: 'p1', box: 'build-box', version: 2, createdAtMs: 1_800_000_000_000, decidedBy: 'user' });
		expect(ask.spec.steps[0]?.risk).toBe('med');
		expect(ask.history.map((h) => h.version)).toEqual([1]);
		expect(ask.history[0]?.outcome).toEqual({ outcome: 'reroll', feedback: 'again' });
		expect(ask.children).toHaveLength(1);
		expect(ask.children[0]).toMatchObject({ id: 'c1', parentId: 'p1' });
		expect(ask.children[0]?.spec.options[0]).toMatchObject({
			label: 'New',
			image: { hash: 'h1', alt: 'alt', width: 320, height: 200 }
		});
	});

	it('surfaces a stale version as FailedPrecondition', async () => {
		const rpc = fakeRpc({
			asks: { answerAsk: () => Promise.reject(new ConnectError('stale', Code.FailedPrecondition)) }
		});
		await expect(grpcAskSource(() => rpc).answer(caller, 'p1', 1, { outcome: 'approve' })).rejects.toMatchObject({
			code: Code.FailedPrecondition
		});
	});

	it('forwards the CSRF token and the wire outcome on answer', async () => {
		const log: FakeCall[] = [];
		const rpc = fakeRpc(
			{
				asks: {
					answerAsk: () => Promise.resolve(create(AnswerAskReplySchema, { state: AskState.ANSWERED })),
					getAsk: () => Promise.resolve(planReply)
				}
			},
			log
		);
		await grpcAskSource(() => rpc).answer(caller, 'p1', 2, {
			outcome: 'steer',
			stepEdits: [],
			decisionAnswers: [{ decisionKey: 'db', key: 'a' }]
		});
		const sent = log.find((c) => c.method === 'answerAsk');
		expect(sent?.csrf).toBe('tok');
		expect(JSON.parse((sent?.request as { outcomeJson: string }).outcomeJson)).toEqual({
			outcome: 'steer',
			step_edits: [],
			decision_answers: [{ decision_key: 'db', key: 'a' }]
		});
	});

	it('refuses an answer without a CSRF token and sends nothing', async () => {
		const log: FakeCall[] = [];
		const rpc = fakeRpc({ asks: { answerAsk: () => Promise.resolve(create(AnswerAskReplySchema, { state: AskState.ANSWERED })) } }, log);
		await expect(grpcAskSource(() => rpc).answer({ user: 'ada', session: 's' }, 'p1', 1, { outcome: 'approve' })).rejects.toMatchObject({
			code: Code.PermissionDenied
		});
		expect(log).toHaveLength(0);
	});
});
