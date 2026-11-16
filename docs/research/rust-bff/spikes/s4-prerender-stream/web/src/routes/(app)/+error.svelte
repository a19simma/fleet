<!--
@component
Error page inside the signed-in shell, with fixed copy per status. A page that
renders `PageFailure` lands here with the thrown kit error; any other
error reads its status from the page state.
-->
<script lang="ts">
	import { isHttpError } from '@sveltejs/kit';
	import { page } from '$app/state';
	import ErrorState from '#lib/console/components/ErrorState.svelte';

	interface Props {
		error?: unknown;
	}

	let { error }: Props = $props();

	const status = $derived(isHttpError(error) ? error.status : page.status);
</script>

<svelte:head><title>{status === 404 ? 'Not found' : 'Error'} · Fleet</title></svelte:head>

<div id="app-error">
	<ErrorState {status} retryHref={page.url.pathname + page.url.search} />
</div>
