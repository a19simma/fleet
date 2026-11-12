import { create } from '@bufbuild/protobuf';
import { Code, ConnectError } from '@connectrpc/connect';
import { isHttpError } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import {
	JobSchema,
	JobState,
	JobSummarySchema,
	ReadTranscriptReplySchema,
	type ReadTranscriptRequest
} from '#lib/gen/fleet/v1/fleet_pb.js';
import { fakeRpc, signedIn, testEvent } from '#lib/server/testing.js';
import { load } from './+page.server.js';
import { MAX_PAGES } from './limits.js';

type Event = Parameters<typeof load>[0];

const job = create(JobSchema, {
	jobId: 'j-1',
	state: JobState.FAILED,
	repo: 'org/r',
	baseRef: 'main',
	branch: 'fleet/j-1',
	phase: 'done',
	progress: 'tests',
	error: 'exit 1',
	prUrl: 'javascript:alert(1)',
	createdAtMs: 5_000n,
	prompt: 'fix it',
	summary: { turns: 4n, durationMs: 9000n, complete: true }
});

function event(opts: { state?: JobState; pages?: string[][]; query?: string; getJob?: () => Promise<unknown> }) {
	const reads: ReadTranscriptRequest[] = [];
	const pages = opts.pages ?? [];
	let seq = 0n;
	const rpc = fakeRpc({
		jobs: {
			getJob: () =>
				opts.getJob !== undefined
					? (opts.getJob() as ReturnType<typeof Promise.resolve<typeof job>>)
					: Promise.resolve(create(JobSchema, { ...job, state: opts.state ?? JobState.FAILED })),
			readTranscript: (req) => {
				const r = req as ReadTranscriptRequest;
				reads.push(r);
				const page = pages[reads.length - 1] ?? [];
				const chunks = page.map((text) => ({ seq: ++seq, tsMs: 1n, text, truncated: false }));
				return Promise.resolve(create(ReadTranscriptReplySchema, { chunks, done: reads.length >= pages.length }));
			}
		}
	});
	const ev = testEvent<Event>(`/jobs/j-1${opts.query ?? ''}`, { locals: signedIn(rpc), params: { id: 'j-1' } });
	return { ev, reads };
}

