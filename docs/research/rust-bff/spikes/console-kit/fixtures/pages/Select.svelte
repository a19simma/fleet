<script lang="ts">
	import Select from '../../src/lib/components/Select.svelte';
</script>

<section data-fixture="Select">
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
