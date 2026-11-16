<!--
@component
Home of the signed-in shell: sends the browser on to `/jobs`, as the server's
303 for `/` does. The prerendered `/index.html` holds no content of its own.
-->
<script lang="ts">
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';

	onMount(() => {
		void goto('/jobs', { replaceState: true });
	});
</script>

<svelte:head><title>Fleet</title></svelte:head>
