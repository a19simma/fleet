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

/** The Run, Setup and Access groups of fleet-ui's `(app)` layout; Catalog only for admins. */
export function navGroups(isAdmin: boolean): readonly NavGroup[] {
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
				{ href: '/credentials', label: 'Credentials', reload: true },
				...(isAdmin ? [{ href: '/catalog', label: 'Catalog', reload: true }] : [])
			]
		},
		{
			id: 'nav-access',
			label: 'Access',
			links: [
				{ href: '/box-tokens', label: 'Box tokens', reload: true },
				{ href: '/capabilities', label: 'Capabilities', reload: true }
			]
		}
	];
}
