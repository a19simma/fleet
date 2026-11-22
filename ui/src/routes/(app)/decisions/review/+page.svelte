<script lang="ts">
	import { browser } from '$app/env';
	import { onMount, untrack } from 'svelte';
	import { fetchAsk, makeDeliver } from '#lib/asks/client.js';
	import { ReviewSession } from '#lib/asks/review.svelte.js';
	import PlainAnswer from '#lib/components/PlainAnswer.svelte';
	import ReviewStack from '#lib/components/ReviewStack.svelte';
	import type { PageProps } from './$types';

	let { data, form }: PageProps = $props();

	const session = untrack(
		() =>
			new ReviewSession(
				data.items,
				{ deliver: makeDeliver(data.csrf), fetch: fetchAsk, ...(browser ? { store: localStorage, drafts: localStorage } : {}) },
				data.focus
			)
	);
	let hydrated = $state(false);
	onMount(() => {
		hydrated = true;
	});
	untrack(() => {
		if (data.children && data.focus !== undefined) session.openChildren(data.focus);
	});
</script>

<svelte:head><title>Review · Fleet</title></svelte:head>

<PlainAnswer
	ask={data.items.find((a) => a.id === data.focus) ?? data.items[0]}
	csrf={data.csrf}
	error={form !== null && 'error' in form ? form.error : undefined}
	answered={form !== null && 'ok' in form}
/>
{#if hydrated}<ReviewStack {session} nowMs={data.nowMs} />{/if}
