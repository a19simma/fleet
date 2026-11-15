import { describe, expect, test } from 'vitest';
import {
	DEFAULT_FILTERS,
	MAX_FILTER_TEXT,
	MAX_JOBS_QUERY,
	type JobFilters,
	filterQuery,
	jobsApiPath,
	jobsHref,
	loadBoxes,
	loadJobs,
	parseBoxes,
	parseJobFilters,
	parseJobs
} from './lists.js';
import { BoxesPage, JobsPage } from './lists.svelte.js';

const BOX = { name: 'box-a', status: 'running', never: false, version: '1.2.3', heartbeatAgeS: 4, busy: true, jobId: '42' };
const BOXES = { asOfMs: 1_000, needsMe: 0, rows: [BOX] };
const JOB = { id: '42', status: 'done', box: 'box-a', repo: 'acme/app', createdMs: 1_000, durationS: null };
const JOBS = { filters: DEFAULT_FILTERS, filtered: false, capped: false, nowMs: 2_000, rows: [JOB] };

function fake(status: number, reply: unknown) {
	const calls: string[] = [];
	const fn = (async (input: RequestInfo | URL) => {
		calls.push(String(input));
		return new Response(JSON.stringify(reply), { status, headers: { 'content-type': 'application/json' } });
	}) as typeof fetch;
	return { fn, calls };
}

const f = (over: Partial<JobFilters>): JobFilters => ({ ...DEFAULT_FILTERS, ...over });

describe('job filters from location.search', () => {
	const rows: [string, string, JobFilters][] = [
		['empty', '', DEFAULT_FILTERS],
		['bare question mark', '?', DEFAULT_FILTERS],
		['every key set', '?status=failed&box=b-1&repo=acme%2Fapp&since=7d&archived=1', f({ status: 'failed', box: 'b-1', repo: 'acme/app', since: '7d', archived: true })],
		['plus is space inside', '?repo=a+b', f({ repo: 'a b' })],
		['explicit defaults', '?status=all&since=any&archived=0', DEFAULT_FILTERS],
		['status case variant', '?status=FAILED', DEFAULT_FILTERS],
		['status decorated', '?status=failed%20', DEFAULT_FILTERS],
		['status unknown', '?status=needs-me', DEFAULT_FILTERS],
		['since unknown', '?since=1h', DEFAULT_FILTERS],
		['archived true word', '?archived=true', DEFAULT_FILTERS],
		['repeated status', '?status=failed&status=done', DEFAULT_FILTERS],
		['repeated box', '?box=a&box=b', DEFAULT_FILTERS],
		['unknown key dropped', '?evil=1&status=done', f({ status: 'done' })],
		['proto key dropped', '?__proto__=x', DEFAULT_FILTERS],
		['CR', '?box=a%0Db', DEFAULT_FILTERS],
		['CRLF', '?box=a%0D%0Ab', DEFAULT_FILTERS],
		['LF raw', '?box=a\nb', DEFAULT_FILTERS],
		['NUL', '?box=a%00b', DEFAULT_FILTERS],
		['tab', '?repo=a%09b', DEFAULT_FILTERS],
		['DEL', '?repo=a%7Fb', DEFAULT_FILTERS],
		['NEL', '?box=a%C2%85b', DEFAULT_FILTERS],
		['U+2028', '?box=a%E2%80%A8b', DEFAULT_FILTERS],
		['bidi override', '?repo=a%E2%80%AEb', DEFAULT_FILTERS],
		['non-ASCII', '?repo=caf%C3%A9', DEFAULT_FILTERS],
		['invalid UTF-8', '?repo=%FF', DEFAULT_FILTERS],
		['leading space', '?box=%20a', DEFAULT_FILTERS],
		['trailing space', '?box=a+', DEFAULT_FILTERS],
		['backslash kept as text', '?repo=a%5Cb', f({ repo: 'a\\b' })],
		['userinfo-like kept as text', '?repo=u%40h%3Ap', f({ repo: 'u@h:p' })],
		['IPv6-like kept as text', '?box=%5B%3A%3A1%5D', f({ box: '[::1]' })],
		['at the cap', `?box=${'a'.repeat(MAX_FILTER_TEXT)}`, f({ box: 'a'.repeat(MAX_FILTER_TEXT) })],
		['over the cap', `?box=${'a'.repeat(MAX_FILTER_TEXT + 1)}`, DEFAULT_FILTERS],
		['search over the cap', `?status=done&repo=${'a'.repeat(MAX_JOBS_QUERY)}`, DEFAULT_FILTERS]
	];
	for (const [name, search, want] of rows) {
		test(`filters_${name.replaceAll(' ', '_')}`, () => {
			expect(parseJobFilters(search)).toEqual(want);
		});
	}

	test('filter_query_sends_only_set_keys', () => {
		expect(filterQuery(DEFAULT_FILTERS)).toBe('');
		expect(jobsApiPath(DEFAULT_FILTERS)).toBe('/api/jobs');
		expect(jobsHref(f({ archived: true }))).toBe('/jobs?archived=1');
		expect(jobsApiPath(f({ status: 'lost', box: 'b', repo: 'a b+c', since: '24h' }))).toBe('/api/jobs?status=lost&box=b&repo=a+b%2Bc&since=24h');
	});

	test('filter_query_round_trips', () => {
		const want = f({ status: 'queued', box: 'x&y=z', repo: 'a/b%c', since: '30d', archived: true });
		expect(parseJobFilters(filterQuery(want))).toEqual(want);
	});
});

