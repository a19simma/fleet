import { getJson, isCount, isOptString, isRecord } from './api.js';

const MAX_I64 = 9_223_372_036_854_775_807n;

/** One labelled figure in a stats list. */
export interface Stat {
	readonly label: string;
	readonly value: string;
}

/** Job metadata from `GET /api/jobs/{id}`. */
export interface Job {
	readonly id: string;
	readonly status: string;
	readonly repo: string;
	readonly baseRef: string;
	readonly branch: string | null;
	readonly phase: string;
	readonly progress: string;
	readonly error: string | undefined;
	readonly prUrl: string | null;
	readonly prLink: boolean;
	readonly createdMs: number;
	readonly prompt: string;
}

/** Run summary; each figure is absent when the server did not report it. */
export interface JobSummary {
	readonly turns: number | undefined;
	readonly durationMs: number | undefined;
	readonly toolCalls: number | undefined;
	readonly toolErrors: number | undefined;
	readonly costEstUsd: number | undefined;
	readonly stopReason: string | undefined;
}

/** The bounded transcript lines and the cut notice. */
export interface Transcript {
	readonly lines: readonly string[];
	readonly cut: boolean;
	readonly cutText: string;
}

/** Everything the job detail page renders. */
export interface JobDetail {
	readonly job: Job;
	readonly summary: readonly Stat[];
	readonly nowMs: number;
	readonly raw: boolean;
	readonly transcript: Transcript;
	readonly empty: string | undefined;
}

/** What the page does after reading the job. */
export type JobResult =
	| { readonly kind: 'ok'; readonly detail: JobDetail }
	| { readonly kind: 'signed-out'; readonly href: string }
	| { readonly kind: 'error'; readonly status: 403 | 404 | 500 | 503 }
	| { readonly kind: 'aborted' };

/** True for a positive decimal i64 without leading zeros, the shape the BFF accepts. */
export function isJobId(id: string): boolean {
	return /^[1-9][0-9]{0,18}$/u.test(id) && BigInt(id) <= MAX_I64;
}

/** The page title for job `id`; a malformed id or a 404 reads as not found, so the raw route param never reaches the title. */
export function jobTitle(prefix: string, id: string, error: number | undefined): string {
	return isJobId(id) && error !== 404 ? `${prefix} ${id} · Fleet` : 'Not found · Fleet';
}

/** The BFF path for job `id`; carries `?raw=1` only for the raw view. */
export function jobApiPath(id: string, raw: boolean): string {
	return raw ? `/api/jobs/${id}?raw=1` : `/api/jobs/${id}`;
}

/** Whole seconds from milliseconds, as `12s`. */
export function seconds(ms: number): string {
	return `${Math.round(ms / 1000)}s`;
}

/** US dollars to two places, as `$1.25`. */
export function usd(amount: number): string {
	return `$${amount.toFixed(2)}`;
}

/** The reported summary figures in fleet-ui order and wording; absent figures are left out. */
export function summaryStats(s: JobSummary | undefined): Stat[] {
	if (s === undefined) return [];
	const pairs: [string, string | undefined][] = [
		['Turns', s.turns?.toString()],
		['Duration', s.durationMs === undefined ? undefined : seconds(s.durationMs)],
		['Tool calls', s.toolCalls?.toString()],
		['Tool errors', s.toolErrors?.toString()],
		['Cost (est.)', s.costEstUsd === undefined ? undefined : usd(s.costEstUsd)],
		['Stop reason', s.stopReason]
	];
	return pairs.flatMap(([label, value]) => (value === undefined ? [] : [{ label, value }]));
}

function optCount(v: unknown): number | undefined | false {
	if (v === null) return undefined;
	return isCount(v) ? v : false;
}

function parseSummary(v: unknown): JobSummary | undefined | false {
	if (v === null) return undefined;
	if (!isRecord(v)) return false;
	const turns = optCount(v.turns);
	const durationMs = optCount(v.durationMs);
	const toolCalls = optCount(v.toolCalls);
	const toolErrors = optCount(v.toolErrors);
	const cost = v.costEstUsd;
	if (turns === false || durationMs === false || toolCalls === false || toolErrors === false) return false;
	if (cost !== null && (typeof cost !== 'number' || !Number.isFinite(cost))) return false;
	if (!isOptString(v.stopReason)) return false;
	return { turns, durationMs, toolCalls, toolErrors, costEstUsd: cost ?? undefined, stopReason: v.stopReason ?? undefined };
}

function parseJob(v: unknown): Job | undefined {
	if (!isRecord(v)) return undefined;
	const { id, status, repo, baseRef, branch, phase, progress, error, prUrl, prLink, createdMs, prompt } = v;
	for (const s of [id, status, repo, baseRef, phase, progress, prompt]) if (typeof s !== 'string') return undefined;
	if (!isOptString(branch) || !isOptString(error) || !isOptString(prUrl) || typeof prLink !== 'boolean' || !isCount(createdMs)) return undefined;
	return {
		id: id as string,
		status: status as string,
		repo: repo as string,
		baseRef: baseRef as string,
		branch,
		phase: phase as string,
		progress: progress as string,
		error: error ?? undefined,
		prUrl,
		prLink,
		createdMs,
		prompt: prompt as string
	};
}

function parseTranscript(v: unknown): Transcript | undefined {
	if (!isRecord(v) || !Array.isArray(v.lines) || typeof v.cut !== 'boolean' || typeof v.cutText !== 'string') return undefined;
	if (!v.lines.every((l) => typeof l === 'string')) return undefined;
	return { lines: v.lines as string[], cut: v.cut, cutText: v.cutText };
}

/** The detail in a 200 body, or undefined off the contract shape. */
export function parseJobDetail(v: unknown): JobDetail | undefined {
	if (!isRecord(v)) return undefined;
	const job = parseJob(v.job);
	const summary = parseSummary(v.summary);
	const transcript = parseTranscript(v.transcript);
	if (job === undefined || summary === false || transcript === undefined) return undefined;
	if (typeof v.nowMs !== 'number' || !Number.isInteger(v.nowMs) || typeof v.raw !== 'boolean' || !isOptString(v.empty)) return undefined;
	return { job, summary: summaryStats(summary), nowMs: v.nowMs, raw: v.raw, transcript, empty: v.empty ?? undefined };
}

/**
 * Reads job `id` for the page at `path`; an id off the BFF shape is 404 with no request.
 *
 * Errors follow {@link getJson}; a body off the contract shape reads as 500.
 */
export async function loadJob(fetchFn: typeof fetch, id: string, raw: boolean, path: string, signal?: AbortSignal): Promise<JobResult> {
	if (!isJobId(id)) return { kind: 'error', status: 404 };
	const r = await getJson(fetchFn, jobApiPath(id, raw), path, signal);
	if (r.kind !== 'ok') return r;
	const detail = parseJobDetail(r.body);
	return detail === undefined ? { kind: 'error', status: 500 } : { kind: 'ok', detail };
}
