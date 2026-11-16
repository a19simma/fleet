import { create } from '@bufbuild/protobuf';
import { describe, expect, it } from 'vitest';
import { JobState, ListJobsPageReplySchema, type ListJobsPageRequest } from '#lib/gen/fleet/v1/fleet_pb.js';
import { fakeRpc, signedIn } from '#lib/server/testing.js';
import { load } from './+page.server.js';

type Event = Parameters<typeof load>[0];

function event(query: string, rows: number): { ev: Event; seen: ListJobsPageRequest[] } {
	const seen: ListJobsPageRequest[] = [];
	const jobs = Array.from({ length: rows }, (_, i) => ({
		jobId: `j-${i}`,
		state: i === 0 ? JobState.FAILED : JobState.SUCCEEDED,
		box: i === 0 ? '' : 'b1',
		repo: 'org/r',
		createdMs: 5_000n,
		...(i === 0 ? {} : { finishedMs: 9_000n, durationS: 62n })
	}));
	const rpc = fakeRpc({
		jobs: {
			listJobsPage: (req) => {
				seen.push(req as ListJobsPageRequest);
				return Promise.resolve(create(ListJobsPageReplySchema, { jobs }));
			}
		}
	});
	return { ev: { locals: signedIn(rpc), url: new URL(`http://ui.test/jobs${query}`) } as Event, seen };
}

describe('jobs load', () => {
	it('maps rows and passes validated filters', async () => {
		const { ev, seen } = event('?status=failed&repo=org/r&archived=1', 2);
		const out = await load(ev);
		expect(seen[0]).toMatchObject({ state: JobState.FAILED, repo: 'org/r', archived: true });
		expect(seen[0]?.box).toBeUndefined();
		expect(out.filters).toMatchObject({ status: 'failed', repo: 'org/r', archived: true });
		expect(out.filtered).toBe(true);
		expect(out.capped).toBe(false);
		expect(out.rows).toEqual([
			{ id: 'j-0', status: 'failed', box: '', repo: 'org/r', createdMs: 5000, durationS: undefined },
			{ id: 'j-1', status: 'done', box: 'b1', repo: 'org/r', createdMs: 5000, durationS: 62 }
		]);
		expect(typeof out.nowMs).toBe('number');
	});

	it('flags the 100-row cap and only at the cap', async () => {
		expect((await load(event('', 100).ev)).capped).toBe(true);
		expect((await load(event('', 99).ev)).capped).toBe(false);
		expect((await load(event('', 0).ev)).filtered).toBe(false);
	});
});
