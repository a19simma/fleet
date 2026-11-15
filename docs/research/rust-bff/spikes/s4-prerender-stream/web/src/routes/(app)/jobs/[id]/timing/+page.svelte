<!--
@component
Shell timing of one job from `GET /api/jobs/{id}/timing` after mount.
`?task=` selects a command; a running command's log streams over
`LogService/Follow` and replaces the snapshot from the first chunk on. The follower stops on task
change and on unmount. Served by the `200.html` fallback.
-->
<script lang="ts">
	import { onDestroy } from 'svelte';
	import { page } from '$app/state';
	import EmptyState from '#lib/console/components/EmptyState.svelte';
	import ErrorState from '#lib/console/components/ErrorState.svelte';
	import MetaGrid from '#lib/console/components/MetaGrid.svelte';
	import Notice from '#lib/console/components/Notice.svelte';
	import StatusBadge from '#lib/console/components/StatusBadge.svelte';
	import Table from '#lib/console/components/Table.svelte';
	import { browserTimer } from '#lib/follow.js';
	import { jobTitle } from '#lib/job.js';
	import { connectFollowTransport } from '#lib/log-transport.js';
	import { isTaskId, STREAM_LABELS, taskFromSearch } from '#lib/timing.js';
	import { TimingPage } from '#lib/timing.svelte.js';

	const ctl = new TimingPage(
		(input, init) => fetch(input, init),
		connectFollowTransport((input, init) => fetch(input, init), location.origin),
		browserTimer,
		(href) => location.assign(href),
		() => location.pathname + location.search
	);

	const id = $derived(page.params.id ?? '');
	const task = $derived(taskFromSearch(page.url.searchParams));
	const base = $derived(`/jobs/${encodeURIComponent(id)}`);
	const t = $derived(ctl.timing);
	const selected = $derived(t?.selected);

	$effect(() => {
		void ctl.load(id, task);
	});

	onDestroy(() => ctl.dispose());

	const breakdown = [
		{ key: 'command', label: 'Command' },
		{ key: 'start', label: 'Start', numeric: true },
		{ key: 'end', label: 'End', numeric: true },
		{ key: 'duration', label: 'Duration', numeric: true },
		{ key: 'exit', label: 'Exit', numeric: true },
		{ key: 'bg', label: 'Background' },
		{ key: 'ended', label: 'Ended by' }
	];
	const tasks = [
		{ key: 'id', label: 'Task' },
		{ key: 'command', label: 'Command' },
		{ key: 'status', label: 'Status' }
	];
</script>

<svelte:head><title>{jobTitle('Timing of', id, ctl.error)}</title></svelte:head>

{#snippet none()}<span aria-hidden="true">–</span><span class="sr-only">none</span>{/snippet}

{#if ctl.error !== undefined}
	<ErrorState status={ctl.error} retryHref={page.url.pathname + page.url.search} />
{:else if t !== undefined}
	<header class="mb-4 flex flex-wrap items-center justify-between gap-2">
		<h1 class="text-title">Timing of <span class="font-mono">{t.jobId}</span></h1>
		<a class="inline-flex min-h-6 items-center" href={base}>Job</a>
	</header>

	{#if t.summary.length > 0}
		<div id="timing-summary" class="mb-6"><MetaGrid items={t.summary} /></div>
	{/if}

	<section aria-labelledby="breakdown-caption" class="mb-6">
		<Table id="breakdown" caption="Time breakdown (job-relative ms)" columns={breakdown} rows={t.rows} compact>
			{#snippet row(r)}
				<tr>
					<td class="max-w-80 truncate font-mono text-meta" title={r.command}>{r.command}</td>
					<td class="text-right tabular-nums">{r.startMs}</td>
					<td class="text-right tabular-nums"
						>{#if r.endMs !== undefined}{r.endMs}{:else}{@render none()}{/if}</td
					>
					<td class="text-right tabular-nums">{r.durationMs}</td>
					<td class="text-right tabular-nums"
						>{#if r.exit !== undefined}{r.exit}{:else}{@render none()}{/if}</td
					>
					<td>{r.background ? 'Yes' : 'No'}</td>
					<td
						>{#if r.endedBy !== undefined}{r.endedBy}{:else}{@render none()}{/if}</td
					>
				</tr>
			{/snippet}
			{#snippet empty()}<EmptyState title="No shell tasks reported." />{/snippet}
		</Table>
	</section>

	{#if t.rows.length > 0}
		<div class="grid gap-6 lg:grid-cols-[26rem_1fr]">
			<section class="min-w-0">
				<Table id="tasks" caption="Shell tasks" columns={tasks} rows={t.rows} compact>
					{#snippet row(r)}
						<tr>
							<td class="font-mono text-meta whitespace-nowrap">
								{#if isTaskId(r.id)}
									<a href="?task={r.id}" class="inline-flex min-h-6 items-center" aria-current={selected?.id === r.id ? 'true' : undefined}>{r.id}</a>
								{:else}
									{r.id}
								{/if}
							</td>
							<td class="max-w-32 truncate font-mono text-meta sm:max-w-48" title={r.command}>{r.command}</td>
							<td><StatusBadge status={r.status} /></td>
						</tr>
					{/snippet}
					{#snippet empty()}<EmptyState title="No shell tasks reported." />{/snippet}
				</Table>
			</section>
			<section aria-labelledby="log-h" class="min-w-0">
				<h2 id="log-h" class="mb-2 font-semibold">Log</h2>
				{#if selected === undefined}
					<p class="text-muted">Select a task to see its log.</p>
				{:else}
					{#if selected.cut && ctl.streamed === undefined}
						<Notice kind="warning">Log cut at the server limit.</Notice>
					{/if}
					{#if ctl.streamState === 'interrupted'}
						<Notice kind="warning">Log stream interrupted. Reload to see the latest output.</Notice>
					{/if}
					<p id="stream-state" class="sr-only" aria-live="polite" data-state={ctl.streamState}>{STREAM_LABELS[ctl.streamState]}</p>
					<pre
						id="task-log"
						tabindex="0"
						role="region"
						aria-label="Log of {selected.id}"
						class="max-h-[70vh] overflow-auto rounded-field bg-sunken p-3 font-mono text-meta">{ctl.log}</pre>
				{/if}
			</section>
		</div>
	{/if}
{:else}
	<p class="text-muted" aria-live="polite">Loading timing…</p>
{/if}
