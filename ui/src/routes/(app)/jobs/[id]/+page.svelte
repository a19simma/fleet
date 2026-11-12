<!--
@component
One job: metadata, prompt and the bounded transcript.
-->
<script lang="ts">
	import EmptyState from '#lib/components/EmptyState.svelte';
	import MetaGrid from '#lib/components/MetaGrid.svelte';
	import Notice from '#lib/components/Notice.svelte';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import Time from '#lib/components/Time.svelte';
	import { STATUS } from '#lib/status.js';
	import type { PageProps } from './$types';

	let { data }: PageProps = $props();
	const job = $derived(data.job);
	const tx = $derived(data.transcript);
	const base = $derived(`/jobs/${encodeURIComponent(job.id)}`);
</script>

<svelte:head><title>Job {job.id} · Fleet</title></svelte:head>

{#snippet prLink()}
	{#if job.prLink && job.prUrl !== undefined}
		<a href={job.prUrl} rel="noreferrer">{job.prUrl}</a>
	{:else if job.prUrl !== undefined}
		{job.prUrl}
	{:else}
		<span aria-hidden="true">–</span><span class="sr-only">none</span>
	{/if}
{/snippet}

{#snippet created()}
	<Time ms={job.createdMs} nowMs={data.nowMs} />
{/snippet}

{#snippet errorLine()}
	{#if job.error !== undefined}
		<span class="text-error">Error: {job.error}</span>
	{:else}
		<span aria-hidden="true">–</span><span class="sr-only">none</span>
	{/if}
{/snippet}

<header class="mb-4 flex flex-wrap items-center justify-between gap-2">
	<h1 class="flex flex-wrap items-center gap-2 text-title">
		<span class="font-mono">{job.id}</span>
		<StatusBadge status={job.status} />
	</h1>
	<nav aria-label="Job links" class="flex gap-4">
		<a href="{base}/timing">Timing</a>
		<a href="/jobs">All jobs</a>
	</nav>
</header>

<div class="grid gap-6 lg:grid-cols-[22rem_1fr]">
	<div class="min-w-0">
		<MetaGrid
			items={[
				{ label: 'State', value: STATUS[job.status].label },
				{ label: 'Repo', value: job.repo, mono: true },
				{ label: 'Base ref', value: job.baseRef, mono: true },
				{ label: 'Branch', value: job.branch, mono: true },
				{ label: 'Phase', value: job.phase },
				{ label: 'Progress', value: job.progress },
				{ label: 'Created', snippet: created },
				{ label: 'Pull request', snippet: prLink },
				{ label: 'Error', snippet: errorLine }
			]}
		/>
		{#if data.summary.length > 0}
			<h2 class="mt-6 mb-2 font-semibold">Summary</h2>
			<MetaGrid items={data.summary} />
		{/if}
		<h2 class="mt-6 mb-2 font-semibold">Prompt</h2>
		<pre
			class="rounded-field bg-sunken p-3 font-mono text-meta break-words whitespace-pre-wrap">{job.prompt}</pre>
	</div>

	<section aria-labelledby="tx-h" class="min-w-0">
		<h2 id="tx-h" class="mb-2 font-semibold">Transcript</h2>
		<div class="mb-2 flex flex-wrap items-center gap-4 text-small">
			<span class="text-muted">{tx.entries.length} entries</span>
			{#if data.raw}
				<a href={base}>Pretty</a>
			{:else}
				<a href="{base}?raw=1">Raw</a>
			{/if}
			<a href="#tx-end">Jump to end</a>
			{#if tx.failureId !== undefined && !data.raw}
				<a href="#{tx.failureId}">Jump to failure</a>
			{/if}
		</div>
		{#if tx.cut}
			<Notice kind="warning">{tx.cutText} <a href="{base}?raw=1">Open raw for the full stream.</a></Notice>
		{/if}
		{#if data.empty !== undefined}
			<EmptyState title={data.empty} />
		{:else if data.raw}
			<pre
				tabindex="0"
				role="region"
				aria-label="Raw transcript"
				class="overflow-x-auto rounded-field bg-sunken p-3 font-mono text-meta">{tx.raw}</pre>
		{:else}
			<ol aria-label="Transcript entries" class="flex flex-col gap-1">
				{#each tx.entries as e (e.id)}
					<li id={e.id}>
						<details open={e.open} class="rounded-field border border-line">
							<summary
								class="flex h-row cursor-pointer items-center gap-2 px-2 {e.muted ? 'text-muted' : ''}"
							>
								<span class="font-semibold">{e.kind}</span>
								<span class="min-w-0 flex-1 truncate">{e.title}</span>
								{#if e.result === 'failed'}
									<span class="text-error">✕<span class="sr-only"> failed</span></span>
								{:else if e.result === 'ok'}
									<span class="text-success">✓<span class="sr-only"> ok</span></span>
								{/if}
							</summary>
							<div class="border-t border-line p-2">
								{#if e.stats !== undefined && e.stats.length > 0}
									<MetaGrid items={e.stats} />
								{/if}
								{#if e.body !== ''}
									<pre
										tabindex="0"
										role="region"
										aria-label="{e.kind} {e.id}"
										class="overflow-x-auto font-mono text-meta whitespace-pre-wrap">{e.body}</pre>
								{/if}
								{#if e.output !== undefined}
									<pre
										tabindex="0"
										role="region"
										aria-label="Output of {e.id}"
										class="mt-2 overflow-x-auto bg-sunken p-2 font-mono text-meta">{e.output}</pre>
								{/if}
							</div>
						</details>
					</li>
				{/each}
			</ol>
		{/if}
		<p id="tx-end" tabindex="-1" class="sr-only">End of transcript</p>
	</section>
</div>
