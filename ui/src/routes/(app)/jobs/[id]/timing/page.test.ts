import { create } from '@bufbuild/protobuf';
import { describe, expect, it } from 'vitest';
import { GetJobTimingReplySchema } from '#lib/gen/fleet/v1/fleet_pb.js';
import { fakeRpc, signedIn } from '#lib/server/testing.js';
import { load } from './+page.server.js';

type Event = Parameters<typeof load>[0];

const reply = create(GetJobTimingReplySchema, {
	summary: { wallMs: 10_000n, apiWaitMs: 4000n, toolMs: 3000n, shellMs: 2000n, idleMs: 500n, overheadMs: 500n },
	shellCommands: [
		{ id: 't1', command: 'cargo test', startedMs: 100n, endedMs: 900n, durationMs: 800n, exitCode: 0, log: 'ok\n' },
		{ id: 't2', command: 'npm run dev', background: true, startedMs: 200n, durationMs: 50n, log: 'a', logTruncated: true },
		{ id: 't3', command: 'false', startedMs: 300n, endedMs: 310n, durationMs: 10n, exitCode: 1, endedBy: 'exit' }
	]
});

function event(query = '') {
	const rpc = fakeRpc({ jobs: { getJobTiming: () => Promise.resolve(reply) } });
	return {
		locals: signedIn(rpc),
		params: { id: 'j-1' },
		url: new URL(`http://ui.test/jobs/j-1/timing${query}`)
	} as unknown as Event;
}

describe('job timing load', () => {
	it('maps the summary, rows and task status', async () => {
		const out = await load(event());
		expect(out.summary).toEqual([
			{ label: 'Wall', value: '10000' },
			{ label: 'API wait', value: '4000' },
			{ label: 'Tools', value: '3000' },
			{ label: 'Shell', value: '2000' },
			{ label: 'Idle', value: '500' },
			{ label: 'Overhead', value: '500' }
		]);
		expect(out.rows.map((r) => [r.id, r.status, r.startMs, r.endMs, r.exit])).toEqual([
			['t1', 'done', 100, 900, 0],
			['t2', 'running', 200, undefined, undefined],
			['t3', 'failed', 300, 310, 1]
		]);
		expect(out.selected).toBeUndefined();
	});

	it('returns the snapshot log of the selected task', async () => {
		expect((await load(event('?task=t2'))).selected).toEqual({ id: 't2', log: 'a', cut: true, live: true });
		expect((await load(event('?task=t1'))).selected).toEqual({ id: 't1', log: 'ok\n', cut: false, live: false });
	});

	it('ignores an unknown task id', async () => {
		expect((await load(event('?task=nope'))).selected).toBeUndefined();
	});
});
