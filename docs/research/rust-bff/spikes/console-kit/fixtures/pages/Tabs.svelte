<script lang="ts">
	import Tabs from '../../src/lib/components/Tabs.svelte';
</script>

<section data-fixture="Tabs" class="flex flex-col gap-4 p-4">
	<h1 class="sr-only">Tabs fixture</h1>
	<Tabs
		label="Box sections"
		items={[
			{ href: '/boxes/a', label: 'Overview', current: true },
			{ href: '/boxes/a/jobs', label: 'Jobs', current: false }
		]}
	/>
</section>
