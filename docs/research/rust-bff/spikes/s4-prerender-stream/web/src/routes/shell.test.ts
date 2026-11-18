import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, test } from 'vitest';

const ROUTES = new URL('.', import.meta.url).pathname;

function svelteFiles(dir: string): string[] {
	return readdirSync(dir, { withFileTypes: true }).flatMap((e) =>
		e.isDirectory() ? svelteFiles(join(dir, e.name)) : e.name.endsWith('.svelte') ? [join(dir, e.name)] : []
	);
}

const read = (rel: string) => readFileSync(join(ROUTES, rel), 'utf8');

describe('shell routes', () => {
	test('shell_routes_have_no_style_attribute', () => {
		const files = svelteFiles(ROUTES);
		expect(files.length).toBeGreaterThan(3);
		for (const f of files) expect(readFileSync(f, 'utf8'), f).not.toMatch(/\sstyle\s*=/u);
	});

	test('shell_error_pages_use_kit_error_state', () => {
		for (const [rel, status] of [['+error.svelte', /<ErrorState status=\{page\.status\}/u], ['(app)/+error.svelte', /<ErrorState \{status\}/u]] as const) {
			const src = read(rel);
			expect(src, rel).toContain("from '#lib/console/components/ErrorState.svelte'");
			expect(src, rel).toMatch(status);
		}
		expect(read('(app)/+error.svelte')).toContain('isHttpError(error) ? error.status : page.status');
	});

	test('shell_error_pages_retry_keeps_query', () => {
		for (const rel of ['+error.svelte', '(app)/+error.svelte', '(app)/+layout.svelte']) {
			expect(read(rel), rel).toContain('retryHref={page.url.pathname + page.url.search}');
		}
	});

	test('shell_needs_js_text_has_one_source', () => {
		for (const [rel, name] of [['login/+page.svelte', 'NEEDS_JS_SIGN_IN'], ['(app)/+layout.svelte', 'NEEDS_JS_PAGE']]) {
			const src = read(rel);
			expect(src, rel).toContain(`<NeedsJs message={${name}} />`);
			expect(src, rel).not.toMatch(/needs JavaScript in this browser/u);
		}
	});

	test('shell_app_layout_uses_kit_sidebar_needsjs_and_session', () => {
		const src = read('(app)/+layout.svelte');
		for (const part of ['components/Sidebar.svelte', 'components/NeedsJs.svelte', 'loadSession(', 'signOutAction="/logout"', 'csrf={session?.csrf}', 'location.assign(r.href)']) {
			expect(src).toContain(part);
		}
	});

	test('shell_app_layout_content_is_flex_col_with_gap', () => {
		const src = read('(app)/+layout.svelte');
		expect(src).toMatch(/<div class="flex flex-col gap-4">\s*<NeedsJs message=\{NEEDS_JS_PAGE\} \/>/u);
	});

	test('shell_root_layout_removes_fallback_notice_on_mount', () => {
		const src = read('+layout.svelte');
		expect(src).toContain("document.getElementById('needs-js')?.remove()");
		expect(src).toMatch(/onMount\(/u);
	});

	test('shell_app_layout_shares_session_context', () => {
		const src = read('(app)/+layout.svelte');
		expect(src).toContain('setContext(SESSION_CONTEXT, () => session)');
	});

	test('account_page_uses_kit_and_controller', () => {
		const src = read('(app)/account/+page.svelte');
		for (const part of [
			'components/CopyOnce.svelte',
			'components/Table.svelte',
			'components/EmptyState.svelte',
			'components/ErrorState.svelte',
			'getContext',
			'SESSION_CONTEXT',
			'new AccountPage(',
			'title="No API tokens"',
			'title="No passkeys"',
			'You cannot delete your only passkey.',
			'expires in {ctl.device.minutes} minutes',
			'maxlength={MAX_LABEL}',
			'{#if ctl.reloadFailed}<Notice kind="warning">',
			"pending={ctl.pending.has('create')}",
			"pending={ctl.pending.has('device')}"
		]) {
			expect(src).toContain(part);
		}
	});

	test('account_page_loads_only_after_the_session_check', () => {
		const src = read('(app)/account/+page.svelte');
		expect(src).not.toContain('onMount');
		expect(src).toMatch(/\$effect\(\(\) => \{\s*if \(!ready\) return;\s*const abort = new AbortController\(\);\s*void ctl\.load\(abort\.signal\);/u);
	});

	test('account_page_never_persists_or_logs_or_injects', () => {
		const src = read('(app)/account/+page.svelte');
		for (const bad of ['{@html', 'localStorage', 'sessionStorage', 'console.', 'history.', 'goto(', 'searchParams']) {
			expect(src).not.toContain(bad);
		}
	});

	test('account_page_badge_hint_and_dates', () => {
		const src = read('(app)/account/+page.svelte');
		expect(src).toContain('<StatusBadge status={t.status} label={tokenLabel(t.status)} />');
		expect(src).toContain('ctl.account?.passkeys.length === 1');
		expect(src).not.toContain('<= 1');
		expect(src).toContain('<time class="whitespace-nowrap" datetime={t.createdAt}>{displayDate(t.createdAt)}</time>');
		expect(src).toContain('<time class="whitespace-nowrap" datetime={p.createdAt}>{displayDate(p.createdAt)}</time>');
	});

	test('root_error_page_titles_by_status_and_links_jobs', () => {
		const src = read('+error.svelte');
		expect(src).toContain("<title>{page.status === 404 ? 'Not found' : 'Error'} · Fleet</title>");
		expect(src).toContain('<a class="inline-flex min-h-6 items-center" href="/jobs" data-sveltekit-reload>Go to jobs</a>');
	});
});
