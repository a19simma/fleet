<script lang="ts">
	import Select from '../../src/lib/components/Select.svelte';
</script>

<section data-fixture="Select" class="flex flex-col gap-4 p-4 max-w-content-form">
	<h1 class="sr-only">Select fixture</h1>
	<Select
		id="state"
		label="State"
		name="state"
		value="running"
		options={[
			{ value: 'all', label: 'All' },
			{ value: 'running', label: 'Running' },
			{ value: 'failed', label: 'Failed' }
		]}
	/>
</section>
