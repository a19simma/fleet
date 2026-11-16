import { describe, expect, it } from 'vitest';
import { BoxPageState, JobState } from '#lib/gen/fleet/v1/fleet_pb.js';
import { ALL_STATUSES, JOB_STATES, STATUS, fromBox, fromJobState, type Status } from './status.js';

describe('STATUS', () => {
	it('gives each status its glyph, label and rank', () => {
		const table: [Status, string, string, number][] = [
			['needs-me', '▲', 'Needs me', 0],
			['failed', '✕', 'Failed', 1],
			['lost', '✕', 'Lost', 2],
			['running', '●', 'Running', 3],
			['queued', '○', 'Queued', 4],
			['done', '✓', 'Done', 5],
			['inactive', '–', 'Inactive', 6]
		];
		for (const [status, glyph, label, rank] of table) {
			expect(STATUS[status], status).toMatchObject({ glyph, label, rank });
		}
	});

	it('lists statuses in strictly increasing rank', () => {
		expect(ALL_STATUSES.map((s) => STATUS[s].rank)).toEqual([0, 1, 2, 3, 4, 5, 6]);
	});

	it('marks only final statuses ended', () => {
		expect(ALL_STATUSES.filter((s) => STATUS[s].ended)).toEqual(['failed', 'lost', 'done', 'inactive']);
	});

	it('never gives queued or inactive the neutral text colour', () => {
		expect(STATUS.queued.tone).toBe('text-muted');
		expect(STATUS.inactive.tone).toBe('text-muted');
	});
});

describe('fromJobState', () => {
	it('maps every job state to one status', () => {
		const table: [JobState, Status][] = [
			[JobState.UNSPECIFIED, 'inactive'],
			[JobState.QUEUED, 'queued'],
			[JobState.RUNNING, 'running'],
			[JobState.SUCCEEDED, 'done'],
			[JobState.FAILED, 'failed'],
			[JobState.CANCELLED, 'inactive'],
			[JobState.LOST, 'lost']
		];
		for (const [state, want] of table) expect(fromJobState(state), String(state)).toBe(want);
	});

	it('lists each job status once with a distinct state', () => {
		expect(new Set(JOB_STATES.map(([s]) => s)).size).toBe(JOB_STATES.length);
		expect(new Set(JOB_STATES.map(([, st]) => st)).size).toBe(JOB_STATES.length);
	});

	it('never yields needs-me, even for out-of-range values', () => {
		for (let value = -2; value < 12; value++) {
			expect(fromJobState(value), String(value)).not.toBe('needs-me');
		}
	});
});

describe('fromBox', () => {
	it('covers every state and busy flag', () => {
		const table: [BoxPageState, boolean, Status][] = [
			[BoxPageState.LIVE, false, 'done'],
			[BoxPageState.LIVE, true, 'running'],
			[BoxPageState.LOST, false, 'lost'],
			[BoxPageState.LOST, true, 'lost'],
			[BoxPageState.STALE, false, 'inactive'],
			[BoxPageState.STALE, true, 'inactive'],
			[BoxPageState.NEVER, false, 'needs-me'],
			[BoxPageState.UNSPECIFIED, false, 'needs-me'],
			[BoxPageState.UNSPECIFIED, true, 'needs-me'],
			[99 as BoxPageState, false, 'needs-me']
		];
		for (const [state, busy, want] of table) expect(fromBox(state, busy), `${state} ${busy}`).toBe(want);
	});
});
