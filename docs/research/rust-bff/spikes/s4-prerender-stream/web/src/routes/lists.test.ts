import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, test } from 'vitest';

const ROUTES = new URL('.', import.meta.url).pathname;
const read = (rel: string) => readFileSync(join(ROUTES, rel), 'utf8');
const BOXES = '(app)/boxes/+page.svelte';
const JOBS = '(app)/jobs/+page.svelte';
const LOGIN = 'login/+page.svelte';

describe('login, boxes and jobs routes', () => {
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
		for (const rel of [BOXES, JOBS]) expect(read(rel), rel).toContain('onMount(');
	});

	test('list_pages_never_read_url_at_prerender_or_render_html', () => {
		for (const rel of [BOXES, JOBS, LOGIN]) {
			const src = read(rel);
			for (const bad of ['{@html', 'page.url', 'searchParams', 'localStorage', 'console.']) expect(src, `${rel} ${bad}`).not.toContain(bad);
		}
	});
});
