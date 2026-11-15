import { getJson, isCount, isOptString, isRecord } from './api.js';
import { isStatus, type Status } from './console/index.js';

/** One row of `GET /api/boxes`. */
export interface BoxRow {
	readonly name: string;
	readonly status: Status;
	readonly never: boolean;
	readonly version: string;
	readonly heartbeatAgeS: number | null;
	readonly busy: boolean;
	readonly jobId: string | null;
}

/** Body of a 200 from `GET /api/boxes`. */
export interface Boxes {
	readonly asOfMs: number;
	readonly needsMe: number;
	readonly rows: readonly BoxRow[];
}

/** One row of `GET /api/jobs`. */
export interface JobRow {
	readonly id: string;
	readonly status: Status;
	readonly box: string;
	readonly repo: string;
	readonly createdMs: number;
	readonly durationS: number | null;
}

/** Body of a 200 from `GET /api/jobs`. */
export interface Jobs {
	readonly filtered: boolean;
	readonly capped: boolean;
	readonly nowMs: number;
	readonly rows: readonly JobRow[];
}

/** Status filter values in filter-bar order; `all` is the default. */
export const STATUS_FILTERS = ['all', 'running', 'queued', 'failed', 'lost', 'done', 'inactive'] as const;
/** Age filter values; `any` is the default. */
export const SINCE_FILTERS = ['any', '24h', '7d', '30d'] as const;

/** A status filter value. */
export type StatusFilter = (typeof STATUS_FILTERS)[number];
/** An age filter value. */
export type SinceFilter = (typeof SINCE_FILTERS)[number];

/** Longest `box` or `repo` filter, in bytes of printable ASCII; the BFF's `MAX_FILTER_TEXT`. */
export const MAX_FILTER_TEXT = 200;
/** Longest search string read, in UTF-16 code units; the BFF's `MAX_JOBS_QUERY`. */
export const MAX_JOBS_QUERY = 2048;

/** The `/jobs` filters, each already checked against the BFF's rules. */
export interface JobFilters {
	readonly status: StatusFilter;
	readonly box: string;
	readonly repo: string;
	readonly since: SinceFilter;
	readonly archived: boolean;
}

/** No filter set: the active job list. */
export const DEFAULT_FILTERS: JobFilters = { status: 'all', box: '', repo: '', since: 'any', archived: false };

/** Labels for the status select. */
export const STATUS_OPTIONS: readonly { value: StatusFilter; label: string }[] = [
	{ value: 'all', label: 'All' },
	{ value: 'running', label: 'Running' },
	{ value: 'queued', label: 'Queued' },
	{ value: 'failed', label: 'Failed' },
	{ value: 'lost', label: 'Lost' },
	{ value: 'done', label: 'Done' },
	{ value: 'inactive', label: 'Inactive' }
];

/** Labels for the age select. */
export const SINCE_OPTIONS: readonly { value: SinceFilter; label: string }[] = [
	{ value: 'any', label: 'Any time' },
	{ value: '24h', label: 'Last 24 hours' },
	{ value: '7d', label: 'Last 7 days' },
	{ value: '30d', label: 'Last 30 days' }
];

function only(params: URLSearchParams, key: string): string | undefined {
	const all = params.getAll(key);
	return all.length === 1 ? all[0] : undefined;
}

function closed<T extends string>(list: readonly T[], value: string | undefined, fallback: T): T {
	return list.find((v) => v === value) ?? fallback;
}

/** True when `v` is a `box` or `repo` filter the BFF accepts: printable ASCII, unpadded, at most {@link MAX_FILTER_TEXT}. */
export function isFilterText(v: string): boolean {
	return v.length <= MAX_FILTER_TEXT && /^[\x20-\x7e]*$/u.test(v) && !v.startsWith(' ') && !v.endsWith(' ');
}

/**
 * Reads the `/jobs` filters from `search` (`location.search`).
 *
 * Each key keeps its value only when it appears once and passes the BFF's rule; any other value,
 * a repeated key, or a search over {@link MAX_JOBS_QUERY} reads as the default. Unknown keys are dropped.
 */
export function parseJobFilters(search: string): JobFilters {
	if (search.length > MAX_JOBS_QUERY) return DEFAULT_FILTERS;
	const params = new URLSearchParams(search);
	const text = (key: string) => {
		const v = only(params, key);
		return v !== undefined && isFilterText(v) ? v : '';
	};
	return {
		status: closed(STATUS_FILTERS, only(params, 'status'), 'all'),
		box: text('box'),
		repo: text('repo'),
		since: closed(SINCE_FILTERS, only(params, 'since'), 'any'),
		archived: only(params, 'archived') === '1'
	};
}

