<script lang="ts">
	import PageHeader from '../../src/lib/components/PageHeader.svelte';
</script>

{#snippet meta()}<span class="text-muted">3 boxes</span>{/snippet}

<section data-fixture="PageHeader" class="flex flex-col gap-4 p-4">
	<PageHeader title="Boxes" />
	<PageHeader title="Tokens" action={{ href: '/tokens/new', label: 'New token' }} {meta} />
</section>
