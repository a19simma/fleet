<script lang="ts">
	import { browser } from '$app/env';
	import { untrack } from 'svelte';
	import { fetchAsk, makeDeliver } from '#lib/asks/client.js';
	import { ReviewSession } from '#lib/asks/review.svelte.js';
	import ReviewStack from '#lib/components/ReviewStack.svelte';
	import type { PageProps } from './$types';

	let { data }: PageProps = $props();

	const session = untrack(
		() =>
			new ReviewSession(
				data.items,
				{ deliver: makeDeliver(data.csrf), fetch: fetchAsk, ...(browser ? { store: localStorage, drafts: localStorage } : {}) },
				data.focus
			)
	);
	untrack(() => {
		if (data.children && data.focus !== undefined) session.openChildren(data.focus);
	});
</script>

<svelte:head><title>Review · Fleet</title></svelte:head>

<ReviewStack {session} nowMs={data.nowMs} />
