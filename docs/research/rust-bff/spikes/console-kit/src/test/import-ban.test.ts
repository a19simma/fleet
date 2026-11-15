import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { bannedUses, COMPONENT_COUNT, kitSources, LIB } from './scan.js';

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
		expect(kitSources(LIB).filter((p) => p.endsWith('.svelte')).length).toBe(COMPONENT_COUNT);
	});

	it.each(kitSources(LIB).map((p) => [p.slice(LIB.length + 1), p]))('%s has no banned use', (_name, path) => {
		expect(bannedUses(readFileSync(path, 'utf8'))).toEqual([]);
	});
});
