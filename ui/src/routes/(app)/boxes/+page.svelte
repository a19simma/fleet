<!--
@component
Box list with state and last-seen time.
-->
<script lang="ts">
	import EmptyState from '#lib/components/EmptyState.svelte';
	import Notice from '#lib/components/Notice.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import Table from '#lib/components/Table.svelte';
	import Time from '#lib/components/Time.svelte';
	import { ago } from '#lib/time.js';
	import type { PageProps } from './$types';

	let { data }: PageProps = $props();

	const columns = [
		{ key: 'status', label: 'Status' },
		{ key: 'box', label: 'Box' },
		{ key: 'heartbeat', label: 'Last heartbeat', numeric: true },
		{ key: 'fleetd', label: 'fleetd' },
		{ key: 'job', label: 'Job' }
	];
</script>

<svelte:head><title>Boxes · Fleet</title></svelte:head>

<PageHeader title="Boxes">
	{#snippet meta()}
		As of <Time ms={data.asOfMs} nowMs={data.asOfMs} /> · <a href="/boxes">Refresh</a>
	{/snippet}
</PageHeader>

{#if data.needsMe > 0}
	<Notice kind="warning">
		{data.needsMe}
		{data.needsMe === 1 ? 'Box has' : 'Boxes have'} not reported a heartbeat.
	</Notice>
{/if}

<Table id="boxes" caption="Boxes" captionHidden {columns} rows={data.rows}>
	{#snippet row(r)}
		<tr>
			<td><StatusBadge status={r.status} {...r.never ? { label: 'Never' } : {}} /></td>
			<td class="whitespace-nowrap font-mono text-meta">{r.name}</td>
			<td class="text-right tabular-nums">
				{#if r.heartbeatAgeS !== undefined}{ago(r.heartbeatAgeS)}{:else}<span aria-hidden="true">–</span><span class="sr-only">none</span
					>{/if}
			</td>
			<td class="font-mono text-meta">
				{#if r.version !== ''}{r.version}{:else}<span aria-hidden="true">–</span><span class="sr-only">none</span>{/if}
			</td>
			<td>
				{#if r.jobId !== undefined}
					<a class="font-mono text-meta" href="/jobs/{encodeURIComponent(r.jobId)}">{r.jobId}</a>
				{:else if r.busy}
					<span class="text-muted">busy</span>
				{:else}
					<span aria-hidden="true">–</span><span class="sr-only">none</span>
				{/if}
			</td>
		</tr>
	{/snippet}
	{#snippet empty()}
		<EmptyState
			title="No Boxes"
			hint="A Box appears here after you issue it a Box token and it reports a heartbeat."
			action={{ href: '/box-tokens', label: 'Issue a Box token', reload: true }}
		/>
	{/snippet}
</Table>
