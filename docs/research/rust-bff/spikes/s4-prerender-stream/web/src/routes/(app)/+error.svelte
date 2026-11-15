<!--
@component
Error page inside the signed-in shell, with fixed copy per status.
-->
<script lang="ts">
	import { page } from '$app/state';
	import ErrorState from '#lib/console/components/ErrorState.svelte';
</script>

<svelte:head><title>{page.status === 404 ? 'Not found' : 'Error'} · Fleet</title></svelte:head>

<ErrorState status={page.status} retryHref={page.url.pathname + page.url.search} />
