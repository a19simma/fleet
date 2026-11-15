import { describe, expect, test } from 'vitest';
import { navGroups } from './nav.js';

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

	test('nav_spa_routes_skip_reload_others_reload', () => {
		const spa = navGroups(true)
			.flatMap((g) => g.links)
			.filter((l) => l.reload !== true)
			.map((l) => l.href);
		expect(spa).toEqual(['/jobs', '/boxes']);
	});
});
