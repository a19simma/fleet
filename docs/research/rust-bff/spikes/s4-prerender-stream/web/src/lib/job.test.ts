import { describe, expect, test } from 'vitest';
import { isI64Id } from './api.js';
import { jobApiPath, jobTitle, loadJob, parseJobDetail, resultStats, summaryStats } from './job.js';
import { JobPage } from './job.svelte.js';

const JOB = {
	id: '42',
	status: 'running',
	repo: 'acme/app',
	baseRef: 'main',
	branch: 'fleet/42',
	phase: 'coding',
	progress: '3/5',
	error: null,
	prUrl: 'https://example.test/pr/1',
	prLink: true,
	createdMs: 1_000,
	prompt: 'Fix <b>it</b>'
};
const SUMMARY = { turns: 7, durationMs: 12_400, toolCalls: 9, toolErrors: 1, costEstUsd: 0.5, stopReason: 'end_turn' };

const TOOL = { id: 'e-0', kind: 'Tool', title: 'Bash: ls', body: '{}', muted: false, open: false, result: 'failed', output: 'exit 2', stats: null };
const RESULT = { id: 'e-1', kind: 'Result', title: 'success', body: 'done', muted: false, open: true, result: null, output: null, stats: { turns: 3, durationMs: 1_500, costUsd: 0.25 } };
const TRANSCRIPT = { entries: [TOOL, RESULT], raw: 'a\nb', cut: false, cutText: '', failureId: 'e-0' };

function body(over: Record<string, unknown> = {}) {
	return { job: JOB, summary: SUMMARY, nowMs: 2_000, raw: false, transcript: TRANSCRIPT, empty: null, ...over };
}

function fake(status: number, reply: unknown) {
	const calls: string[] = [];
	const fn = (async (input: RequestInfo | URL) => {
		calls.push(String(input));
		return new Response(JSON.stringify(reply), { status, headers: { 'content-type': 'application/json' } });
	}) as typeof fetch;
	return { fn, calls };
}

