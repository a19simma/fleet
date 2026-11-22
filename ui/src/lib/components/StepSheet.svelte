<!--
@component
One step in full: detail, files and risk, with its Keep, Skip or Edit mark.
-->
<script lang="ts">
	import { RISK } from '#lib/asks/plan.js';
	import type { PlanStep, StepMark } from '#lib/asks/types.js';
	import Sheet from './Sheet.svelte';
	import StepMarkControl from './StepMarkControl.svelte';

	interface Props {
		step: PlanStep | undefined;
		mark: StepMark;
		onmark: (mark: StepMark) => void;
		onclose: () => void;
	}

	let { step, mark, onmark, onclose }: Props = $props();
</script>

<Sheet open={step !== undefined} title={step?.title ?? 'Step'} {onclose}>
	{#if step !== undefined}
		<p class="text-small {RISK[step.risk].tone}"><span aria-hidden="true">{RISK[step.risk].glyph} </span>{RISK[step.risk].word} risk</p>
		<p class="mt-2">{step.detail}</p>
		{#if step.files.length > 0}
			<h3 class="mt-3 font-semibold">Files</h3>
			<ul class="font-mono text-small">
				{#each step.files as f (f)}<li class="break-all">{f}</li>{/each}
			</ul>
		{/if}
		<h3 class="mt-3 mb-1 font-semibold">Steering for this step</h3>
		<StepMarkControl stepKey={step.key} {mark} onchange={onmark} />
	{/if}
</Sheet>
