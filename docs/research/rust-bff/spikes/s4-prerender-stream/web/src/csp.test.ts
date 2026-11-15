import { mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import { afterAll, beforeAll, describe, expect, test } from 'vitest';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const MARKER = 'http-equiv="content-security-policy" content="';
const STYLE_SRC_ATTR = "style-src-attr 'unsafe-hashes' 'sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo='";

let out = '';
let metas: string[][] = [];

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
	const pages = readdirSync(out).filter((f) => f.endsWith('.html'));
	expect(pages).toContain('200.html');
	metas = pages.map((f) => metaOf(readFileSync(join(out, f), 'utf8')));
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
