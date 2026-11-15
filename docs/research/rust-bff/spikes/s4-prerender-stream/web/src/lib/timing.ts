import { getJson, isCount, isOptString, isRecord } from './api.js';
import type { FollowState } from './follow.js';
import { isJobId, type Stat } from './job.js';

/** Longest task id the BFF accepts, in characters. */
export const MAX_TASK_ID = 64;

const TASK_ID = new RegExp(`^[A-Za-z0-9_.:-]{1,${String(MAX_TASK_ID)}}$`, 'u');

/** Status of one shell command. */
export type RowStatus = 'running' | 'done' | 'failed';

/** One shell command, times in job-relative milliseconds. */
export interface TimingRow {
	readonly id: string;
	readonly command: string;
	readonly background: boolean;
	readonly startMs: number;
	readonly endMs: number | undefined;
	readonly durationMs: number;
	readonly exit: number | undefined;
	readonly endedBy: string | undefined;
	readonly status: RowStatus;
}

/** The command picked with `?task=` and its log snapshot. */
export interface Selected {
	readonly id: string;
	readonly log: string;
	readonly cut: boolean;
	readonly live: boolean;
}

/** Everything the timing page renders. */
export interface Timing {
	readonly jobId: string;
	readonly summary: readonly Stat[];
	readonly rows: readonly TimingRow[];
	readonly selected: Selected | undefined;
}

/** Wall-clock split of one job, in milliseconds. */
export interface TimingSummary {
	readonly wallMs: number;
	readonly apiWaitMs: number;
	readonly toolMs: number;
	readonly shellMs: number;
	readonly idleMs: number;
	readonly overheadMs: number;
}

/** What the page does after reading the timing. */
export type TimingResult =
	| { readonly kind: 'ok'; readonly timing: Timing }
	| { readonly kind: 'signed-out'; readonly href: string }
	| { readonly kind: 'error'; readonly status: 403 | 404 | 500 | 503 }
	| { readonly kind: 'aborted' };

/** Words announced for each follow state, as fleet-ui `STREAM_LABELS`. */
export const STREAM_LABELS: Readonly<Record<FollowState, string>> = {
	idle: '',
	streaming: 'Streaming',
	ended: 'Ended',
	interrupted: 'Interrupted'
};

const ROW_STATUSES: ReadonlySet<string> = new Set(['running', 'done', 'failed']);

/** True for 1 to {@link MAX_TASK_ID} characters of `[A-Za-z0-9_.:-]`. */
export function isTaskId(id: string): boolean {
	return TASK_ID.test(id);
}

/** The one valid `task` in `search`, else undefined. */
export function taskFromSearch(search: URLSearchParams): string | undefined {
	const all = search.getAll('task');
	const [task] = all;
	return all.length === 1 && task !== undefined && isTaskId(task) ? task : undefined;
}

/** The BFF path for the timing of job `id`; `task` goes unencoded, as the BFF requires. */
export function timingApiPath(id: string, task: string | undefined): string {
	return task === undefined ? `/api/jobs/${id}/timing` : `/api/jobs/${id}/timing?task=${task}`;
}

/** Milliseconds as `1,234 ms`, grouped in thousands. */
export function formatMs(ms: number): string {
	return `${ms.toLocaleString('en-US')} ms`;
}

/** The summary in fleet-ui order and wording, values with a unit; none when the server reported none. */
export function timingSummary(s: TimingSummary | undefined): Stat[] {
	if (s === undefined) return [];
	return [
		{ label: 'Wall', value: formatMs(s.wallMs) },
		{ label: 'API wait', value: formatMs(s.apiWaitMs) },
		{ label: 'Tools', value: formatMs(s.toolMs) },
		{ label: 'Shell', value: formatMs(s.shellMs) },
		{ label: 'Idle', value: formatMs(s.idleMs) },
		{ label: 'Overhead', value: formatMs(s.overheadMs) }
	];
}

function parseSummary(v: unknown): TimingSummary | undefined | false {
	if (v === null) return undefined;
	if (!isRecord(v)) return false;
	const { wallMs, apiWaitMs, toolMs, shellMs, idleMs, overheadMs } = v;
	if (![wallMs, apiWaitMs, toolMs, shellMs, idleMs, overheadMs].every(isCount)) return false;
	return { wallMs, apiWaitMs, toolMs, shellMs, idleMs, overheadMs } as TimingSummary;
}

function parseRow(v: unknown): TimingRow | undefined {
	if (!isRecord(v)) return undefined;
	const { id, command, background, startMs, endMs, durationMs, exit, endedBy, status } = v;
	if (typeof id !== 'string' || typeof command !== 'string' || typeof background !== 'boolean') return undefined;
	if (!isCount(startMs) || !isCount(durationMs) || (endMs !== null && !isCount(endMs))) return undefined;
	if (exit !== null && (typeof exit !== 'number' || !Number.isInteger(exit))) return undefined;
	if (!isOptString(endedBy) || typeof status !== 'string' || !ROW_STATUSES.has(status)) return undefined;
	return { id, command, background, startMs, endMs: endMs ?? undefined, durationMs, exit: exit ?? undefined, endedBy: endedBy ?? undefined, status: status as RowStatus };
}

function parseSelected(v: unknown): Selected | undefined | false {
	if (v === null) return undefined;
	if (!isRecord(v)) return false;
	const { id, log, cut, live } = v;
	if (typeof id !== 'string' || typeof log !== 'string' || typeof cut !== 'boolean' || typeof live !== 'boolean') return false;
	return { id, log, cut, live };
}

/** The timing in a 200 body, or undefined off the contract shape. */
export function parseTiming(v: unknown): Timing | undefined {
	if (!isRecord(v) || typeof v.jobId !== 'string' || !Array.isArray(v.rows)) return undefined;
	const summary = parseSummary(v.summary);
	const selected = parseSelected(v.selected);
	const rows = v.rows.map(parseRow);
	if (summary === false || selected === false || rows.some((r) => r === undefined)) return undefined;
	return { jobId: v.jobId, summary: timingSummary(summary), rows: rows.filter((r) => r !== undefined), selected };
}

/**
 * Reads the timing of job `id` for the page at `path`, selecting `task` when it is a valid id.
 *
 * An id off the BFF shape is 404 with no request; an invalid `task` is dropped, never sent.
 */
export async function loadTiming(fetchFn: typeof fetch, id: string, task: string | undefined, path: string, signal?: AbortSignal): Promise<TimingResult> {
	if (!isJobId(id)) return { kind: 'error', status: 404 };
	const sent = task !== undefined && isTaskId(task) ? task : undefined;
	const r = await getJson(fetchFn, timingApiPath(id, sent), path, signal);
	if (r.kind !== 'ok') return r;
	const timing = parseTiming(r.body);
	return timing === undefined ? { kind: 'error', status: 500 } : { kind: 'ok', timing };
}
