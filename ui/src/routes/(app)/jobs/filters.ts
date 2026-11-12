import type { MessageInitShape } from '@bufbuild/protobuf';
import type { JobState, ListJobsPageRequestSchema } from '#lib/gen/fleet/v1/fleet_pb.js';
import { isPlainText } from '#lib/text.js';
import { JOB_STATES, STATUS, type JobStatus } from '#lib/status.js';

/** A status filter value. */
export type StatusFilter = 'all' | JobStatus;

/** Status filter values offered by the Jobs filter bar. */
export const STATUS_FILTERS: readonly StatusFilter[] = ['all', ...JOB_STATES.map(([s]) => s)];
/** Time window filter values. */
export const SINCE_FILTERS = ['any', '24h', '7d', '30d'] as const;

/** One option of a filter select. */
export interface FilterOption {
	readonly value: string;
	readonly label: string;
}

/** Status select options, labelled from {@link STATUS}. */
export const STATUS_OPTIONS: readonly FilterOption[] = STATUS_FILTERS.map((value) => ({
	value,
	label: value === 'all' ? 'All' : STATUS[value].label
}));

/** Time window select options. */
export const SINCE_OPTIONS: readonly FilterOption[] = [
	{ value: 'any', label: 'Any' },
	{ value: '24h', label: '24 h' },
	{ value: '7d', label: '7 d' },
	{ value: '30d', label: '30 d' }
];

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

const STATE: ReadonlyMap<JobStatus, JobState> = new Map(JOB_STATES);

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
	return v.length > MAX_TEXT || !isPlainText(v) ? '' : v;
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
		...(f.status === 'all' ? {} : { state: STATE.get(f.status) }),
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
