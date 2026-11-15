<!--
@component
One job: metadata, summary figures, prompt and the bounded transcript, read
from `GET /api/jobs/{id}` after mount. `?raw=1` shows the raw lines. Served
by the `200.html` fallback.
-->
<script lang="ts">
	import { page } from '$app/state';
	import EmptyState from '#lib/console/components/EmptyState.svelte';
	import ErrorState from '#lib/console/components/ErrorState.svelte';
	import MetaGrid from '#lib/console/components/MetaGrid.svelte';
	import Notice from '#lib/console/components/Notice.svelte';
	import StatusBadge from '#lib/console/components/StatusBadge.svelte';
	import Time from '#lib/console/components/Time.svelte';
	import { statusInfo } from '#lib/console/index.js';
	import { jobTitle } from '#lib/job.js';
	import { JobPage } from '#lib/job.svelte.js';

	const ctl = new JobPage(
		(input, init) => fetch(input, init),
		(href) => location.assign(href),
		() => location.pathname + location.search
	);

	const id = $derived(page.params.id ?? '');
	const raw = $derived(page.url.searchParams.getAll('raw').join() === '1');
	const base = $derived(`/jobs/${encodeURIComponent(id)}`);
	const d = $derived(ctl.detail);

	$effect(() => {
		const abort = new AbortController();
		void ctl.load(id, raw, abort.signal);
		return () => abort.abort();
	});
</script>

<svelte:head><title>{jobTitle('Job', id, ctl.error)}</title></svelte:head>

{#if ctl.error !== undefined}
	<ErrorState status={ctl.error} retryHref={page.url.pathname + page.url.search} />
{:else if d !== undefined}
	{@const job = d.job}

	{#snippet prLink()}
		{#if job.prLink && job.prUrl !== null}
			<a href={job.prUrl} rel="noreferrer">{job.prUrl}</a>
		{:else if job.prUrl !== null}
			{job.prUrl}
		{:else}
			<span aria-hidden="true">–</span><span class="sr-only">none</span>
		{/if}
	{/snippet}

	{#snippet created()}
		<Time ms={job.createdMs} nowMs={d.nowMs} />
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
			<a class="inline-flex min-h-6 items-center" href="{base}/timing">Timing</a>
			<a class="inline-flex min-h-6 items-center" href="/jobs">All jobs</a>
		</nav>
	</header>

	<div class="grid gap-6 lg:grid-cols-[22rem_1fr]">
		<div class="min-w-0">
			<section id="job-meta" aria-label="Job details">
				<MetaGrid
					items={[
						{ label: 'State', value: statusInfo(job.status).label },
						{ label: 'Repo', value: job.repo, mono: true },
						{ label: 'Base ref', value: job.baseRef, mono: true },
						{ label: 'Branch', value: job.branch ?? undefined, mono: true },
						{ label: 'Phase', value: job.phase },
						{ label: 'Progress', value: job.progress },
						{ label: 'Created', snippet: created },
						{ label: 'Pull request', snippet: prLink },
						{ label: 'Error', snippet: errorLine }
					]}
				/>
			</section>
			{#if d.summary.length > 0}
				<section id="job-summary" aria-labelledby="summary-h">
					<h2 id="summary-h" class="mt-6 mb-2 font-semibold">Summary</h2>
					<MetaGrid items={d.summary} />
				</section>
			{/if}
			<h2 class="mt-6 mb-2 font-semibold">Prompt</h2>
			<pre class="rounded-field bg-sunken p-3 font-mono text-meta break-words whitespace-pre-wrap">{job.prompt}</pre>
		</div>

		<section id="transcript" aria-labelledby="tx-h" class="min-w-0">
			<h2 id="tx-h" class="mb-2 font-semibold">Transcript</h2>
			<div class="mb-2 flex flex-wrap items-center gap-4 text-small">
				<span class="text-muted">{d.transcript.lines.length} entries</span>
				{#if d.raw}
					<a id="raw-toggle" class="inline-flex min-h-6 items-center" href={base}>Pretty</a>
				{:else}
					<a id="raw-toggle" class="inline-flex min-h-6 items-center" href="{base}?raw=1">Raw</a>
				{/if}
				<a class="inline-flex min-h-6 items-center" href="#tx-end">Jump to end</a>
			</div>
			{#if d.transcript.cut}
				<Notice kind="warning">{d.transcript.cutText} <a href="{base}?raw=1">Open raw for the full stream.</a></Notice>
			{/if}
			{#if d.empty !== undefined}
				<EmptyState title={d.empty} />
			{:else if d.raw}
				<pre
					tabindex="0"
					role="region"
					aria-label="Raw transcript"
					class="overflow-x-auto rounded-field bg-sunken p-3 font-mono text-meta">{d.transcript.lines.join('\n')}</pre>
			{:else}
				<ol aria-label="Transcript entries" class="flex flex-col gap-1">
					{#each d.transcript.lines as line, i (i)}
						<li class="rounded-field border border-line p-2">
							<pre class="overflow-x-auto font-mono text-meta whitespace-pre-wrap">{line}</pre>
						</li>
					{/each}
				</ol>
			{/if}
			<p id="tx-end" tabindex="-1" class="sr-only">End of transcript</p>
		</section>
	</div>
{:else}
	<p class="text-muted" aria-live="polite">Loading job…</p>
{/if}
