<!--
@component
Fixed copy for a page error by HTTP status. Never shows RPC text or a stack.
-->
<script lang="ts">
	import { pageMessage } from '../page-messages.js';
	import { localHref } from '../safe-href.js';

	interface Props {
		status: number;
		retryHref?: string;
	}

	let { status, retryHref }: Props = $props();

	const copy = $derived(pageMessage(status));
	const alerting = $derived(status !== 403 && status !== 404);
	const retry = $derived(retryHref === undefined ? undefined : localHref(retryHref));
</script>

<section class="max-w-content-form wrap-anywhere">
	<h1 class="text-title">{status === 404 ? 'Not found' : status === 403 ? 'No access' : 'Error'}</h1>
	<p class="mt-2 max-w-prose" role={alerting ? 'alert' : undefined}>{copy}</p>
	{#if status === 503 && retry !== undefined}
		<a class="mt-3 inline-flex min-h-6 items-center underline" href={retry}>Retry</a>
	{/if}
</section>
