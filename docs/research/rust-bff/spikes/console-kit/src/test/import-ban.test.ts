import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { bannedUses } from './scan.js';

const LIB = join(import.meta.dirname, '..', 'lib');

function kitSources(dir: string): string[] {
	return readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
		const p = join(dir, e.name);
		if (e.isDirectory()) return kitSources(p);
		return /\.(ts|svelte)$/.test(e.name) && !e.name.endsWith('.test.ts') ? [p] : [];
	});
}

describe('import ban', () => {
	it.each([
		["import { page } from '$app/state';", '$app import'],
		['import { env } from "$env/dynamic/private";', '$env import'],
		['const r = await fetch ("/api");', 'fetch call'],
		["import { db } from '$lib/server/db';", 'server import'],
		["import { render } from 'svelte/server';", 'server import']
	])('trips on %s', (src, name) => {
		expect(bannedUses(src)).toEqual([name]);
	});

	it('passes clean source', () => {
		expect(bannedUses("import { STATUS } from '../status.js';\nconst prefetch = 1;")).toEqual([]);
	});

	it('finds kit sources', () => {
		expect(kitSources(LIB).filter((p) => p.endsWith('.svelte')).length).toBe(15);
	});

	it.each(kitSources(LIB).map((p) => [p.slice(LIB.length + 1), p]))('%s has no banned use', (_name, path) => {
		expect(bannedUses(readFileSync(path, 'utf8'))).toEqual([]);
	});
});
