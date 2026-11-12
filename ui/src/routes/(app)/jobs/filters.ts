import type { MessageInitShape } from '@bufbuild/protobuf';
import { JobState, type ListJobsPageRequestSchema } from '#lib/gen/fleet/v1/fleet_pb.js';

/** Status filter values offered by the Jobs filter bar. */
export const STATUS_FILTERS = ['all', 'running', 'queued', 'failed', 'lost', 'done', 'inactive'] as const;
/** Time window filter values. */
export const SINCE_FILTERS = ['any', '24h', '7d', '30d'] as const;

/** A status filter value. */
export type StatusFilter = (typeof STATUS_FILTERS)[number];
/** A time window filter value. */
export type SinceFilter = (typeof SINCE_FILTERS)[number];

/** Validated Jobs filters. */
export interface JobFilters {
	readonly status: StatusFilter;
	readonly box: string;
	readonly repo: string;
	readonly since: SinceFilter;
	readonly archived: boolean;
}

const MAX_TEXT = 200;

const STATE: Record<Exclude<StatusFilter, 'all'>, JobState> = {
	running: JobState.RUNNING,
	queued: JobState.QUEUED,
	failed: JobState.FAILED,
	lost: JobState.LOST,
	done: JobState.SUCCEEDED,
	inactive: JobState.CANCELLED
};

const SINCE_MS: Record<Exclude<SinceFilter, 'any'>, number> = {
	'24h': 86_400_000,
	'7d': 7 * 86_400_000,
	'30d': 30 * 86_400_000
};

function oneOf<T extends string>(list: readonly T[], raw: string | null, fallback: T): T {
	return list.find((v) => v === raw) ?? fallback;
}

function text(raw: string | null): string {
	const v = (raw ?? '').trim();
	if (v.length > MAX_TEXT) return '';
	for (const ch of v) {
		const c = ch.codePointAt(0) ?? 0;
		if (c < 0x20 || (c >= 0x7f && c <= 0x9f) || c === 0x2028 || c === 0x2029) return '';
	}
	return v;
}

/** Parses query parameters; unknown or hostile values fall back to the default. */
export function parseFilters(params: URLSearchParams): JobFilters {
	return {
		status: oneOf(STATUS_FILTERS, params.get('status'), 'all'),
		box: text(params.get('box')),
		repo: text(params.get('repo')),
		since: oneOf(SINCE_FILTERS, params.get('since'), 'any'),
		archived: params.get('archived') === '1'
	};
}

/** Builds the `ListJobsPage` request; `since` is measured back from `nowMs`. */
export function toRequest(f: JobFilters, nowMs: number): MessageInitShape<typeof ListJobsPageRequestSchema> {
	return {
		...(f.status === 'all' ? {} : { state: STATE[f.status] }),
		...(f.box === '' ? {} : { box: f.box }),
		...(f.repo === '' ? {} : { repo: f.repo }),
		...(f.since === 'any' ? {} : { sinceMs: BigInt(nowMs - SINCE_MS[f.since]) }),
		archived: f.archived
	};
}

/** True when any filter other than the tab is set. */
export function isFiltered(f: JobFilters): boolean {
	return f.status !== 'all' || f.box !== '' || f.repo !== '' || f.since !== 'any';
}

/** The server returns at most this many jobs. */
export const JOBS_CAP = 100;
