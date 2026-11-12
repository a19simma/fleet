<script lang="ts">
	import { goto } from '$app/navigation';
	import Button from '#lib/components/Button.svelte';
	import EmptyState from '#lib/components/EmptyState.svelte';
	import Field from '#lib/components/Field.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import Select from '#lib/components/Select.svelte';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import Table from '#lib/components/Table.svelte';
	import Tabs from '#lib/components/Tabs.svelte';
	import Time from '#lib/components/Time.svelte';
	import { duration } from '#lib/time.js';
	import type { PageProps } from './$types';

	let { data }: PageProps = $props();

	const columns = [
		{ key: 'status', label: 'Status' },
		{ key: 'job', label: 'Job' },
		{ key: 'repo', label: 'Repo' },
		{ key: 'box', label: 'Box' },
		{ key: 'created', label: 'Created' },
		{ key: 'duration', label: 'Duration', numeric: true }
	];

	const statusOptions = [
		{ value: 'all', label: 'All' },
		{ value: 'running', label: 'Running' },
		{ value: 'queued', label: 'Queued' },
		{ value: 'failed', label: 'Failed' },
		{ value: 'lost', label: 'Lost' },
		{ value: 'done', label: 'Done' },
		{ value: 'inactive', label: 'Inactive' }
	];

	const sinceOptions = [
		{ value: 'any', label: 'Any' },
		{ value: '24h', label: '24 h' },
		{ value: '7d', label: '7 d' },
		{ value: '30d', label: '30 d' }
	];

	const clearHref = $derived(data.filters.archived ? '/jobs?archived=1' : '/jobs');

	function submitOnChange(event: Event & { currentTarget: HTMLSelectElement }) {
		const form = event.currentTarget.form;
		if (form === null) return;
		const parts: string[] = [];
		for (const [k, v] of new FormData(form)) {
			if (typeof v === 'string' && v !== '' && v !== 'all' && v !== 'any') {
				parts.push(`${encodeURIComponent(k)}=${encodeURIComponent(v)}`);
			}
		}
		void goto(parts.length === 0 ? '/jobs' : `/jobs?${parts.join('&')}`, { reset: false });
	}
</script>

<svelte:head><title>{data.filters.archived ? 'Archived jobs' : 'Jobs'} · fleet</title></svelte:head>

<PageHeader title="Jobs" action={{ href: '/submit', label: 'Submit a job', reload: true }} />

<Tabs
	label="Job lists"
	items={[
		{ href: '/jobs', label: 'Active', current: !data.filters.archived },
		{ href: '/jobs?archived=1', label: 'Archive', current: data.filters.archived }
	]}
/>

<form method="get" role="search" aria-label="Filter jobs" class="mb-4 flex flex-wrap items-end gap-3">
	<Select id="f-status" name="status" label="Status" options={statusOptions} value={data.filters.status} onchange={submitOnChange} />
	<Field id="f-box" name="box" label="Box" value={data.filters.box} maxlength={200} />
	<Field id="f-repo" name="repo" label="Repo" value={data.filters.repo} maxlength={200} />
	<Select id="f-since" name="since" label="Since" options={sinceOptions} value={data.filters.since} onchange={submitOnChange} />
	{#if data.filters.archived}<input type="hidden" name="archived" value="1" />{/if}
	<Button>Apply</Button>
	<a href={clearHref} class="flex h-8 items-center">Clear</a>
</form>

<Table id="jobs" caption="Jobs" captionHidden {columns} rows={data.rows}>
	{#snippet row(j)}
		<tr>
			<td><StatusBadge status={j.status} /></td>
			<td><a class="font-mono text-meta" href="/jobs/{encodeURIComponent(j.id)}">{j.id}</a></td>
			<td>{j.repo}</td>
			<td class="font-mono text-meta">
				{#if j.box !== ''}{j.box}{:else}<span aria-hidden="true">–</span><span class="sr-only">none</span>{/if}
			</td>
			<td><Time ms={j.createdMs} nowMs={data.nowMs} /></td>
			<td class="text-right tabular-nums">
				{#if j.durationS !== undefined}{duration(j.durationS)}{:else}<span aria-hidden="true">–</span><span
						class="sr-only">none</span
					>{/if}
			</td>
		</tr>
	{/snippet}
	{#snippet empty()}
		{#if data.filtered}
			<EmptyState title="No jobs match these filters" action={{ href: clearHref, label: 'Clear filters' }} />
		{:else if data.filters.archived}
			<EmptyState title="No archived jobs" hint="Jobs move here 7 days after they finish." />
		{:else}
			<EmptyState
				title="No jobs yet"
				hint="Submit a job from the CLI with `fleet submit` or from the web."
				action={{ href: '/submit', label: 'Submit a job', reload: true }}
			/>
		{/if}
	{/snippet}
</Table>

{#if data.capped}
	<p class="mt-2 text-small text-muted">Showing the newest 100. Narrow the filters to see older jobs.</p>
{/if}