/** The query string for `f` holding only the keys set away from their default, or `''`. */
export function filterQuery(f: JobFilters): string {
	const params = new URLSearchParams();
	if (f.status !== 'all') params.set('status', f.status);
	if (f.box !== '') params.set('box', f.box);
	if (f.repo !== '') params.set('repo', f.repo);
	if (f.since !== 'any') params.set('since', f.since);
	if (f.archived) params.set('archived', '1');
	const q = params.toString();
	return q === '' ? '' : `?${q}`;
}

/** The `/jobs` page address for `f`. */
export function jobsHref(f: JobFilters): string {
	return `/jobs${filterQuery(f)}`;
}

/** The `GET /api/jobs` address for `f`. */
export function jobsApiPath(f: JobFilters): string {
	return `/api/jobs${filterQuery(f)}`;
}

function isMs(v: unknown): v is number {
	return typeof v === 'number' && Number.isSafeInteger(v);
}

function parseBoxRow(v: unknown): BoxRow | undefined {
	if (!isRecord(v)) return undefined;
	const { name, status, never, version, heartbeatAgeS, busy, jobId } = v;
	if (typeof name !== 'string' || typeof status !== 'string' || !isStatus(status)) return undefined;
	if (typeof never !== 'boolean' || typeof version !== 'string' || typeof busy !== 'boolean') return undefined;
	if (!(heartbeatAgeS === null || isCount(heartbeatAgeS)) || !isOptString(jobId)) return undefined;
	return { name, status, never, version, heartbeatAgeS, busy, jobId };
}

/** The `GET /api/boxes` body, or `undefined` when it is off the contract shape. */
export function parseBoxes(v: unknown): Boxes | undefined {
	if (!isRecord(v) || !isCount(v.asOfMs) || !isCount(v.needsMe) || !Array.isArray(v.rows)) return undefined;
	const rows = v.rows.map(parseBoxRow);
	if (rows.some((r) => r === undefined)) return undefined;
	return { asOfMs: v.asOfMs, needsMe: v.needsMe, rows: rows.filter((r) => r !== undefined) };
}

function parseJobRow(v: unknown): JobRow | undefined {
	if (!isRecord(v)) return undefined;
	const { id, status, box, repo, createdMs, durationS } = v;
	if (typeof id !== 'string' || typeof status !== 'string' || !isStatus(status)) return undefined;
	if (typeof box !== 'string' || typeof repo !== 'string' || !isCount(createdMs)) return undefined;
	if (!(durationS === null || isCount(durationS))) return undefined;
	return { id, status, box, repo, createdMs, durationS };
}

/** The `GET /api/jobs` body, or `undefined` when it is off the contract shape. */
export function parseJobs(v: unknown): Jobs | undefined {
	if (!isRecord(v) || typeof v.filtered !== 'boolean' || typeof v.capped !== 'boolean' || !isMs(v.nowMs) || !Array.isArray(v.rows)) {
		return undefined;
	}
	const rows = v.rows.map(parseJobRow);
	if (rows.some((r) => r === undefined)) return undefined;
	return { filtered: v.filtered, capped: v.capped, nowMs: v.nowMs, rows: rows.filter((r) => r !== undefined) };
}

/** Outcome of one list read. */
export type ListResult<T> =
	| { readonly kind: 'ok'; readonly body: T }
	| { readonly kind: 'signed-out'; readonly href: string }
	| { readonly kind: 'error'; readonly status: 403 | 404 | 500 | 503 }
	| { readonly kind: 'aborted' };

async function load<T>(fetchFn: typeof fetch, apiPath: string, path: string, parse: (v: unknown) => T | undefined, signal?: AbortSignal): Promise<ListResult<T>> {
	const r = await getJson(fetchFn, apiPath, path, signal);
	if (r.kind !== 'ok') return r;
	const body = parse(r.body);
	return body === undefined ? { kind: 'error', status: 500 } : { kind: 'ok', body };
}

/** Reads `GET /api/boxes` for the page at `path`. Errors follow `getJson`; a body off the shape reads as 500. */
export function loadBoxes(fetchFn: typeof fetch, path: string, signal?: AbortSignal): Promise<ListResult<Boxes>> {
	return load(fetchFn, '/api/boxes', path, parseBoxes, signal);
}

/** Reads `GET /api/jobs` with filters `f` for the page at `path`. Errors follow `getJson`; a body off the shape reads as 500. */
export function loadJobs(fetchFn: typeof fetch, f: JobFilters, path: string, signal?: AbortSignal): Promise<ListResult<Jobs>> {
	return load(fetchFn, jobsApiPath(f), path, parseJobs, signal);
}
