import { mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import { expect, test } from 'vitest';

const ROOT = fileURLToPath(new URL('..', import.meta.url));

function cssFiles(dir: string): string[] {
	return readdirSync(dir, { withFileTypes: true, recursive: true })
		.filter((e) => e.isFile() && e.name.endsWith('.css'))
		.map((e) => join(e.parentPath, e.name));
}

test('built_css_contains_kit_sidebar_token_utilities', { timeout: 120_000 }, () => {
	const vite = join(ROOT, 'node_modules/vite/bin/vite.js');
	const out = mkdtempSync(join(tmpdir(), 's4-styles-'));
	try {
		const run = spawnSync(process.execPath, [vite, 'build', '--logLevel', 'error'], {
			cwd: ROOT,
			encoding: 'utf8',
			timeout: 110_000,
			env: { ...process.env, S4_BUILD_OUT: out }
		});
		expect(run.status, run.stderr).toBe(0);
		const css = cssFiles(out)
			.map((f) => readFileSync(f, 'utf8'))
			.join('\n');
		expect(css).not.toMatch(/@import\s*['"]tailwindcss/u);
		for (const cls of ['.text-fg', '.text-muted', '.border-line', '.flex-col']) expect(css).toContain(cls);
		expect(css).toContain('--color-line');
	} finally {
		rmSync(out, { recursive: true, force: true });
	}
});
