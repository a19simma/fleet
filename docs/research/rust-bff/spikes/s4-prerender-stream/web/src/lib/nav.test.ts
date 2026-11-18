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

const MEMBER = { id: '7', isAdmin: false };
const ADMIN = { id: '9223372036854775807', isAdmin: true };
const labels = (user: typeof MEMBER) => navGroups(user).map((g) => [g.label, g.links.map((l) => l.label)]);
const links = (user: typeof MEMBER) => navGroups(user).flatMap((g) => g.links);

describe('navGroups', () => {
	test('nav_member_sees_three_groups_without_capabilities', () => {
		expect(labels(MEMBER)).toEqual([
			['Run', ['Jobs', 'Boxes', 'Work', 'Pitfalls']],
			['Setup', ['Profiles', 'Environments', 'Repositories', 'Remotes', 'Credentials']],
			['Access', ['Box tokens']]
		]);
	});

	test('nav_admin_capabilities_links_to_the_signed_in_user', () => {
		expect(labels(ADMIN).at(-1)).toEqual(['Access', ['Box tokens', 'Capabilities']]);
		expect(links(ADMIN).at(-1)).toEqual({
			href: '/users/9223372036854775807/capabilities',
			label: 'Capabilities',
			reload: true
		});
		expect(links({ id: '42', isAdmin: true }).at(-1)?.href).toBe('/users/42/capabilities');
	});

	test('nav_has_no_catalog_link', () => {
		for (const user of [MEMBER, ADMIN]) {
			expect(links(user).map((l) => l.href)).not.toContain('/catalog');
			expect(links(user).map((l) => l.label)).not.toContain('Catalog');
		}
	});

	test('nav_every_link_is_an_spa_route_or_a_proxied_page_root', () => {
		const spa = rustStrings('spa_route.rs', 'SPA_ROUTES');
		const roots = rustStrings('proxy.rs', 'PAGE_ROOTS');
		const userPages = rustStrings('proxy.rs', 'USER_PAGES');
		expect(spa).toContain('/jobs');
		expect(roots).toContain('work');
		expect(userPages).toContain('capabilities');
		const proxied = (href: string) => {
			const user = /^\/users\/[1-9][0-9]*\/([^/]+)$/u.exec(href);
			if (user !== null) return userPages.includes(user[1] ?? '');
			return roots.includes(href.slice(1));
		};
		expect(proxied('/users/7/tokens')).toBe(false);
		expect(proxied('/users/07/capabilities')).toBe(false);
		expect(proxied('/users/7/capabilities/x')).toBe(false);
		for (const link of links(ADMIN)) {
			const resolves = link.reload === true ? proxied(link.href) : spa.includes(link.href);
			expect(resolves, link.href).toBe(true);
		}
	});

	test('nav_spa_routes_skip_reload_others_reload', () => {
		const spa = links(ADMIN)
			.filter((l) => l.reload !== true)
			.map((l) => l.href);
		expect(spa).toEqual(['/jobs', '/boxes']);
	});
});
