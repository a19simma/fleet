import { spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdtempSync, readFileSync, rmSync, symlinkSync, unlinkSync, writeFileSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it } from 'vitest';

const KIT = join(import.meta.dirname, '..', '..');
const SYNC = join(KIT, 'sync.mjs');
const DEST = join('web', 'src', 'lib', 'console');
const temps: string[] = [];

function fresh(): string {
	const d = mkdtempSync(join(tmpdir(), 'kit-sync-'));
	temps.push(d);
	return d;
}

function run(...args: string[]) {
	const r = spawnSync(process.execPath, [SYNC, ...args], { encoding: 'utf8', timeout: 30_000 });
	return { code: r.status, out: r.stdout, err: r.stderr };
}

afterEach(() => {
	for (const d of temps.splice(0)) rmSync(d, { recursive: true, force: true });
});

describe('sync.mjs', () => {
	it('checked-in manifest matches kit sources', () => {
		const r = run('--check-self');
		expect(r.err).toBe('');
		expect(r.code).toBe(0);
	});

	it('manifest lists shipped files only, sorted, with version', () => {
		const m = JSON.parse(readFileSync(join(KIT, 'manifest.json'), 'utf8')) as { version: string; files: Record<string, string> };
		const keys = Object.keys(m.files);
		expect(m.version).toBe('console-kit@0.0.0');
		expect(keys).toEqual([...keys].sort());
		expect(keys).toContain('tokens.css');
		expect(keys).toContain('hostile-ranges.ts');
		expect(keys).toContain('components/StatusBadge.svelte');
		expect(keys.some((k) => k.endsWith('.test.ts'))).toBe(false);
		expect(Object.values(m.files).every((h) => /^[0-9a-f]{64}$/.test(h))).toBe(true);
	});

	it('copies the set and a clean copy passes --check', () => {
		const t = fresh();
		expect(run(t).code).toBe(0);
		expect(readFileSync(join(t, DEST, 'tokens.css'))).toEqual(readFileSync(join(KIT, 'src', 'lib', 'tokens.css')));
		expect(readFileSync(join(t, DEST, 'manifest.json'), 'utf8')).toBe(readFileSync(join(KIT, 'manifest.json'), 'utf8'));
		const r = run('--check', t);
		expect(r.err).toBe('');
		expect(r.code).toBe(0);
	});

	it('accepts a relative target', () => {
		const t = fresh();
		const r = spawnSync(process.execPath, [SYNC, '.'], { cwd: t, encoding: 'utf8', timeout: 30_000 });
		expect(r.status).toBe(0);
		expect(run('--check', t).code).toBe(0);
	});

	it('--check names a one-byte drift', () => {
		const t = fresh();
		run(t);
		const p = join(t, DEST, 'status.ts');
		const b = readFileSync(p);
		b[0] = (b[0] ?? 0) ^ 1;
		writeFileSync(p, b);
		const r = run('--check', t);
		expect(r.code).toBe(1);
		expect(r.err).toBe('drift: status.ts\n');
	});

	it('--check names a missing file', () => {
		const t = fresh();
		run(t);
		unlinkSync(join(t, DEST, 'components', 'Button.svelte'));
		const r = run('--check', t);
		expect(r.code).toBe(1);
		expect(r.err).toBe('missing: components/Button.svelte\n');
	});

	it('--check names an extra file', () => {
		const t = fresh();
		run(t);
		writeFileSync(join(t, DEST, 'components', 'Extra.svelte'), 'x');
		const r = run('--check', t);
		expect(r.code).toBe(1);
		expect(r.err).toBe('extra: components/Extra.svelte\n');
	});

	it('refuses a symlink in the destination', () => {
		const t = fresh();
		run(t);
		const p = join(t, DEST, 'text.ts');
		unlinkSync(p);
		symlinkSync(join(KIT, 'src', 'lib', 'text.ts'), p);
		const r = run(t);
		expect(r.code).toBe(2);
		expect(r.err).toBe('refused: symlink text.ts\n');
		expect(run('--check', t).err).toBe('refused: symlink text.ts\n');
	});

	it('refuses a symlinked destination directory', () => {
		const t = fresh();
		const elsewhere = fresh();
		mkdirSync(join(t, 'web', 'src', 'lib'), { recursive: true });
		symlinkSync(elsewhere, join(t, DEST));
		const r = run(t);
		expect(r.code).toBe(2);
		expect(r.err).toBe('refused: symlink web/src/lib/console\n');
	});

	it('refuses a target inside the kit', () => {
		const r = run(join(KIT, 'src'));
		expect(r.code).toBe(2);
		expect(r.err).toBe('refused: target inside kit\n');
	});

	it('refuses a symlink to the kit as target', () => {
		const t = fresh();
		const link = join(t, 'kit-link');
		symlinkSync(KIT, link);
		const r = run(link);
		expect(r.code).toBe(2);
		expect(r.err).toBe('refused: target inside kit\n');
		expect(existsSync(join(KIT, 'web'))).toBe(false);
	});

	it('refuses a target under a symlinked parent that resolves into the kit', () => {
		const t = fresh();
		const link = join(t, 'kit-link');
		symlinkSync(KIT, link);
		const r = run(join(link, 'not-yet', 'poc'));
		expect(r.code).toBe(2);
		expect(r.err).toBe('refused: target inside kit\n');
		expect(existsSync(join(KIT, 'not-yet'))).toBe(false);
	});

	it('copies through a symlinked parent outside the kit', () => {
		const t = fresh();
		const real = fresh();
		const link = join(t, 'link');
		symlinkSync(real, link);
		const r = run(join(link, 'poc'));
		expect(r.err).toBe('');
		expect(r.code).toBe(0);
		expect(run('--check', join(real, 'poc')).code).toBe(0);
	});

	it('--check-self reports a stale manifest', () => {
		const copy = fresh();
		for (const f of ['sync.mjs', 'package.json', 'manifest.json']) cpSync(join(KIT, f), join(copy, f));
		cpSync(join(KIT, 'src', 'lib'), join(copy, 'src', 'lib'), { recursive: true });
		const ok = spawnSync(process.execPath, [join(copy, 'sync.mjs'), '--check-self'], { encoding: 'utf8', timeout: 30_000 });
		expect(ok.status).toBe(0);
		writeFileSync(join(copy, 'src', 'lib', 'status.ts'), `${readFileSync(join(copy, 'src', 'lib', 'status.ts'), 'utf8')}\n`);
		const r = spawnSync(process.execPath, [join(copy, 'sync.mjs'), '--check-self'], { encoding: 'utf8', timeout: 30_000 });
		expect(r.status).toBe(1);
		expect(r.stderr).toBe('drift: manifest.json is stale, run node sync.mjs --manifest\n');
	});

	it('refuses a dangling symlink as target', () => {
		const t = fresh();
		const link = join(t, 'gone');
		symlinkSync(join(t, 'missing'), link);
		for (const args of [[link], ['--check', link]]) {
			const r = run(...args);
			expect(r.code).toBe(2);
			expect(r.err).toBe('refused: dangling symlink\n');
		}
	});

	it('refuses a target below a dangling symlink', () => {
		const t = fresh();
		const link = join(t, 'gone');
		symlinkSync(join(t, 'missing'), link);
		for (const args of [[join(link, 'poc')], ['--check', join(link, 'poc')]]) {
			const r = run(...args);
			expect(r.code).toBe(2);
			expect(r.err).toBe('refused: dangling symlink\n');
		}
	});

	it('refuses a dangling symlink inside the destination path', () => {
		const t = fresh();
		mkdirSync(join(t, 'web'));
		symlinkSync(join(t, 'missing'), join(t, 'web', 'src'));
		for (const args of [[t], ['--check', t]]) {
			const r = run(...args);
			expect(r.code).toBe(2);
			expect(r.err).toBe('refused: symlink web/src\n');
		}
	});

	it('refuses a regular file as destination', () => {
		const t = fresh();
		mkdirSync(join(t, 'web', 'src', 'lib'), { recursive: true });
		writeFileSync(join(t, DEST), 'x');
		for (const args of [[t], ['--check', t]]) {
			const r = run(...args);
			expect(r.code).toBe(2);
			expect(r.err).toBe('refused: not a directory\n');
		}
	});

	it('refuses a regular file as an intermediate component', () => {
		const t = fresh();
		mkdirSync(join(t, 'web'));
		writeFileSync(join(t, 'web', 'src'), 'x');
		for (const args of [[t], ['--check', t]]) {
			const r = run(...args);
			expect(r.code).toBe(2);
			expect(r.err).toBe('refused: not a directory\n');
		}
	});

	it('refuses a regular file above the target', () => {
		const t = fresh();
		writeFileSync(join(t, 'f'), 'x');
		for (const args of [[join(t, 'f', 'poc')], ['--check', join(t, 'f', 'poc')]]) {
			const r = run(...args);
			expect(r.code).toBe(2);
			expect(r.err).toBe('refused: not a directory\n');
		}
	});

	it('copy removes files not in the manifest', () => {
		const t = fresh();
		run(t);
		writeFileSync(join(t, DEST, 'components', 'Old.svelte'), 'x');
		writeFileSync(join(t, DEST, 'old.ts'), 'x');
		const r = run(t);
		expect(r.err).toBe('');
		expect(r.code).toBe(0);
		expect(existsSync(join(t, DEST, 'components', 'Old.svelte'))).toBe(false);
		expect(existsSync(join(t, DEST, 'old.ts'))).toBe(false);
		expect(run('--check', t).code).toBe(0);
	});

	it('--check reports prototype-named extras', () => {
		const t = fresh();
		run(t);
		writeFileSync(join(t, DEST, 'constructor'), 'x');
		writeFileSync(join(t, DEST, '__proto__'), 'x');
		const r = run('--check', t);
		expect(r.code).toBe(1);
		expect(r.err).toBe('extra: __proto__\nextra: constructor\n');
	});

	it('usage names the destination directory', () => {
		expect(run().err).toContain('<target>/web/src/lib/console');
		expect(readFileSync(SYNC, 'utf8').split('\n')[3]).toContain('<target>/web/src/lib/console');
	});

	it('rejects unknown usage', () => {
		const r = run();
		expect(r.code).toBe(2);
		expect(r.err).toMatch(/^usage: /);
	});
});
