<script lang="ts">
	import { cardStatus } from '#lib/asks/status.js';
	import { titleOf } from '#lib/asks/inbox.js';
	import { absolute } from '#lib/time.js';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import type { PageProps } from './$types';

	let { data }: PageProps = $props();
	const ask = $derived(data.ask);
	const status = $derived(cardStatus({ state: ask.state, outcome: ask.outcome }));
	const answered = $derived(
		ask.kind === 'decision' && ask.outcome?.outcome === 'pick'
			? ask.spec.options.findIndex((o) => ask.outcome?.outcome === 'pick' && o.key === ask.outcome.key)
			: -1
	);
</script>

<svelte:head><title>Decision · Fleet</title></svelte:head>

<a href="/decisions" class="inline-flex h-11 items-center">‹ Inbox</a>
<h1 class="mt-2 text-title">{titleOf(ask)}</h1>
<p class="mt-2 flex items-center gap-2">
	<StatusBadge status={status.status} label={status.label} />
	<span class="text-muted">{ask.jobName} · {ask.box}</span>
</p>
{#if ask.state === 'expired'}
	<p class="mt-2 text-muted">Expired {absolute(ask.expiresAtMs)}.{ask.kind === 'plan' ? ' The job is waiting. Not approved.' : ''}</p>
{:else if ask.state === 'answered' && ask.decidedBy === 'user'}
	<p class="mt-2">
		Answered{answered >= 0 ? `: ${String.fromCharCode(65 + answered)}` : ''}, by you.
	</p>
{/if}
{#if ask.kind === 'decision'}
	<ol class="mt-4 flex flex-col gap-2">
		{#each ask.spec.options as o, i (o.key)}
			<li class="rounded-field border border-line p-3">
				<p class="font-medium"><span aria-hidden="true" class="font-mono text-meta">{String.fromCharCode(65 + i)}</span> {o.label}</p>
				<p class="text-muted">{o.detail}</p>
			</li>
		{/each}
	</ol>
{/if}
