<!--
@component
Fixed copy for a page error by HTTP status. Never shows RPC text or a stack.
-->
<script lang="ts">
	interface Props {
		status: number;
		retryHref?: string;
	}

	let { status, retryHref }: Props = $props();

	const copy = $derived(
		status === 403
			? 'You do not have access to this page.'
			: status === 404
				? 'Not found.'
				: status === 503
					? 'Fleet server is unreachable. Try again.'
					: 'Something went wrong.'
	);
	const alerting = $derived(status !== 403 && status !== 404);
</script>

<section class="max-w-content-form">
	<h1 class="text-title">{status === 404 ? 'Not found' : status === 403 ? 'No access' : 'Error'}</h1>
	<p class="mt-2" role={alerting ? 'alert' : undefined}>{copy}</p>
	{#if status === 503 && retryHref !== undefined}
		<a class="mt-3 inline-block" href={retryHref}>Retry</a>
	{/if}
</section>