describe('job detail load', () => {
	it('maps the job and drops a non-https PR link', async () => {
		const { ev } = event({ pages: [['x']] });
		const out = await load(ev);
		expect(out.job).toMatchObject({
			id: 'j-1',
			status: 'failed',
			repo: 'org/r',
			baseRef: 'main',
			branch: 'fleet/j-1',
			error: 'exit 1',
			prUrl: 'javascript:alert(1)',
			prLink: false,
			createdMs: 5000,
			prompt: 'fix it'
		});
		expect(out.summary).toEqual([
			{ label: 'Turns', value: '4' },
			{ label: 'Duration', value: '9s' }
		]);
		expect(out.raw).toBe(false);
	});

	it('pages the transcript by sequence until done', async () => {
		const { ev, reads } = event({ pages: [['a', 'b'], ['c']] });
		const out = await load(ev);
		expect(reads.map((r) => [r.afterSeq, r.limit])).toEqual([
			[0n, 500],
			[2n, 500]
		]);
		expect(out.transcript.entries.length).toBe(3);
	});

	it('stops paging at the page cap and marks the cut', async () => {
		const pages = Array.from({ length: MAX_PAGES + 3 }, () => ['x']);
		const { ev, reads } = event({ pages });
		const out = await load(ev);
		expect(reads.length).toBe(MAX_PAGES);
		expect(out.transcript.cut).toBe(true);
	});

	it.each([
		['repeats the last sequence', [1n, 1n]],
		['goes backwards', [5n, 3n]]
	])('stops paging and marks the cut when the server %s', async (_name, seqs) => {
		const reads: bigint[] = [];
		const rpc = fakeRpc({
			jobs: {
				getJob: () => Promise.resolve(job),
				readTranscript: (req) => {
					const r = req as ReadTranscriptRequest;
					reads.push(r.afterSeq);
					const seq = seqs[Math.min(reads.length - 1, seqs.length - 1)] ?? 0n;
					return Promise.resolve(
						create(ReadTranscriptReplySchema, { chunks: [{ seq, tsMs: 1n, text: 'x', truncated: false }], done: false })
					);
				}
			}
		});
		const out = await load(testEvent<Event>('/jobs/j-1', { locals: signedIn(rpc), params: { id: 'j-1' } }));
		expect(reads).toEqual([0n, seqs[0]]);
		expect(out.transcript.entries.length).toBe(1);
		expect(out.transcript.cut).toBe(true);
	});

	it('stops at an empty page even when the server does not say done', async () => {
		const reads: bigint[] = [];
		const rpc = fakeRpc({
			jobs: {
				getJob: () => Promise.resolve(job),
				readTranscript: (req) => {
					reads.push((req as ReadTranscriptRequest).afterSeq);
					return Promise.resolve(create(ReadTranscriptReplySchema, { chunks: [], done: false }));
				}
			}
		});
		const out = await load(testEvent<Event>('/jobs/j-1', { locals: signedIn(rpc), params: { id: 'j-1' } }));
		expect(reads).toEqual([0n]);
		expect(out.transcript.cut).toBe(false);
	});

	it('lists every summary figure the server sent, in order', async () => {
		const full = create(JobSchema, {
			...job,
			summary: create(JobSummarySchema, {
				turns: 4n,
				durationMs: 9000n,
				toolCalls: 7n,
				toolErrors: 1n,
				costEstUsd: 0.5,
				stopReason: 'end_turn',
				complete: true
			})
		});
		const rpc = fakeRpc({
			jobs: {
				getJob: () => Promise.resolve(full),
				readTranscript: () => Promise.resolve(create(ReadTranscriptReplySchema, { chunks: [], done: true }))
			}
		});
		const out = await load(testEvent<Event>('/jobs/j-1', { locals: signedIn(rpc), params: { id: 'j-1' } }));
		expect(out.summary).toEqual([
			{ label: 'Turns', value: '4' },
			{ label: 'Duration', value: '9s' },
			{ label: 'Tool calls', value: '7' },
			{ label: 'Tool errors', value: '1' },
			{ label: 'Cost (est.)', value: '$0.50' },
			{ label: 'Stop reason', value: 'end_turn' }
		]);
	});

	it('picks the empty copy by job state', async () => {
		const table: [JobState, string][] = [
			[JobState.QUEUED, 'No transcript yet. The job has not started.'],
			[JobState.SUCCEEDED, 'The job ended without a transcript.'],
			[JobState.FAILED, 'The job ended without a transcript.'],
			[JobState.LOST, 'The job ended without a transcript.'],
			[JobState.CANCELLED, 'The job ended without a transcript.'],
			[JobState.RUNNING, 'No transcript yet.']
		];
		for (const [state, copy] of table) {
			const out = await load(event({ state, pages: [[]] }).ev);
			expect(out.empty, String(state)).toBe(copy);
		}
		expect((await load(event({ pages: [['x']] }).ev)).empty).toBeUndefined();
	});

	it('reads raw mode from ?raw=1 only', async () => {
		expect((await load(event({ query: '?raw=1' }).ev)).raw).toBe(true);
		expect((await load(event({ query: '?raw=true' }).ev)).raw).toBe(false);
	});

	it('is a fixed 404 when the job is out of scope', async () => {
		const { ev } = event({ getJob: () => Promise.reject(new ConnectError('job j-1 of user 2', Code.NotFound)) });
		const err = await load(ev).catch((e: unknown) => e);
		expect(isHttpError(err, 404)).toBe(true);
		expect(JSON.stringify(err)).not.toContain('user 2');
	});
});
