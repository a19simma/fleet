<!--
@component
The Steer sheet: a staged note, a mark per step, and an opt-in step-by-step mode.
Nothing is sent until a footer button. The draft persists per plan version.
-->
<script lang="ts">
	import { RISK } from '#lib/asks/plan.js';
	import type { SteerDraft } from '#lib/asks/steer.svelte.js';
	import { MAX_STEER_CHARS, type PlanAsk } from '#lib/asks/types.js';
	import Sheet from './Sheet.svelte';
	import StepMarkControl from './StepMarkControl.svelte';

	interface Props {
		open: boolean;
		ask: PlanAsk;
		draft: SteerDraft;
		canApprove: boolean;
		rerollsLeft: number;
		onapprove: () => void;
		onreroll: () => void;
		onclose: () => void;
	}

	let { open, ask, draft, canApprove, rerollsLeft, onapprove, onreroll, onclose }: Props = $props();
	let stepMode = $state(false);
	let at = $state(0);
	const steps = $derived(ask.spec.steps);
	const used = $derived([...draft.note].length);
	const step = $derived(steps[at]);
	let countAnnounce = $state('');

	$effect(() => {
		if (used >= 450) countAnnounce = `${used} of ${MAX_STEER_CHARS} characters`;
		else countAnnounce = '';
	});
</script>

<Sheet {open} title="Steer plan v{ask.version}" tall {onclose}>
	<label class="block font-medium" for="steer-note">Note for the job</label>
	<textarea
		id="steer-note"
		class="mt-1 min-h-24 w-full rounded-field border border-line bg-sunken p-2 text-[16px] lg:text-body"
		maxlength={MAX_STEER_CHARS}
		value={draft.note}
		oninput={(e) => draft.setNote(e.currentTarget.value)}></textarea>
	<p class="text-small text-muted" aria-hidden="true">{used} of {MAX_STEER_CHARS}</p>
	<p class="sr-only" role="status">{countAnnounce}</p>

	<label class="mt-3 flex min-h-11 items-center gap-2">
		<input type="checkbox" bind:checked={stepMode} class="size-5" />
		<span>Review step by step</span>
	</label>

	{#if stepMode && step !== undefined}
		<section class="mt-2 rounded-field border border-line p-3" aria-label="Step {at + 1} of {steps.length}">
			<p class="text-small text-muted tabular-nums">Step {at + 1} of {steps.length}</p>
			<h3 class="font-semibold">{step.title}</h3>
			<p class="text-small {RISK[step.risk].tone}"><span aria-hidden="true">{RISK[step.risk].glyph} </span>{RISK[step.risk].word} risk</p>
			<p class="mt-1">{step.detail}</p>
			<div class="mt-2">
				<StepMarkControl stepKey={step.key} mark={draft.markFor(step.key)} onchange={(m) => draft.setMark(step.key, m)} />
			</div>
			<div class="mt-2 flex gap-2">
				<button
					type="button"
					class="min-h-11 flex-1 rounded-field border border-line hover:bg-hover"
					disabled={at === 0}
					onclick={() => (at -= 1)}>Previous step</button
				>
				<button
					type="button"
					class="min-h-11 flex-1 rounded-field border border-line hover:bg-hover"
					disabled={at >= steps.length - 1}
					onclick={() => (at += 1)}>Next step</button
				>
			</div>
		</section>
	{:else}
		<ul class="mt-2 space-y-3">
			{#each steps as s, i (s.key)}
				<li class="rounded-field border border-line p-3">
					<p class="font-medium"><span class="tabular-nums text-muted">{i + 1}. </span>{s.title}</p>
					<div class="mt-2"><StepMarkControl stepKey={s.key} mark={draft.markFor(s.key)} onchange={(m) => draft.setMark(s.key, m)} /></div>
				</li>
			{/each}
		</ul>
	{/if}

	{#snippet footer()}
		<div class="flex flex-wrap gap-2">
			<button type="button" class="h-14 min-w-24 flex-1 rounded-field border border-line hover:bg-hover" onclick={onclose}>Cancel</button>
			<button
				type="button"
				class="h-14 min-w-24 flex-1 rounded-field border border-line hover:bg-hover aria-disabled:opacity-60"
				aria-disabled={rerollsLeft === 0 ? 'true' : undefined}
				onclick={() => rerollsLeft > 0 && onreroll()}>Reroll with note</button
			>
			<button
				type="button"
				class="h-14 min-w-24 flex-1 rounded-field border border-accept bg-accept font-medium text-on-link aria-disabled:opacity-60"
				aria-disabled={canApprove ? undefined : 'true'}
				onclick={() => canApprove && onapprove()}>Approve with steering</button
			>
		</div>
	{/snippet}
</Sheet>
