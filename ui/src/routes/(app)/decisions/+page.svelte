<script lang="ts">
	import EmptyState from '#lib/components/EmptyState.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import PushToggle from '#lib/components/PushToggle.svelte';
	import { pushClient } from '#lib/push.js';
	import RowLink from '#lib/components/RowLink.svelte';
	import type { PageProps } from './$types';

	let { data }: PageProps = $props();
	const push = $derived(pushClient(data.csrf));
	const count = $derived(data.inbox.pending.length);
</script>

<svelte:head><title>Decisions · Fleet</title></svelte:head>

<PageHeader title="Decisions" />

{#if data.push !== undefined}<PushToggle vapidKey={data.push.vapidKey} register={push.register} unregister={push.unregister} />{/if}

{#if count === 0}
	<EmptyState title="All caught up" hint="Nothing is waiting for you." />
{:else}
	<p class="mb-2 text-small text-muted" data-testid="waiting">{count} waiting</p>
	{#if data.inbox.groups.length > 0}
		{#each data.inbox.groups as group (group.jobId)}
			<section class="mb-4" aria-labelledby="g-{group.jobId}">
				<h2 id="g-{group.jobId}" class="text-small font-semibold text-muted">{group.jobName}</h2>
				{#each group.rows as row (row.id)}
					<RowLink {row} nowMs={data.nowMs} href="/decisions/{row.id}" />
				{/each}
			</section>
		{/each}
	{:else}
		{#each data.inbox.pending as row (row.id)}
			<RowLink {row} nowMs={data.nowMs} href="/decisions/{row.id}" />
		{/each}
	{/if}
	<div class="fixed inset-x-0 bottom-[calc(3.5rem+env(safe-area-inset-bottom))] z-10 px-4 lg:static lg:mt-4 lg:p-0">
		<a
			href="/decisions/review"
			class="flex h-14 items-center justify-center rounded-field bg-link font-medium text-on-link hover:no-underline lg:inline-flex lg:px-6"
			>Review {count}</a
		>
	</div>
{/if}

{#if data.inbox.recent.length > 0}
	<section class="mt-8" aria-labelledby="recent">
		<h2 id="recent" class="text-small font-semibold text-muted">Recent</h2>
		{#each data.inbox.recent as row (row.id)}
			<RowLink {row} nowMs={data.nowMs} href="/decisions/{row.id}" />
		{/each}
	</section>
{/if}
