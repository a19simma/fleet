<script lang="ts">
	import StatusBadge from '../../src/lib/components/StatusBadge.svelte';
	import { ALL_STATUSES } from '../../src/lib/status.js';
</script>

<section data-fixture="StatusBadge">
	<ul>
		{#each ALL_STATUSES as status (status)}
			<li><StatusBadge {status} /></li>
		{/each}
		<li><StatusBadge status="not-a-status" /></li>
		<li><StatusBadge status="running" label="Running job 7" /></li>
	</ul>
</section>
