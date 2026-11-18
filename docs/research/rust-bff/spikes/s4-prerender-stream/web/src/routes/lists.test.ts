import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, test } from 'vitest';

const ROUTES = new URL('.', import.meta.url).pathname;
const read = (rel: string) => readFileSync(join(ROUTES, rel), 'utf8');
const BOXES = '(app)/boxes/+page.svelte';
const JOBS = '(app)/jobs/+page.svelte';
const LOGIN = 'login/+page.svelte';

describe('login, boxes and jobs routes', () => {
	test('boxes_needs_me_sr_label_is_followed_by_a_space', () => {
		const src = read(BOXES);
		expect(src).toContain('<span class="sr-only">Warning:</span> {d.needsMe}');
		expect(src).not.toContain('<span class="sr-only">Warning: </span>');
	});

	test('login_page_loads_passkey_script_with_its_hooks', () => {
		const src = read(LOGIN);
		for (const part of [
			'<script src="/static/passkey.js" defer></script>',
			'id="app" data-mode="login"',
			'id="passkey-form" method="post"',
			'id="username"',
			'id="status"',
			'components/NeedsJs.svelte'
		]) {
			expect(src).toContain(part);
		}
		expect(src.match(/<script\b/gu)?.length).toBe(2);
	});

	test('login_page_sits_outside_the_session_shell', () => {
		expect(() => read('login/+layout.svelte')).toThrow();
		expect(read(LOGIN)).not.toContain('loadSession');
	});

	test('list_pages_load_after_mount_from_api', () => {
		expect(read(BOXES)).toContain('new BoxesPage(');
		const jobs = read(JOBS);
		expect(jobs).toContain('new JobsPage(');
		expect(jobs).toContain('ctl.load(location.search');
		expect(read(BOXES)).toContain('onMount(');
	});

	test('list_pages_never_read_url_at_prerender_or_render_html', () => {
		for (const rel of [BOXES, JOBS, LOGIN]) {
			const src = read(rel);
			for (const bad of ['{@html', 'page.url', 'searchParams', 'localStorage', 'console.']) expect(src, `${rel} ${bad}`).not.toContain(bad);
		}
	});

	test('list_pages_show_busy_loading_until_data_or_error', () => {
		for (const rel of [BOXES, JOBS]) {
			expect(read(rel), rel).toMatch(/\{:else\}\s*<p class="text-muted" aria-busy="true">Loading<\/p>\s*\{\/if\}/u);
		}
	});

	test('jobs_empty_hint_has_no_literal_backticks', () => {
		expect(read(JOBS)).not.toContain('`fleet submit`');
	});

	test('boxes_needs_me_summary_is_status_not_alert', () => {
		const src = read(BOXES);
		expect(src).not.toContain('<Notice kind="warning">');
		expect(src).toMatch(/<p id="needs-me" role="status"/u);
	});

	test('boxes_refresh_shows_on_error', () => {
		expect(read(BOXES)).toMatch(/\{:else if ctl\.error !== undefined\}\s*<a class="[^"]*min-h-6[^"]*" href="\/boxes" data-sveltekit-reload>Refresh<\/a>/u);
	});

	test('jobs_rows_stay_one_line_and_repo_truncates_with_title', () => {
		const src = read(JOBS);
		expect(src).toContain('<td><span class="block max-w-48 truncate" title={j.repo}>{j.repo}</span></td>');
		expect(src).toContain('<td class="font-mono text-meta whitespace-nowrap">');
		expect(src).toContain('<td class="whitespace-nowrap"><Time ms={j.createdMs} nowMs={d.nowMs} /></td>');
		expect(src).toContain('<td class="text-right tabular-nums whitespace-nowrap">');
	});

	test('login_status_takes_no_space_while_empty', () => {
		expect(read(LOGIN)).toContain('<p id="status" role="status" aria-live="polite" class="mt-3 min-h-5 text-small empty:mt-0 empty:min-h-0"></p>');
	});

	test('list_table_links_have_min_target', () => {
		for (const rel of [BOXES, JOBS]) {
			expect(read(rel), rel).toContain('<a class="inline-flex min-h-6 items-center font-mono text-meta" href="/jobs/{encodeURIComponent(');
		}
	});
});
