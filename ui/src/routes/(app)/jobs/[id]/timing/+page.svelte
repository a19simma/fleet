<!--
@component
Shell timing of one job. With JS, a running task's log streams in place of
the server snapshot.
-->
<script lang="ts">
	import EmptyState from '#lib/components/EmptyState.svelte';
	import MetaGrid from '#lib/components/MetaGrid.svelte';
	import Notice from '#lib/components/Notice.svelte';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import Table from '#lib/components/Table.svelte';
	import type { PageProps } from './$types';

	let { data }: PageProps = $props();
	const base = $derived(`/jobs/${encodeURIComponent(data.jobId)}`);

	let streamed = $state<string | undefined>(undefined);
	let streamState = $state('');
	const log = $derived(streamed ?? data.selected?.log ?? '');

	$effect(() => {
		const sel = data.selected;
		streamed = undefined;
		streamState = '';
		if (sel === undefined || !sel.live) return;
		const ctrl = new AbortController();
		const src = `${base}/timing/log?task=${encodeURIComponent(sel.id)}`;
		void (async () => {
			try {
				const res = await fetch(src, { signal: ctrl.signal });
				if (!res.ok || res.body === null) return;
				streamState = 'Streaming';
				const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
				let text = '';
				for (;;) {
					const next = await reader.read();
					if (next.done) break;
					text += next.value;
					streamed = text;
				}
				streamState = 'Ended';
			} catch {
				if (!ctrl.signal.aborted) streamState = 'Ended';
			}
		})();
		return () => ctrl.abort();
	});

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

<svelte:head><title>Timing of {data.jobId} · Fleet</title></svelte:head>

{#snippet none()}<span aria-hidden="true">–</span><span class="sr-only">none</span>{/snippet}

<header class="mb-4 flex flex-wrap items-center justify-between gap-2">
	<h1 class="text-title">Timing of <span class="font-mono">{data.jobId}</span></h1>
	<a href={base}>Job</a>
</header>

{#if data.summary.length > 0}
	<div class="mb-6"><MetaGrid items={data.summary} /></div>
{/if}

<section aria-labelledby="breakdown-caption" class="mb-6">
	<Table id="breakdown" caption="Time breakdown (job-relative ms)" columns={breakdown} rows={data.rows} compact>
		{#snippet row(r)}
			<tr>
				<td class="max-w-80 truncate font-mono text-meta">{r.command}</td>
				<td class="text-right tabular-nums">{r.startMs}</td>
				<td class="text-right tabular-nums">{#if r.endMs !== undefined}{r.endMs}{:else}{@render none()}{/if}</td>
				<td class="text-right tabular-nums">{r.durationMs}</td>
				<td class="text-right tabular-nums">{#if r.exit !== undefined}{r.exit}{:else}{@render none()}{/if}</td>
				<td>{r.background ? 'Yes' : 'No'}</td>
				<td>{#if r.endedBy !== undefined}{r.endedBy}{:else}{@render none()}{/if}</td>
			</tr>
		{/snippet}
		{#snippet empty()}<EmptyState title="No shell tasks reported." />{/snippet}
	</Table>
</section>

{#if data.rows.length > 0}
	<div class="grid gap-6 lg:grid-cols-[26rem_1fr]">
		<section class="min-w-0">
			<Table id="tasks" caption="Shell tasks" columns={tasks} rows={data.rows} compact>
				{#snippet row(r)}
					<tr>
						<td class="font-mono text-meta">
							<a href="?task={encodeURIComponent(r.id)}" aria-current={data.selected?.id === r.id ? 'true' : undefined}
								>{r.id}</a
							>
						</td>
						<td class="max-w-48 truncate font-mono text-meta">{r.command}</td>
						<td><StatusBadge status={r.status} /></td>
					</tr>
				{/snippet}
				{#snippet empty()}<EmptyState title="No shell tasks reported." />{/snippet}
			</Table>
		</section>
		<section aria-labelledby="log-h" class="min-w-0">
			<h2 id="log-h" class="mb-2 font-semibold">Log</h2>
			{#if data.selected === undefined}
				<p class="text-muted">Select a task to see its log.</p>
			{:else}
				{#if data.selected.cut && streamed === undefined}
					<Notice kind="warning">Log cut at the server limit.</Notice>
				{/if}
				<p class="sr-only" aria-live="polite">{streamState}</p>
				<pre
					tabindex="0"
					role="region"
					aria-label="Log of {data.selected.id}"
					class="max-h-[70vh] overflow-auto rounded-field bg-sunken p-3 font-mono text-meta">{log}</pre>
			{/if}
		</section>
	</div>
{/if}
