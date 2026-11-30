<!--
@component
A plan card: status line, summary, the first steps, and the chips for risks, open decisions and versions.
Gestures and actions live in the stack.
-->
<script lang="ts">
	import { RISK, riskSummary } from '#lib/asks/plan.js';
	import type { SteerDraft } from '#lib/asks/steer.svelte.js';
	import { cardStatus } from '#lib/asks/status.js';
	import type { PlanAsk } from '#lib/asks/types.js';
	import StatusBadge from './StatusBadge.svelte';

	interface Props {
		ask: PlanAsk;
		draft: SteerDraft;
		blocking: number;
		sendFailed?: boolean;
		onchildren: () => void;
		onversions: () => void;
		onrisks: () => void;
		onstep: (key: string) => void;
	}

	let { ask, draft, blocking, sendFailed = false, onchildren, onversions, onrisks, onstep }: Props = $props();
	const status = $derived(cardStatus({ state: ask.state, sendFailed }));
	const steps = $derived(ask.spec.steps);
	const tiers = [3, 4, 6] as const;
	const total = $derived(ask.history.filter((h) => h.kind === 'plan').length + 1);
	const hasDecisions = $derived(ask.children.length > 0);

	function tierClass(i: number): string {
		if (i < 3) return 'flex';
		if (i < 4) return 'hidden [@media(min-height:640px)]:flex';
		if (i < 6) return 'hidden [@media(min-height:780px)]:flex';
		return 'hidden';
	}

	function moreClass(tier: number): string {
		if (tier === 3) return 'block [@media(min-height:640px)]:hidden';
		if (tier === 4) return 'hidden [@media(min-height:640px)]:block [@media(min-height:780px)]:hidden';
		return 'hidden [@media(min-height:780px)]:block';
	}
</script>

<div class="flex min-h-0 flex-1 flex-col gap-2" role="group" aria-roledescription="plan card" aria-labelledby="q-{ask.id}">
	<p class="flex flex-wrap items-center gap-x-2 text-meta">
		<StatusBadge status={status.status} label={status.label} />
		<span class="text-muted">· {ask.jobName} · {ask.box}</span>
		<button
			type="button"
			class="min-h-11 rounded-field border border-line px-2 text-small hover:bg-hover"
			data-testid="version-chip"
			onclick={onversions}>v{ask.version} of {total}</button
		>
	</p>
	<h2 id="q-{ask.id}" tabindex="-1" class="line-clamp-4 shrink-0 text-title font-semibold" data-testid="question">{ask.spec.summary}</h2>
	<ol class="min-h-0 flex-1 divide-y divide-line overflow-y-auto rounded-field border border-line" data-testid="steps">
		{#each steps as s, i (s.key)}
			{@const mark = draft.markFor(s.key)}
			<li class={tierClass(i)} data-step={s.key}>
				<button type="button" class="flex min-h-11 w-full items-center gap-2 px-3 text-start hover:bg-hover" onclick={() => onstep(s.key)}>
					<span class="tabular-nums text-muted">{i + 1}</span>
					<span class="line-clamp-2 min-w-0 flex-1 {mark.action === 'skip' ? 'text-muted line-through' : ''}">{s.title}</span>
					{#if mark.action !== 'keep'}<span class="text-small text-info">{mark.action === 'skip' ? 'Skip' : 'Edit'}</span>{/if}
					<span class="text-small whitespace-nowrap {RISK[s.risk].tone}"
						><span aria-hidden="true">{RISK[s.risk].glyph} </span>{RISK[s.risk].word}<span class="sr-only"> risk</span></span
					>
				</button>
			</li>
		{/each}
		{#each tiers as t (t)}
			{#if steps.length > t}
				<li class="{moreClass(t)} px-3 py-2 text-small text-muted" data-testid="more-steps">+{steps.length - t} more steps</li>
			{/if}
		{/each}
	</ol>
	<div class="flex flex-wrap gap-2">
		<button type="button" class="min-h-11 rounded-field border border-line px-3 text-small hover:bg-hover" onclick={onrisks}>
			Risks: {riskSummary(steps)}
		</button>
		{#if hasDecisions}
			{#if blocking > 0}
				<button
					type="button"
					class="min-h-11 rounded-field border border-warning px-3 text-small text-warning"
					data-testid="decisions-chip"
					onclick={onchildren}><span aria-hidden="true">▲ </span>{blocking} open {blocking === 1 ? 'decision' : 'decisions'}</button
				>
			{:else}
				<span class="inline-flex min-h-11 items-center px-3 text-small text-success" data-testid="decisions-chip"
					><span aria-hidden="true">✓ </span>Decisions answered</span
				>
			{/if}
		{/if}
		{#if draft.hasContent}
			<span class="inline-flex min-h-11 items-center px-3 text-small text-info" data-testid="draft-chip">Steering staged</span>
		{/if}
	</div>
</div>