describe('job detail', () => {
	test('job_id_shape', () => {
		expect(isI64Id('42')).toBe(true);
		expect(isI64Id('9223372036854775807')).toBe(true);
		for (const bad of ['', '0', '042', '9223372036854775808', '1a', '-1', ' 1', '1/2', '%31']) expect(isI64Id(bad), bad).toBe(false);
	});

	test('job_title_hides_invalid_id_in_every_state', () => {
		expect(jobTitle('Job', '<x>', undefined)).toBe('Not found · Fleet');
		expect(jobTitle('Job', '<x>', 500)).toBe('Not found · Fleet');
		expect(jobTitle('Job', '42', 404)).toBe('Not found · Fleet');
		expect(jobTitle('Job', '42', undefined)).toBe('Job 42 · Fleet');
		expect(jobTitle('Timing of', '42', 503)).toBe('Timing of 42 · Fleet');
	});

	test('job_api_path_sends_raw_only_when_set', () => {
		expect(jobApiPath('42', false)).toBe('/api/jobs/42');
		expect(jobApiPath('42', true)).toBe('/api/jobs/42?raw=1');
	});

	test('job_load_parses_meta_stats_and_transcript', async () => {
		const f = fake(200, body());
		const r = await loadJob(f.fn, '42', false, '/jobs/42');
		expect(f.calls).toEqual(['/api/jobs/42']);
		if (r.kind !== 'ok') throw new Error(r.kind);
		expect(r.detail.job).toEqual({ ...JOB, error: undefined });
		expect(r.detail.transcript).toEqual({
			entries: [
				{ ...TOOL, result: 'failed', output: 'exit 2', stats: [] },
				{ ...RESULT, result: undefined, output: undefined, stats: [{ label: 'Turns', value: '3' }, { label: 'Duration', value: '2s' }, { label: 'Cost', value: '$0.25' }] }
			],
			raw: 'a\nb',
			cut: false,
			cutText: '',
			failureId: 'e-0'
		});
		expect(r.detail.summary).toEqual([
			{ label: 'Turns', value: '7' },
			{ label: 'Duration', value: '12s' },
			{ label: 'Tool calls', value: '9' },
			{ label: 'Tool errors', value: '1' },
			{ label: 'Cost (est.)', value: '$0.50' },
			{ label: 'Stop reason', value: 'end_turn' }
		]);
		expect(r.detail.empty).toBeUndefined();
	});

	test('job_load_raw_sends_param', async () => {
		const f = fake(200, body({ raw: true }));
		const r = await loadJob(f.fn, '42', true, '/jobs/42?raw=1');
		expect(f.calls).toEqual(['/api/jobs/42?raw=1']);
		expect(r.kind === 'ok' && r.detail.raw).toBe(true);
	});

	test('job_summary_null_and_partial', () => {
		expect(summaryStats(undefined)).toEqual([]);
		expect(summaryStats({ turns: 0, durationMs: undefined, toolCalls: undefined, toolErrors: undefined, costEstUsd: undefined, stopReason: undefined })).toEqual([{ label: 'Turns', value: '0' }]);
	});

	test('job_load_summary_null_cut_and_empty', async () => {
		const f = fake(200, body({ summary: null, transcript: { entries: [], raw: '', cut: true, cutText: 'Transcript cut.', failureId: null }, empty: 'No transcript yet.' }));
		const r = await loadJob(f.fn, '42', false, '/jobs/42');
		if (r.kind !== 'ok') throw new Error(r.kind);
		expect(r.detail.summary).toEqual([]);
		expect(r.detail.transcript).toEqual({ entries: [], raw: '', cut: true, cutText: 'Transcript cut.', failureId: undefined });
		expect(r.detail.empty).toBe('No transcript yet.');
	});

	test('job_load_pr_link_false_keeps_url_text', async () => {
		const f = fake(200, body({ job: { ...JOB, prLink: false, prUrl: 'http://x.test' } }));
		const r = await loadJob(f.fn, '42', false, '/jobs/42');
		expect(r.kind === 'ok' && r.detail.job.prLink).toBe(false);
		expect(r.kind === 'ok' && r.detail.job.prUrl).toBe('http://x.test');
	});

	test('job_load_bad_id_is_404_without_fetch', async () => {
		const f = fake(200, body());
		expect(await loadJob(f.fn, '0x1', false, '/jobs/0x1')).toEqual({ kind: 'error', status: 404 });
		expect(f.calls).toEqual([]);
	});

	test('job_load_401_redirects_to_login', async () => {
		const f = fake(401, { error: 'unauthenticated' });
		expect(await loadJob(f.fn, '42', false, '/jobs/42?raw=1')).toEqual({ kind: 'signed-out', href: '/login?next=%2Fjobs%2F42%3Fraw%3D1' });
	});

	test('job_load_error_statuses', async () => {
		for (const [status, want] of [[403, 403], [404, 404], [503, 503], [400, 500], [500, 500]] as const) {
			expect(await loadJob(fake(status, {}).fn, '42', false, '/jobs/42'), String(status)).toEqual({ kind: 'error', status: want });
		}
	});

	test('job_load_bad_shape_is_500', async () => {
		for (const bad of [{}, body({ job: { ...JOB, prLink: 'yes' } }), body({ transcript: { lines: ['a'], cut: false, cutText: '' } }), body({ summary: { ...SUMMARY, turns: '7' } })]) {
			expect(await loadJob(fake(200, bad).fn, '42', false, '/jobs/42')).toEqual({ kind: 'error', status: 500 });
		}
	});

	test('job_transcript_entries_off_the_contract_are_500', () => {
		const tx = (over: Record<string, unknown>, top: Record<string, unknown> = {}) => body({ transcript: { ...TRANSCRIPT, entries: [{ ...TOOL, ...over }], failureId: null, ...top } });
		expect(parseJobDetail(tx({}))).toBeDefined();
		const cases: [string, unknown][] = [
			['id with a quote', tx({ id: 'e-0" onload="x' })],
			['id with a hash', tx({ id: '#e-0' })],
			['id with leading zero', tx({ id: 'e-01' })],
			['id empty', tx({ id: '' })],
			['kind unknown', tx({ kind: 'Script' })],
			['kind lower case', tx({ kind: 'tool' })],
			['title not string', tx({ title: 1 })],
			['body missing', tx({ body: undefined })],
			['muted not bool', tx({ muted: 'false' })],
			['result unknown', tx({ result: 'error' })],
			['output not string', tx({ output: 2 })],
			['stats not object', tx({ stats: [] })],
			['stats turns string', tx({ stats: { turns: '3', durationMs: null, costUsd: null } })],
			['stats cost missing', tx({ stats: { turns: 3, durationMs: null } })],
			['entries not array', tx({}, { entries: {} })],
			['raw missing', tx({}, { raw: undefined })],
			['failureId not an entry', tx({}, { failureId: 'e-9' })],
			['failureId not string', tx({}, { failureId: 0 })]
		];
		for (const [name, bad] of cases) expect(parseJobDetail(bad), name).toBeUndefined();
	});

	test('job_result_stats_format_and_skip_absent', () => {
		expect(resultStats(null)).toEqual([]);
		expect(resultStats({ turns: null, durationMs: null, costUsd: null })).toEqual([]);
		expect(resultStats({ turns: 0, durationMs: 499, costUsd: null })).toEqual([{ label: 'Turns', value: '0' }, { label: 'Duration', value: '0s' }]);
		expect(resultStats({ turns: null, durationMs: null, costUsd: 1 })).toEqual([{ label: 'Cost', value: '$1.00' }]);
	});

	test('job_page_401_navigates_and_404_sets_error', async () => {
		const went: string[] = [];
		const p = new JobPage(fake(401, {}).fn, (h) => went.push(h), () => '/jobs/42');
		await p.load('42', false);
		expect(went).toEqual(['/login?next=%2Fjobs%2F42']);
		const q = new JobPage(fake(404, {}).fn, (h) => went.push(h), () => '/jobs/42');
		await q.load('42', false);
		expect(q.error).toBe(404);
		expect(q.detail).toBeUndefined();
	});

	test('job_page_load_clears_error_and_detail_at_start', async () => {
		const replies = [new Response('{}', { status: 404 }), new Response(JSON.stringify(body()), { status: 200 })];
		const fn = ((_: RequestInfo | URL, init?: RequestInit) => {
			const r = replies.shift();
			return r === undefined ? new Promise<Response>((_res, rej) => init?.signal?.addEventListener('abort', () => rej(new DOMException('aborted', 'AbortError')))) : Promise.resolve(r);
		}) as typeof fetch;
		const p = new JobPage(fn, () => {}, () => '/jobs/42');
		await p.load('42', false);
		expect(p.error).toBe(404);
		await p.load('43', false);
		expect(p.detail?.job.id).toBe('42');
		const abort = new AbortController();
		const next = p.load('44', true, abort.signal);
		expect(p.error).toBeUndefined();
		expect(p.detail).toBeUndefined();
		abort.abort();
		await next;
	});

	test('job_page_load_sets_detail', async () => {
		const p = new JobPage(fake(200, body()).fn, () => {}, () => '/jobs/42');
		await p.load('42', false);
		expect(p.error).toBeUndefined();
		expect(p.detail?.job.id).toBe('42');
	});
});
