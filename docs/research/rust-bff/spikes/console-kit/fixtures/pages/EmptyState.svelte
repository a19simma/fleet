<script lang="ts">
	import EmptyState from '../../src/lib/components/EmptyState.svelte';
</script>

<section data-fixture="EmptyState">
	<EmptyState title="No boxes yet" />
	<EmptyState title="No jobs" hint="Jobs appear here when a box runs one." />
	<EmptyState title="No tokens" action={{ href: '/tokens/new', label: 'Create token' }} />
	<EmptyState title="Unsafe action dropped" action={{ href: 'https://example.com/x', label: 'External' }} />
</section>
