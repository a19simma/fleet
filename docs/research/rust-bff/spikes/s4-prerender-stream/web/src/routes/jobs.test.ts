import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, test } from 'vitest';

const ROUTES = new URL('.', import.meta.url).pathname;
const read = (rel: string) => readFileSync(join(ROUTES, rel), 'utf8');
const DETAIL = '(app)/jobs/[id]/+page.svelte';
const TIMING = '(app)/jobs/[id]/timing/+page.svelte';

describe('job routes', () => {
	test('job_routes_opt_out_of_prerender_for_fallback', () => {
		expect(read('(app)/jobs/[id]/+layout.js')).toMatch(/export const prerender = false;/u);
	});

	test('job_routes_never_render_html', () => {
		for (const rel of [DETAIL, TIMING]) expect(read(rel), rel).not.toContain('{@html');
	});

	test('job_detail_renders_meta_stats_transcript_and_toggle', () => {
		const src = read(DETAIL);
		for (const part of [
			'new JobPage(',
			"page.url.searchParams.getAll('raw')",
			'id="job-meta"',
			'id="job-summary"',
			'id="transcript"',
			'id="raw-toggle"',
			'{d.transcript.cutText}',
			'<EmptyState title={d.empty} />',
			'aria-label="Raw transcript"',
			'aria-label="Transcript entries"',
			'<ErrorState status={ctl.error}',
			"{ label: 'Pull request', snippet: prLink }"
		]) {
			expect(src, part).toContain(part);
		}
	});

	test('job_detail_links_pr_only_when_pr_link', () => {
		const src = read(DETAIL);
		expect(src).toMatch(/\{#if job\.prLink && job\.prUrl !== null\}\s*<a href=\{job\.prUrl\} rel="noreferrer"/u);
		expect(src.match(/href=\{job\.prUrl\}/gu)).toHaveLength(1);
	});

	test('job_timing_renders_summary_rows_and_follows', () => {
		const src = read(TIMING);
		for (const part of [
			'new TimingPage(',
			'connectFollowTransport(',
			'browserTimer',
			'taskFromSearch(page.url.searchParams)',
			'id="timing-summary"',
			'id="breakdown"',
			'id="tasks"',
			'id="task-log"',
			'id="stream-state"',
			'<StatusBadge status={r.status} />',
			'Log stream interrupted. Reload to see the latest output.',
			'Log cut at the server limit.',
			'Select a task to see its log.',
			'No shell tasks reported.',
			'<ErrorState status={ctl.error}'
		]) {
			expect(src, part).toContain(part);
		}
	});

	test('job_timing_stops_follower_on_unmount', () => {
		const src = read(TIMING);
		expect(src).toMatch(/onDestroy\(\(\) => ctl\.dispose\(\)\)/u);
	});

	test('job_timing_task_links_only_for_valid_ids', () => {
		const src = read(TIMING);
		expect(src).toMatch(/\{#if isTaskId\(r\.id\)\}\s*<a href="\?task=\{r\.id\}"/u);
	});
});
