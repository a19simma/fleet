import { BoxPageState, JobState } from '#lib/gen/fleet/v1/fleet_pb.js';

/** One of seven statuses every badge, count and sort uses, in rank order. */
export type Status = 'needs-me' | 'failed' | 'lost' | 'running' | 'queued' | 'done' | 'inactive';

/** Presentation of one {@link Status}: word, glyph, sort rank and text colour utility. */
export interface StatusInfo {
	readonly label: string;
	readonly glyph: string;
	readonly rank: number;
	readonly tone: string;
}

/** Every status with its word, glyph, rank and tone. Tones are literal Tailwind classes. */
export const STATUS: Readonly<Record<Status, StatusInfo>> = {
	'needs-me': { label: 'Needs me', glyph: '▲', rank: 0, tone: 'text-warning' },
	failed: { label: 'Failed', glyph: '✕', rank: 1, tone: 'text-error' },
	lost: { label: 'Lost', glyph: '✕', rank: 2, tone: 'text-error' },
	running: { label: 'Running', glyph: '●', rank: 3, tone: 'text-info' },
	queued: { label: 'Queued', glyph: '○', rank: 4, tone: 'text-muted' },
	done: { label: 'Done', glyph: '✓', rank: 5, tone: 'text-success' },
	inactive: { label: 'Inactive', glyph: '–', rank: 6, tone: 'text-muted' }
};

/** Statuses in rank order. */
export const ALL_STATUSES: readonly Status[] = [
	'needs-me',
	'failed',
	'lost',
	'running',
	'queued',
	'done',
	'inactive'
];

const EXPIRY_WARNING_DAYS = 7;

/** Maps a job state. Cancelled, unspecified and unknown values are Inactive; never Needs me. */
export function fromJobState(state: JobState): Status {
	switch (state) {
		case JobState.RUNNING:
			return 'running';
		case JobState.SUCCEEDED:
			return 'done';
		case JobState.FAILED:
			return 'failed';
		case JobState.LOST:
			return 'lost';
		case JobState.QUEUED:
			return 'queued';
		default:
			return 'inactive';
	}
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

/** Maps a token state; an active token with seven days or fewer left needs attention. */
export function fromToken(state: string, daysLeft: number): Status {
	if (state !== 'active') return 'inactive';
	return daysLeft <= EXPIRY_WARNING_DAYS ? 'needs-me' : 'done';
}

/** Maps a state word or `JOB_STATE_*` name, case-insensitively. Unknown words are Inactive. */
export function fromString(raw: string): Status {
	const lower = raw.toLowerCase();
	const word = lower.startsWith('job_state_') ? lower.slice('job_state_'.length) : lower;
	switch (word) {
		case 'running':
			return 'running';
		case 'succeeded':
			return 'done';
		case 'failed':
			return 'failed';
		case 'lost':
			return 'lost';
		case 'queued':
		case 'pending':
		case 'claimed':
			return 'queued';
		default:
			return 'inactive';
	}
}
