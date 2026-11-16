import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { BoxPageState, JobState, ALL_STATUSES, JOB_STATES, STATUS, fromBox, fromJobState, type Status } from './status.js';

const PROTO = fileURLToPath(new URL('../../../../../../../crates/fleet-proto/proto/fleet/v1/fleet.proto', import.meta.url));

function protoEnum(name: string, prefix: string): Record<string, number> {
	const body = new RegExp(`enum ${name} \\{([^}]*)\\}`).exec(readFileSync(PROTO, 'utf8'))?.[1] ?? '';
	return Object.fromEntries([...body.matchAll(new RegExp(`${prefix}([A-Z_]+) = (\\d+);`, 'g'))].map((m) => [m[1], Number(m[2])]));
}

describe('wire enums', () => {
	it('match fleet.proto', () => {
		expect({ ...JobState }).toEqual(protoEnum('JobState', 'JOB_STATE_'));
		expect({ ...BoxPageState }).toEqual(protoEnum('BoxPageState', 'BOX_PAGE_STATE_'));
	});
});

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
			[99, false, 'needs-me'],
			[-1, true, 'needs-me']
		];
		for (const [state, busy, want] of table) expect(fromBox(state, busy), `${state} ${busy}`).toBe(want);
	});
});

describe('unknown input', () => {
	it('reads an unknown job state as Inactive and an unknown box state as Needs me', () => {
		expect(fromJobState(42)).toBe('inactive');
		expect(fromBox(42, true)).toBe('needs-me');
	});

	it('has no entry for a word outside the seven', () => {
		expect(Object.hasOwn(STATUS, 'unknown')).toBe(false);
		expect(ALL_STATUSES).toHaveLength(7);
	});
});
