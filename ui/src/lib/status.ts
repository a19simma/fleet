import { BoxPageState, JobState } from '#lib/gen/fleet/v1/fleet_pb.js';

/** One of seven statuses every badge, count and sort uses, in rank order. */
export type Status = 'needs-me' | 'failed' | 'lost' | 'running' | 'queued' | 'done' | 'inactive';

/** Presentation of one {@link Status}: word, glyph, sort rank, text colour utility and whether it is final. */
export interface StatusInfo {
	readonly label: string;
	readonly glyph: string;
	readonly rank: number;
	readonly tone: string;
	readonly ended: boolean;
}

/** Every status with its word, glyph, rank, tone and end flag. Tones are literal Tailwind classes. */
export const STATUS: Readonly<Record<Status, StatusInfo>> = {
	'needs-me': { label: 'Needs me', glyph: '▲', rank: 0, tone: 'text-warning', ended: false },
	failed: { label: 'Failed', glyph: '✕', rank: 1, tone: 'text-error', ended: true },
	lost: { label: 'Lost', glyph: '✕', rank: 2, tone: 'text-error', ended: true },
	running: { label: 'Running', glyph: '●', rank: 3, tone: 'text-info', ended: false },
	queued: { label: 'Queued', glyph: '○', rank: 4, tone: 'text-muted', ended: false },
	done: { label: 'Done', glyph: '✓', rank: 5, tone: 'text-success', ended: true },
	inactive: { label: 'Inactive', glyph: '–', rank: 6, tone: 'text-muted', ended: true }
};

/** Statuses in rank order. */
export const ALL_STATUSES: readonly Status[] = (Object.keys(STATUS) as Status[]).sort(
	(a, b) => STATUS[a].rank - STATUS[b].rank
);

/** A status a job can have; jobs never need the user. */
export type JobStatus = Exclude<Status, 'needs-me'>;

/**
 * Each job status with the one job state it filters on, in filter-bar order.
 * Every other job state reads as Inactive.
 */
export const JOB_STATES: readonly (readonly [JobStatus, JobState])[] = [
	['running', JobState.RUNNING],
	['queued', JobState.QUEUED],
	['failed', JobState.FAILED],
	['lost', JobState.LOST],
	['done', JobState.SUCCEEDED],
	['inactive', JobState.CANCELLED]
];

/** Maps a job state. Cancelled, unspecified and unknown values are Inactive; never Needs me. */
export function fromJobState(state: JobState): JobStatus {
	return JOB_STATES.find(([, s]) => s === state)?.[0] ?? 'inactive';
}

/** Maps a Box page state and its busy flag (ADR-0071). Never or unknown is Needs me. */
export function fromBox(state: BoxPageState, busy: boolean): Status {
	switch (state) {
		case BoxPageState.LIVE:
			return busy ? 'running' : 'done';
		case BoxPageState.LOST:
			return 'lost';
		case BoxPageState.STALE:
			return 'inactive';
		default:
			return 'needs-me';
	}
}
