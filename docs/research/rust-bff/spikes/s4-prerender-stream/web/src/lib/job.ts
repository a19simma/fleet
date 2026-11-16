import { getJson, httpError, isCount, isI64Id, isOptString, isRecord, type HttpError } from './api.js';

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

/** Kinds of transcript entry, as the BFF names them. */
export const ENTRY_KINDS = ['System', 'Thinking', 'Assistant', 'User', 'Tool', 'Result', 'Meta', 'Raw'] as const;

/** What one transcript entry shows. */
export type EntryKind = (typeof ENTRY_KINDS)[number];

/** One entry of the pretty transcript view the BFF builds. */
export interface Entry {
	readonly id: string;
	readonly kind: EntryKind;
	readonly title: string;
	readonly body: string;
	readonly muted: boolean;
	readonly open: boolean;
	readonly result: 'ok' | 'failed' | undefined;
	readonly output: string | undefined;
	readonly stats: readonly Stat[];
}

/** The built transcript: pretty entries, the raw text and the cut notice. */
export interface Transcript {
	readonly entries: readonly Entry[];
	readonly raw: string;
	readonly cut: boolean;
	readonly cutText: string;
	readonly failureId: string | undefined;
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
	| HttpError
	| { readonly kind: 'aborted' };

/** The page title for job `id`; a malformed id or a 404 reads as not found, so the raw route param never reaches the title. */
export function jobTitle(prefix: string, id: string, error: number | undefined): string {
	return isI64Id(id) && error !== 404 ? `${prefix} ${id} · Fleet` : 'Not found · Fleet';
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

const ENTRY_ID = /^e-(?:0|[1-9][0-9]{0,8})$/u;

function optFigure(v: unknown): number | undefined | false {
	if (v === null) return undefined;
	return typeof v === 'number' && Number.isFinite(v) ? v : false;
}

/** The Result figures in fleet-ui order and wording; absent figures are left out. */
export function resultStats(v: unknown): Stat[] | undefined {
	if (v === null) return [];
	if (!isRecord(v)) return undefined;
	const turns = optFigure(v.turns);
	const durationMs = optFigure(v.durationMs);
	const costUsd = optFigure(v.costUsd);
	if (turns === false || durationMs === false || costUsd === false) return undefined;
	const pairs: [string, string | undefined][] = [
		['Turns', turns?.toString()],
		['Duration', durationMs === undefined ? undefined : seconds(durationMs)],
		['Cost', costUsd === undefined ? undefined : usd(costUsd)]
	];
	return pairs.flatMap(([label, value]) => (value === undefined ? [] : [{ label, value }]));
}

function parseEntry(v: unknown): Entry | undefined {
	if (!isRecord(v)) return undefined;
	const { id, kind, title, body, muted, open, result, output } = v;
	if (typeof id !== 'string' || !ENTRY_ID.test(id)) return undefined;
	if (!ENTRY_KINDS.includes(kind as EntryKind) || typeof title !== 'string' || typeof body !== 'string') return undefined;
	if (typeof muted !== 'boolean' || typeof open !== 'boolean' || !isOptString(output)) return undefined;
	if (result !== null && result !== 'ok' && result !== 'failed') return undefined;
	const stats = resultStats(v.stats);
	if (stats === undefined) return undefined;
	return { id, kind: kind as EntryKind, title, body, muted, open, result: result ?? undefined, output: output ?? undefined, stats };
}

function parseTranscript(v: unknown): Transcript | undefined {
	if (!isRecord(v) || !Array.isArray(v.entries) || typeof v.raw !== 'string') return undefined;
	if (typeof v.cut !== 'boolean' || typeof v.cutText !== 'string' || !isOptString(v.failureId)) return undefined;
	const entries = v.entries.map(parseEntry);
	if (entries.some((e) => e === undefined)) return undefined;
	const failureId = v.failureId ?? undefined;
	if (failureId !== undefined && !entries.some((e) => e?.id === failureId)) return undefined;
	return { entries: entries as Entry[], raw: v.raw, cut: v.cut, cutText: v.cutText, failureId };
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
	if (!isI64Id(id)) return httpError(404);
	const r = await getJson(fetchFn, jobApiPath(id, raw), path, signal);
	if (r.kind !== 'ok') return r;
	const detail = parseJobDetail(r.body);
	return detail === undefined ? httpError(500) : { kind: 'ok', detail };
}
