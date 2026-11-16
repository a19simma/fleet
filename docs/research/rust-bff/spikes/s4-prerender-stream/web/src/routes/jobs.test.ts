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
			'<Notice kind="warning">{d.transcript.cutText}</Notice>',
			'{#each d.transcript.entries as e (e.id)}',
			'<details open={e.open}',
			'href="#{d.transcript.failureId}">Jump to failure</a>',
			'{d.transcript.raw}</pre>',
			'<EmptyState title={d.empty} />',
			'aria-label="Raw transcript"',
			'aria-label="Transcript entries"',
			'<PageFailure status={ctl.error} />',
			"{ label: 'Pull request', snippet: prLink }"
		]) {
			expect(src, part).toContain(part);
		}
	});

	test('job_cut_notice_never_claims_raw_is_fuller', () => {
		const src = read(DETAIL);
		expect(src).not.toMatch(/full stream/u);
		expect(src).not.toContain('{d.transcript.lines');
		for (const rel of [DETAIL, TIMING]) expect(read(rel), rel).not.toContain('ErrorState');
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
			'<PageFailure status={ctl.error} />'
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

	test('job_pages_title_not_found_without_raw_id', () => {
		for (const rel of [DETAIL, TIMING]) {
			expect(read(rel), rel).toMatch(/<title>\{jobTitle\('[^']+', id, ctl\.error\)\}<\/title>/u);
		}
	});

	test('job_links_have_min_target', () => {
		const detail = read(DETAIL);
		for (const part of [
			'<a class="inline-flex min-h-6 items-center" href="{base}/timing">Timing</a>',
			'<a class="inline-flex min-h-6 items-center" href="/jobs">All jobs</a>',
			'<a id="raw-toggle" class="inline-flex min-h-6 items-center" href={base}>Pretty</a>',
			'<a id="raw-toggle" class="inline-flex min-h-6 items-center" href="{base}?raw=1">Raw</a>',
			'<a class="inline-flex min-h-6 items-center" href="#tx-end">Jump to end</a>'
		]) {
			expect(detail).toContain(part);
		}
		const timing = read(TIMING);
		expect(timing).toContain('<a class="inline-flex min-h-6 items-center" href={base}>Job</a>');
		expect(timing).toMatch(/<a href="\?task=\{r\.id\}" class="inline-flex min-h-6 items-center"/u);
	});

	test('job_timing_cells_title_and_nowrap', () => {
		const src = read(TIMING);
		expect(src.match(/<td class="max-w-\d+ truncate font-mono text-meta(?: sm:max-w-\d+)?" title=\{r\.command\}>\{r\.command\}<\/td>/gu)).toHaveLength(2);
		expect(src).toContain('<td class="font-mono text-meta whitespace-nowrap">');
	});

	test('job_timing_tasks_command_narrows_below_sm', () => {
		const src = read(TIMING);
		expect(src).toContain('<td class="max-w-32 truncate font-mono text-meta sm:max-w-48" title={r.command}>{r.command}</td>');
	});
});
