<script lang="ts">
	import Sidebar from '../../src/lib/components/Sidebar.svelte';

	const groups = [
		{
			id: 'run',
			label: 'Run',
			links: [
				{ href: '/jobs', label: 'Jobs' },
				{ href: '/boxes', label: 'Boxes' },
				{ href: '/work', label: 'Work' },
				{ href: '/pitfalls', label: 'Pitfalls' }
			]
		},
		{
			id: 'setup',
			label: 'Setup',
			links: [
				{ href: '/profiles', label: 'Profiles' },
				{ href: '/environments', label: 'Environments' },
				{ href: '/repositories', label: 'Repositories' },
				{ href: '/remotes', label: 'Remotes' },
				{ href: '/credentials', label: 'Credentials' },
				{ href: '/catalog', label: 'Catalog', reload: true }
			]
		},
		{ id: 'access', label: 'Access', links: [{ href: '/tokens', label: 'Tokens' }] }
	] as const;
</script>

<div data-fixture="Sidebar">
	<Sidebar {groups} currentPath="/boxes" userName="dev" signOutAction="/logout" csrf="fixture-csrf">
		<h1 class="sr-only">Sidebar fixture</h1>
		<p>Page content.</p>
	</Sidebar>
</div>
