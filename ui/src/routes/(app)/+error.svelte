<script lang="ts">
	import { page } from '$app/state';
	import ErrorState from '#lib/components/ErrorState.svelte';
</script>

<svelte:head><title>{page.status === 404 ? 'Not found' : 'Error'} · fleet</title></svelte:head>

<ErrorState status={page.status} retryHref={page.url.pathname + page.url.search} />