describe('list bodies', () => {
	test('boxes_body_parses_and_rejects_off_shape', () => {
		expect(parseBoxes(BOXES)).toEqual(BOXES);
		expect(parseBoxes({ ...BOXES, rows: [{ ...BOX, heartbeatAgeS: null, jobId: null }] })?.rows[0]?.jobId).toBeNull();
		for (const bad of [null, [], { ...BOXES, asOfMs: -1 }, { ...BOXES, rows: [{ ...BOX, status: 'odd' }] }, { ...BOXES, rows: [{ ...BOX, jobId: 4 }] }, { ...BOXES, rows: {} }]) {
			expect(parseBoxes(bad)).toBeUndefined();
		}
	});

	test('jobs_body_parses_and_rejects_off_shape', () => {
		expect(parseJobs(JOBS)).toEqual({ filtered: false, capped: false, nowMs: 2_000, rows: [JOB] });
		for (const bad of [{ ...JOBS, capped: 'no' }, { ...JOBS, nowMs: 1.5 }, { ...JOBS, rows: [{ ...JOB, createdMs: '1' }] }, { ...JOBS, rows: [{ ...JOB, durationS: -1 }] }]) {
			expect(parseJobs(bad)).toBeUndefined();
		}
	});

	test('boxes_load_reads_api_boxes', async () => {
		const x = fake(200, BOXES);
		expect(await loadBoxes(x.fn, '/boxes')).toEqual({ kind: 'ok', body: BOXES });
		expect(x.calls).toEqual(['/api/boxes']);
	});

	test('jobs_load_reads_api_jobs_with_filters', async () => {
		const x = fake(200, JOBS);
		expect((await loadJobs(x.fn, f({ status: 'done' }), '/jobs?status=done')).kind).toBe('ok');
		expect(x.calls).toEqual(['/api/jobs?status=done']);
	});

	test('list_load_401_redirects_to_login', async () => {
		expect(await loadBoxes(fake(401, {}).fn, '/boxes')).toEqual({ kind: 'signed-out', href: '/login?next=%2Fboxes' });
		expect(await loadJobs(fake(401, {}).fn, DEFAULT_FILTERS, '/jobs?since=7d')).toEqual({ kind: 'signed-out', href: '/login?next=%2Fjobs%3Fsince%3D7d' });
	});

	test('list_load_off_shape_is_500', async () => {
		expect(await loadBoxes(fake(200, { rows: 1 }).fn, '/boxes')).toEqual({ kind: 'error', status: 500 });
		expect(await loadJobs(fake(200, {}).fn, DEFAULT_FILTERS, '/jobs')).toEqual({ kind: 'error', status: 500 });
	});
});

describe('list pages', () => {
	test('boxes_page_navigates_on_401_and_keeps_error_status', async () => {
		const went: string[] = [];
		const p = new BoxesPage(fake(401, {}).fn, (h) => went.push(h), () => '/boxes');
		await p.load();
		expect(went).toEqual(['/login?next=%2Fboxes']);
		const q = new BoxesPage(fake(503, {}).fn, (h) => went.push(h), () => '/boxes');
		await q.load();
		expect(q.error).toBe(503);
		expect(q.data).toBeUndefined();
	});

	test('jobs_page_reads_filters_from_search', async () => {
		const x = fake(200, JOBS);
		const p = new JobsPage(x.fn, () => undefined, () => '/jobs');
		await p.load('?archived=1&box=b-1&evil=%0A');
		expect(p.filters).toEqual(f({ archived: true, box: 'b-1' }));
		expect(x.calls).toEqual(['/api/jobs?box=b-1&archived=1']);
		expect(p.data?.rows).toEqual([JOB]);
		expect(p.error).toBeUndefined();
	});
});
