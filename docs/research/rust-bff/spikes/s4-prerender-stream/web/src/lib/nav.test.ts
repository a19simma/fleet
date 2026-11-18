import { readFileSync } from 'node:fs';
import { describe, expect, test } from 'vitest';
import { navGroups } from './nav.js';

const SRC = new URL('../../../src/', import.meta.url);

function rustStrings(file: string, name: string): string[] {
	const src = readFileSync(new URL(file, SRC), 'utf8');
	const at = src.indexOf(`${name}:`);
	expect(at, name).toBeGreaterThan(-1);
	const body = src.slice(src.indexOf('[', src.indexOf('=', at)) + 1, src.indexOf('];', at));
	return [...body.matchAll(/"([^"]*)"/gu)].map((m) => m[1] ?? '');
}

const labels = (isAdmin: boolean) => navGroups(isAdmin).map((g) => [g.label, g.links.map((l) => l.label)]);

describe('navGroups', () => {
	test('nav_member_sees_three_groups_without_catalog', () => {
		expect(labels(false)).toEqual([
			['Run', ['Jobs', 'Boxes', 'Work', 'Pitfalls']],
			['Setup', ['Profiles', 'Environments', 'Repositories', 'Remotes', 'Credentials']],
			['Access', ['Box tokens', 'Capabilities']]
		]);
	});

	test('nav_admin_sees_catalog_last_in_setup', () => {
		const setup = navGroups(true).find((g) => g.id === 'nav-setup');
		expect(setup?.links.at(-1)).toEqual({ href: '/catalog', label: 'Catalog', reload: true });
	});

	test('nav_every_link_is_an_spa_route_or_a_proxied_page_root', () => {
		const spa = rustStrings('spa_route.rs', 'SPA_ROUTES');
		const roots = rustStrings('proxy.rs', 'PAGE_ROOTS');
		expect(spa).toContain('/jobs');
		expect(roots).toContain('work');
		for (const link of navGroups(true).flatMap((g) => g.links)) {
			const resolves = link.reload === true ? roots.includes(link.href.slice(1)) : spa.includes(link.href);
			expect(resolves, link.href).toBe(true);
		}
	});

	test('nav_spa_routes_skip_reload_others_reload', () => {
		const spa = navGroups(true)
			.flatMap((g) => g.links)
			.filter((l) => l.reload !== true)
			.map((l) => l.href);
		expect(spa).toEqual(['/jobs', '/boxes']);
	});
});
