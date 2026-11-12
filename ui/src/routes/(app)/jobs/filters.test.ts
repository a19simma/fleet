import { describe, expect, it } from 'vitest';
import { JobState } from '#lib/gen/fleet/v1/fleet_pb.js';
import { STATUS_OPTIONS, parseFilters, toRequest } from './filters.js';

const q = (s: string) => new URL(`http://ui.test/jobs?${s}`).searchParams;

describe('parseFilters', () => {
	it('defaults to all active jobs', () => {
		expect(parseFilters(q(''))).toEqual({ status: 'all', box: '', repo: '', since: 'any', archived: false });
	});

	it('keeps known values and trims text', () => {
		expect(parseFilters(q('status=inactive&box=+b1+&repo=org/r&since=7d&archived=1'))).toEqual({
			status: 'inactive',
			box: 'b1',
			repo: 'org/r',
			since: '7d',
			archived: true
		});
	});

	it('falls back on unknown or hostile values', () => {
		const table = [
			'status=needs-me',
			'status=RUNNING',
			'status=%0d%0a',
			'since=1y',
			'since=',
			'archived=yes',
			`box=${'x'.repeat(201)}`,
			'box=a%0Ab',
			'repo=a%E2%80%A8b',
			'box=%00'
		];
		for (const s of table) {
			const f = parseFilters(q(s));
			expect(f.status, s).toBe('all');
			expect(f.since, s).toBe('any');
			expect(f.archived, s).toBe(false);
			expect(f.box, s).toBe('');
			expect(f.repo, s).toBe('');
		}
	});
});

describe('STATUS_OPTIONS', () => {
	it('offers all plus each job status with its badge label', () => {
		expect(STATUS_OPTIONS).toEqual([
			{ value: 'all', label: 'All' },
			{ value: 'running', label: 'Running' },
			{ value: 'queued', label: 'Queued' },
			{ value: 'failed', label: 'Failed' },
			{ value: 'lost', label: 'Lost' },
			{ value: 'done', label: 'Done' },
			{ value: 'inactive', label: 'Inactive' }
		]);
	});
});

describe('toRequest', () => {
	const now = 10 * 86_400_000;

	it('maps each status to its job state', () => {
		const table = [
			['running', JobState.RUNNING],
			['queued', JobState.QUEUED],
			['failed', JobState.FAILED],
			['lost', JobState.LOST],
			['done', JobState.SUCCEEDED],
			['inactive', JobState.CANCELLED]
		] as const;
		for (const [status, state] of table) {
			expect(toRequest({ status, box: '', repo: '', since: 'any', archived: false }, now).state, status).toBe(state);
		}
	});

	it('omits empty filters and computes since on the server clock', () => {
		expect(toRequest({ status: 'all', box: '', repo: '', since: 'any', archived: true }, now)).toEqual({ archived: true });
		const table = [
			['24h', now - 86_400_000],
			['7d', now - 7 * 86_400_000],
			['30d', now - 30 * 86_400_000]
		] as const;
		for (const [since, ms] of table) {
			expect(toRequest({ status: 'all', box: 'b', repo: 'r', since, archived: false }, now), since).toEqual({
				box: 'b',
				repo: 'r',
				sinceMs: BigInt(ms),
				archived: false
			});
		}
	});
});
