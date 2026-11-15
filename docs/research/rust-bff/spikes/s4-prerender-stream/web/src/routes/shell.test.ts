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
		for (const rel of ['+error.svelte', '(app)/+error.svelte']) {
			const src = read(rel);
			expect(src).toContain("from '#lib/console/components/ErrorState.svelte'");
			expect(src).toMatch(/<ErrorState status=\{page\.status\}/u);
		}
	});

	test('shell_app_layout_uses_kit_sidebar_needsjs_and_session', () => {
		const src = read('(app)/+layout.svelte');
		for (const part of ['components/Sidebar.svelte', 'components/NeedsJs.svelte', 'loadSession(', 'signOutAction="/logout"', 'csrf={session?.csrf}', 'location.assign(r.href)']) {
			expect(src).toContain(part);
		}
	});
});
