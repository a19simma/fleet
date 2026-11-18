import { mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import { afterAll, beforeAll, describe, expect, test } from 'vitest';
import { NEEDS_JS_PAGE } from './lib/messages.js';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const MARKER = 'http-equiv="content-security-policy" content="';
const STYLE_SRC_ATTR = "style-src-attr 'unsafe-hashes' 'sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo='";

let out = '';
let metas: string[][] = [];
let pages: Record<string, string> = {};

const count = (html: string, needle: string) => html.split(needle).length - 1;

function metaOf(html: string): string[] {
	const at = html.indexOf(MARKER);
	expect(at).toBeGreaterThan(-1);
	const rest = html.slice(at + MARKER.length);
	return rest
		.slice(0, rest.indexOf('"'))
		.split(';')
		.map((d) => d.trim())
		.filter((d) => d.length > 0);
}

function named(meta: string[], name: string): string[] {
	return meta.filter((d) => d.split(/\s+/u)[0]?.toLowerCase() === name);
}

beforeAll(() => {
	const vite = join(ROOT, 'node_modules/vite/bin/vite.js');
	out = mkdtempSync(join(tmpdir(), 's4-csp-'));
	const run = spawnSync(process.execPath, [vite, 'build', '--logLevel', 'error'], {
		cwd: ROOT,
		encoding: 'utf8',
		timeout: 110_000,
		env: { ...process.env, S4_BUILD_OUT: out }
	});
	expect(run.status, run.stderr).toBe(0);
	pages = Object.fromEntries(
		readdirSync(out)
			.filter((f) => f.endsWith('.html'))
			.map((f) => [f, readFileSync(join(out, f), 'utf8')])
	);
	expect(Object.keys(pages)).toContain('200.html');
	metas = Object.values(pages).map(metaOf);
}, 120_000);

afterAll(() => {
	if (out) rmSync(out, { recursive: true, force: true });
});

describe('built meta csp', () => {
	test.each([
		['object-src', "object-src 'none'"],
		['base-uri', "base-uri 'none'"],
		['form-action', "form-action 'self'"],
		['img-src', "img-src 'self'"]
	])('meta_csp_has_%s', (name, directive) => {
		for (const meta of metas) expect(named(meta, name)).toEqual([directive]);
	});

	test('meta_csp_has_no_meta_ignored_directives', () => {
		for (const meta of metas)
			for (const name of ['frame-ancestors', 'report-uri', 'sandbox']) expect(named(meta, name)).toEqual([]);
	});

	test('meta_csp_style_src_attr_unchanged', () => {
		for (const meta of metas) expect(named(meta, 'style-src-attr')).toEqual([STYLE_SRC_ATTR]);
	});
});

describe('built shell', () => {
	test('app_html_shell_div_is_not_app', () => {
		const src = readFileSync(join(ROOT, 'src/app.html'), 'utf8');
		expect(src).not.toContain('id="app"');
		expect(src).toContain('<div id="shell">%sveltekit.body%</div>');
	});

	test('app_html_has_viewport_meta', () => {
		const src = readFileSync(join(ROOT, 'src/app.html'), 'utf8');
		expect(src).toContain('<meta name="viewport" content="width=device-width, initial-scale=1" />');
	});

	test('error_html_has_no_inline_style_and_shows_status', () => {
		const src = readFileSync(join(ROOT, 'src/error.html'), 'utf8');
		expect(src).not.toMatch(/<style\b/iu);
		expect(src).not.toMatch(/\sstyle\s*=/iu);
		for (const part of ['%sveltekit.status%', '%sveltekit.error.message%', '<meta name="viewport" content="width=device-width, initial-scale=1" />', 'href="/jobs"']) {
			expect(src).toContain(part);
		}
	});

	test('built_pages_have_at_most_one_app_id', () => {
		for (const [name, html] of Object.entries(pages)) expect(count(html, 'id="app"'), name).toBeLessThanOrEqual(1);
	});

	test('fallback_shell_has_needs_js_main_with_shared_copy', () => {
		const html = pages['200.html'] ?? '';
		const at = html.indexOf('<main id="needs-js"');
		expect(at).toBeGreaterThan(-1);
		const main = html.slice(at, html.indexOf('</main>', at));
		expect(main).toContain(NEEDS_JS_PAGE);
		expect(main).toContain('role="alert"');
		expect(count(html, '<main')).toBe(1);
		expect(html.indexOf('<div id="shell">')).toBeGreaterThan(at);
	});

	test('fallback_shell_has_fixed_title', () => {
		const html = pages['200.html'] ?? '';
		expect(count(html, '<title')).toBe(1);
		expect(html).toContain('<title>Fleet</title>');
	});

	test('prerendered_pages_have_exactly_one_title', () => {
		for (const [name, html] of Object.entries(pages)) expect(count(html, '<title'), name).toBe(1);
	});

	test('prerendered_main_app_is_not_busy', () => {
		for (const name of ['jobs.html', 'boxes.html']) {
			const html = pages[name] ?? '';
			const at = html.indexOf('<main id="app"');
			expect(at, name).toBeGreaterThan(-1);
			expect(html.slice(at, html.indexOf('>', at)), name).not.toContain('aria-busy');
		}
	});

	test('prerendered_pages_have_no_fallback_notice', () => {
		const others = Object.entries(pages).filter(([name]) => name !== '200.html');
		expect(others.length).toBeGreaterThan(0);
		for (const [name, html] of others) expect(html, name).not.toContain('id="needs-js"');
	});
});
