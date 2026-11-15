<!--
@component
Box list with state and last-seen time, read from `GET /api/boxes` after
mount. The prerendered shell holds the header only, never rows.
-->
<script lang="ts">
	import { onMount } from 'svelte';
	import EmptyState from '#lib/console/components/EmptyState.svelte';
	import ErrorState from '#lib/console/components/ErrorState.svelte';
	import Notice from '#lib/console/components/Notice.svelte';
	import PageHeader from '#lib/console/components/PageHeader.svelte';
	import StatusBadge from '#lib/console/components/StatusBadge.svelte';
	import Table from '#lib/console/components/Table.svelte';
	import Time from '#lib/console/components/Time.svelte';
	import { ago } from '#lib/console/index.js';
	import { BoxesPage } from '#lib/lists.svelte.js';

	const ctl = new BoxesPage(
		(input, init) => fetch(input, init),
		(href) => location.assign(href),
		() => location.pathname + location.search
	);

	onMount(() => {
		const abort = new AbortController();
		void ctl.load(abort.signal);
		return () => abort.abort();
	});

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
		{#if ctl.data !== undefined}
			As of <Time ms={ctl.data.asOfMs} nowMs={ctl.data.asOfMs} /> · <a href="/boxes" data-sveltekit-reload>Refresh</a>
		{/if}
	{/snippet}
</PageHeader>

{#if ctl.error !== undefined}
	<ErrorState status={ctl.error} retryHref="/boxes" />
{:else if ctl.data !== undefined}
	{@const d = ctl.data}
	{#if d.needsMe > 0}
		<Notice kind="warning">
			{d.needsMe}
			{d.needsMe === 1 ? 'Box has' : 'Boxes have'} not reported a heartbeat.
		</Notice>
	{/if}
	<Table id="boxes" caption="Boxes" captionHidden {columns} rows={d.rows}>
		{#snippet row(r)}
			<tr>
				<td><StatusBadge status={r.status} {...r.never ? { label: 'Never' } : {}} /></td>
				<td class="font-mono text-meta">{r.name}</td>
				<td class="text-right tabular-nums">
					{#if r.heartbeatAgeS !== null}{ago(r.heartbeatAgeS)}{:else}<span aria-hidden="true">–</span><span class="sr-only">none</span>{/if}
				</td>
				<td class="font-mono text-meta">
					{#if r.version !== ''}{r.version}{:else}<span aria-hidden="true">–</span><span class="sr-only">none</span>{/if}
				</td>
				<td>
					{#if r.jobId !== null}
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
{/if}
