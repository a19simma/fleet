<script lang="ts">
	import EmptyState from '../../src/lib/components/EmptyState.svelte';
</script>

<section data-fixture="EmptyState" class="flex flex-col gap-4 p-4">
	<h1 class="sr-only">EmptyState fixture</h1>
	<EmptyState title="No boxes yet" />
	<EmptyState title="No jobs" hint="Jobs appear here when a box runs one." />
	<EmptyState
		title="box_a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4"
		hint="box_a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4"
	/>
	<EmptyState title="No tokens" action={{ href: '/tokens/new', label: 'Create token' }} />
	<EmptyState title="Unsafe action dropped" action={{ href: 'https://example.com/x', label: 'External' }} />
</section>
