<script lang="ts">
	import Tabs from '../../src/lib/components/Tabs.svelte';
</script>

<section data-fixture="Tabs">
	<Tabs
		label="Box sections"
		items={[
			{ href: '/boxes/a', label: 'Overview', current: true },
			{ href: '/boxes/a/jobs', label: 'Jobs', current: false }
		]}
	/>
</section>
