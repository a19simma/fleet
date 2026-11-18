/** One sidebar link. `reload` marks a path the SPA does not route, so the browser loads it in full. */
export interface NavLink {
	readonly href: string;
	readonly label: string;
	readonly reload?: boolean;
}

/** A labelled sidebar group. */
export interface NavGroup {
	readonly id: string;
	readonly label: string;
	readonly links: readonly NavLink[];
}

/** The user a sidebar is built for: fleet-server's decimal user id and the admin flag. */
export interface NavUser {
	readonly id: string;
	readonly isAdmin: boolean;
}

/**
 * The Run, Setup and Access groups of fleet-ui's `(app)` layout.
 *
 * Capabilities links admins to fleet-server's `/users/{id}/capabilities` page for their own id,
 * the only capabilities page fleet-server has; it refuses members. fleet-server has no catalog
 * page, so no Catalog link.
 */
export function navGroups(user: NavUser): readonly NavGroup[] {
	return [
		{
			id: 'nav-run',
			label: 'Run',
			links: [
				{ href: '/jobs', label: 'Jobs' },
				{ href: '/boxes', label: 'Boxes' },
				{ href: '/work', label: 'Work', reload: true },
				{ href: '/pitfalls', label: 'Pitfalls', reload: true }
			]
		},
		{
			id: 'nav-setup',
			label: 'Setup',
			links: [
				{ href: '/profiles', label: 'Profiles', reload: true },
				{ href: '/environments', label: 'Environments', reload: true },
				{ href: '/repos', label: 'Repositories', reload: true },
				{ href: '/remotes', label: 'Remotes', reload: true },
				{ href: '/credentials', label: 'Credentials', reload: true }
			]
		},
		{
			id: 'nav-access',
			label: 'Access',
			links: [
				{ href: '/box-tokens', label: 'Box tokens', reload: true },
				...(user.isAdmin ? [{ href: `/users/${user.id}/capabilities`, label: 'Capabilities', reload: true }] : [])
			]
		}
	];
}
