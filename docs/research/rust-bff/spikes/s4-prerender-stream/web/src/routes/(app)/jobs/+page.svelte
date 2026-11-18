<!--
@component
Job list with status, Box, repo, age and archive filters read from
`location.search` after every navigation, including tab switches and
back/forward, then `GET /api/jobs` with only the keys set.
The prerendered shell holds the default filter bar, never rows.
-->
<script lang="ts">
	import { onDestroy } from 'svelte';
	import { afterNavigate } from '$app/navigation';
	import Button from '#lib/console/components/Button.svelte';
	import EmptyState from '#lib/console/components/EmptyState.svelte';
	import ErrorState from '#lib/console/components/ErrorState.svelte';
	import Field from '#lib/console/components/Field.svelte';
	import PageHeader from '#lib/console/components/PageHeader.svelte';
	import Select from '#lib/console/components/Select.svelte';
	import StatusBadge from '#lib/console/components/StatusBadge.svelte';
	import Table from '#lib/console/components/Table.svelte';
	import Tabs from '#lib/console/components/Tabs.svelte';
	import Time from '#lib/console/components/Time.svelte';
	import { duration } from '#lib/console/index.js';
	import { MAX_FILTER_TEXT, SINCE_OPTIONS, STATUS_OPTIONS, jobsHref, parseJobFilters } from '#lib/lists.js';
	import { JobsPage } from '#lib/lists.svelte.js';

	const ctl = new JobsPage(
		(input, init) => fetch(input, init),
		(href) => location.assign(href),
		() => location.pathname + location.search
	);

	let abort: AbortController | undefined;

	afterNavigate(() => {
		abort?.abort();
		abort = new AbortController();
		void ctl.load(location.search, abort.signal);
	});

	onDestroy(() => abort?.abort());

	const f = $derived(ctl.filters);
	const clearHref = $derived(f.archived ? '/jobs?archived=1' : '/jobs');

	const columns = [
		{ key: 'status', label: 'Status' },
		{ key: 'job', label: 'Job' },
		{ key: 'repo', label: 'Repo' },
		{ key: 'box', label: 'Box' },
		{ key: 'created', label: 'Created' },
		{ key: 'duration', label: 'Duration', numeric: true }
	];

	function hrefOf(form: HTMLFormElement): string {
		const params = new URLSearchParams();
		for (const [k, v] of new FormData(form)) if (typeof v === 'string') params.append(k, v);
		return jobsHref(parseJobFilters(`?${params.toString()}`));
	}

	function onSubmit(event: SubmitEvent) {
		event.preventDefault();
		if (event.currentTarget instanceof HTMLFormElement) location.assign(hrefOf(event.currentTarget));
	}

	function submitOnChange(event: Event & { currentTarget: HTMLSelectElement }) {
		event.currentTarget.form?.requestSubmit();
	}
</script>

<svelte:head><title>Jobs · Fleet</title></svelte:head>

<PageHeader title="Jobs" action={{ href: '/submit', label: 'Submit a job', reload: true }} />

<Tabs
	label="Job lists"
	items={[
		{ href: '/jobs', label: 'Active', current: !f.archived },
		{ href: '/jobs?archived=1', label: 'Archive', current: f.archived }
	]}
/>

{#key f}
	<form method="get" action="/jobs" role="search" aria-label="Filter jobs" class="mb-4 flex flex-wrap items-end gap-3" onsubmit={onSubmit}>
		<Select id="f-status" name="status" label="Status" options={STATUS_OPTIONS} value={f.status} onchange={submitOnChange} />
		<Field id="f-box" name="box" label="Box" value={f.box} maxlength={MAX_FILTER_TEXT} />
		<Field id="f-repo" name="repo" label="Repo" value={f.repo} maxlength={MAX_FILTER_TEXT} />
		<Select id="f-since" name="since" label="Since" options={SINCE_OPTIONS} value={f.since} onchange={submitOnChange} />
		{#if f.archived}<input type="hidden" name="archived" value="1" />{/if}
		<Button>Apply</Button>
		<a href={clearHref} class="flex h-8 items-center" data-sveltekit-reload>Clear</a>
	</form>
{/key}

{#if ctl.error !== undefined}
	<ErrorState status={ctl.error} retryHref={jobsHref(f)} />
{:else if ctl.data !== undefined}
	{@const d = ctl.data}
	<Table id="jobs" caption="Jobs" captionHidden {columns} rows={d.rows}>
		{#snippet row(j)}
			<tr>
				<td><StatusBadge status={j.status} /></td>
				<td><a class="inline-flex min-h-6 items-center font-mono text-meta" href="/jobs/{encodeURIComponent(j.id)}">{j.id}</a></td>
				<td><span class="block max-w-48 truncate" title={j.repo}>{j.repo}</span></td>
				<td class="font-mono text-meta whitespace-nowrap">
					{#if j.box !== ''}{j.box}{:else}<span aria-hidden="true">–</span><span class="sr-only">none</span>{/if}
				</td>
				<td class="whitespace-nowrap"><Time ms={j.createdMs} nowMs={d.nowMs} /></td>
				<td class="text-right tabular-nums whitespace-nowrap">
					{#if j.durationS !== null}{duration(j.durationS)}{:else}<span aria-hidden="true">–</span><span class="sr-only">none</span>{/if}
				</td>
			</tr>
		{/snippet}
		{#snippet empty()}
			{#if d.filtered}
				<EmptyState title="No jobs match these filters" action={{ href: clearHref, label: 'Clear filters', reload: true }} />
			{:else if f.archived}
				<EmptyState title="No archived jobs" hint="Jobs move here 7 days after they finish." />
			{:else}
				<EmptyState
					title="No jobs yet"
					hint="Submit a job from the CLI with fleet submit or from the web."
					action={{ href: '/submit', label: 'Submit a job', reload: true }}
				/>
			{/if}
		{/snippet}
	</Table>
	{#if d.capped}
		<p class="mt-2 text-small text-muted">Showing the newest 100. Narrow the filters to see older jobs.</p>
	{/if}
{:else}
	<p class="text-muted" aria-busy="true">Loading</p>
{/if}
