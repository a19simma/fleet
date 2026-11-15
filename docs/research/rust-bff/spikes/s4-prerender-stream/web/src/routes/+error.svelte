<!--
@component
Error page for failures outside the signed-in shell.
-->
<script lang="ts">
	import { page } from '$app/state';
	import ErrorState from '#lib/console/components/ErrorState.svelte';
</script>

<svelte:head><title>Error · Fleet</title></svelte:head>

<main id="app" tabindex="-1" class="p-4 lg:p-6">
	<ErrorState status={page.status} retryHref={page.url.pathname + page.url.search} />
</main>
