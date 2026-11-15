<script lang="ts">
	import MetaGrid from '../../src/lib/components/MetaGrid.svelte';
</script>

{#snippet link()}<a href="/jobs/1">job 1</a>{/snippet}

<section data-fixture="MetaGrid">
	<MetaGrid
		items={[
			{ label: 'Image', value: 'fleet:latest' },
			{ label: 'Digest', value: 'sha256:0123abcd', mono: true },
			{ label: 'Empty', value: '' },
			{ label: 'Missing' },
			{ label: 'Last job', snippet: link }
		]}
	/>
</section>
