<!--
@component
The diff of two plan versions by step key: a summary line, one row per changed step, and the unchanged steps collapsed.
-->
<script lang="ts">
	import { diffSteps, RISK, summarizeDiff, summaryLine, wordDiff, type DiffClass, type StepDiff, type WordRun } from '#lib/asks/plan.js';
	import type { PlanSpec } from '#lib/asks/types.js';

	interface Props {
		base: PlanSpec;
		next: PlanSpec;
	}

	let { base, next }: Props = $props();
	let showUnchanged = $state(false);

	const rows = $derived(diffSteps(base, next));
	const summary = $derived(summaryLine(summarizeDiff(rows)));
	const changed = $derived(rows.filter((r) => r.class !== 'unchanged'));
	const unchanged = $derived(rows.filter((r) => r.class === 'unchanged'));

	const MARK: Record<DiffClass, { glyph: string; word: string; tone: string; bar: string }> = {
		added: { glyph: '+', word: 'Added', tone: 'text-success', bar: 'border-success' },
		removed: { glyph: '−', word: 'Removed', tone: 'text-muted line-through', bar: 'border-line' },
		changed: { glyph: '~', word: 'Changed', tone: 'text-info', bar: 'border-info' },
		moved: { glyph: '↕', word: 'Moved', tone: 'text-muted', bar: 'border-line' },
		unchanged: { glyph: '', word: 'Unchanged', tone: 'text-muted', bar: 'border-transparent' }
	};

	function runs(before: string, after: string): WordRun[] {
		return wordDiff(before, after);
	}

	function added(d: StepDiff): string[] {
		return d.step.files.filter((f) => !(d.base?.files ?? []).includes(f));
	}

	function removed(d: StepDiff): string[] {
		return (d.base?.files ?? []).filter((f) => !d.step.files.includes(f));
	}
</script>

<p class="text-small font-medium" role="status" data-testid="diff-summary">{summary}</p>
<ul class="mt-2 space-y-2">
	{#each changed as d (d.key)}
		<li class="border-s-2 ps-3 {MARK[d.class].bar}" data-diff={d.class}>
			<p class="flex min-h-11 flex-wrap items-center gap-2">
				<span class="font-mono text-meta">{d.key}</span>
				<span class={MARK[d.class].tone}><span aria-hidden="true">{MARK[d.class].glyph} </span>{MARK[d.class].word}</span>
				<span class={d.class === 'removed' ? 'text-muted line-through' : ''}>{d.step.title}</span>
			</p>
			{#if d.class === 'changed' && d.base !== undefined}
				{#if d.fields.includes('title')}
					<p>
						{#each runs(d.base.title, d.step.title) as r, i (i)}
							{#if r.kind === 'added'}<ins class="bg-sunken text-success no-underline"
									><span class="sr-only">added </span>{r.text + ' '}</ins
								>{:else if r.kind === 'removed'}<del class="bg-sunken text-muted"><span class="sr-only">removed </span>{r.text + ' '}</del
								>{:else}{r.text + ' '}{/if}
						{/each}
					</p>
				{/if}
				{#if d.fields.includes('detail')}
					<p class="text-muted">
						{#each runs(d.base.detail, d.step.detail) as r, i (i)}
							{#if r.kind === 'added'}<ins class="bg-sunken text-success no-underline"
									><span class="sr-only">added </span>{r.text + ' '}</ins
								>{:else if r.kind === 'removed'}<del class="bg-sunken text-muted"><span class="sr-only">removed </span>{r.text + ' '}</del
								>{:else}{r.text + ' '}{/if}
						{/each}
					</p>
				{/if}
				{#if d.fields.includes('files')}
					<ul class="font-mono text-small">
						{#each added(d) as f (f)}<li class="text-success">+ {f}<span class="sr-only"> added</span></li>{/each}
						{#each removed(d) as f (f)}<li class="text-muted line-through">− {f}<span class="sr-only"> removed</span></li>{/each}
					</ul>
				{/if}
				{#if d.fields.includes('risk')}
					<p class="text-small">
						<span class={RISK[d.step.risk].tone}>{RISK[d.step.risk].glyph} {RISK[d.step.risk].word}</span>, was
						{RISK[d.base.risk].glyph}
						{RISK[d.base.risk].word}
					</p>
				{/if}
				{#if d.fields.includes('image')}<p class="text-small text-info">Image changed</p>{/if}
			{/if}
		</li>
	{/each}
</ul>
{#if unchanged.length > 0}
	<button type="button" class="mt-2 min-h-11 text-link" aria-expanded={showUnchanged} onclick={() => (showUnchanged = !showUnchanged)}>
		{unchanged.length} unchanged
	</button>
	{#if showUnchanged}
		<ul class="space-y-1">
			{#each unchanged as d (d.key)}
				<li class="flex min-h-11 items-center gap-2 text-muted"><span class="font-mono text-meta">{d.key}</span> {d.step.title}</li>
			{/each}
		</ul>
	{/if}
{/if}
