import { describe, expect, it } from 'vitest';
import { BoxPageState, JobState } from '#lib/gen/fleet/v1/fleet_pb.js';
import { ALL_STATUSES, STATUS, fromBox, fromJobState, fromString, fromToken, type Status } from './status.js';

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

	it('never yields needs-me, even for out-of-range values', () => {
		for (let value = -2; value < 12; value++) {
			expect(fromJobState(value), String(value)).not.toBe('needs-me');
		}
	});
});

describe('fromString', () => {
	it('parses job state names and treats unknown strings as inactive', () => {
		const table: [string, Status][] = [
			['JOB_STATE_RUNNING', 'running'],
			['JOB_STATE_SUCCEEDED', 'done'],
			['JOB_STATE_FAILED', 'failed'],
			['JOB_STATE_LOST', 'lost'],
			['JOB_STATE_CANCELLED', 'inactive'],
			['JOB_STATE_UNSPECIFIED', 'inactive'],
			['JOB_STATE_QUEUED', 'queued'],
			['queued', 'queued'],
			['pending', 'queued'],
			['claimed', 'queued'],
			['cancelled', 'inactive'],
			['canceled', 'inactive'],
			['', 'inactive'],
			['bogus', 'inactive'],
			['JOB_STATE_BOGUS', 'inactive']
		];
		for (const [raw, want] of table) expect(fromString(raw), raw).toBe(want);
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

describe('fromToken', () => {
	it('flips to needs-me at seven days', () => {
		const table: [string, number, Status][] = [
			['active', 0, 'needs-me'],
			['active', 7, 'needs-me'],
			['active', 8, 'done'],
			['active', 365, 'done'],
			['expired', 3, 'inactive'],
			['revoked', 3, 'inactive'],
			['revoked', 30, 'inactive'],
			['mystery', 3, 'inactive'],
			['', 3, 'inactive']
		];
		for (const [state, days, want] of table) expect(fromToken(state, days), `${state} ${days}`).toBe(want);
	});
});
