<!--
@component
The Details sheet of a decision: full text, every option, deadline, reroll count and Defer.
-->
<script lang="ts">
	import { absolute } from '#lib/time.js';
	import { letter } from '#lib/asks/format.js';
	import type { DecisionAsk } from '#lib/asks/types.js';
	import Sheet from './Sheet.svelte';

	interface Props {
		open: boolean;
		ask: DecisionAsk;
		rejected: readonly string[];
		onfocus: (key: string) => void;
		ondefer: () => void;
		onclose: () => void;
	}

	let { open, ask, rejected, onfocus, ondefer, onclose }: Props = $props();
</script>

<Sheet {open} title="Details" {onclose}>
	<p class="text-small text-muted">{ask.spec.why}</p>
	<h3 class="mt-2 text-title font-semibold">{ask.spec.question}</h3>
	<ol class="mt-4 space-y-2">
		{#each ask.spec.options as o, i (o.key)}
			<li>
				<button
					type="button"
					class="min-h-11 w-full rounded-field border border-line p-3 text-start hover:bg-hover {rejected.includes(o.key)
						? 'opacity-60'
						: ''}"
					onclick={() => {
						onfocus(o.key);
						onclose();
					}}
				>
					<span class="font-mono text-small">{letter(i)}</span>
					<span class="font-medium">{o.label}</span>
					{#if o.key === ask.spec.recommendedKey}<span class="text-small text-link"> Recommended</span>{/if}
					{#if rejected.includes(o.key)}<span class="text-small text-muted"> ✕ Rejected</span>{/if}
					<span class="mt-1 block whitespace-pre-line">{o.detail}</span>
					<span class="mt-1 block text-small text-muted">{o.consequence}</span>
				</button>
			</li>
		{/each}
	</ol>
	<dl class="mt-4 grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-small">
		<dt class="text-muted">Deadline</dt>
		<dd>{absolute(ask.expiresAtMs)}</dd>
		<dt class="text-muted">Job</dt>
		<dd>{ask.jobName}</dd>
		<dt class="text-muted">Box</dt>
		<dd>{ask.box}</dd>
		<dt class="text-muted">Rerolls used</dt>
		<dd>{ask.rerollCount} of 3</dd>
	</dl>
	<button
		type="button"
		class="mt-4 h-14 w-full rounded-field border border-line hover:bg-hover"
		onclick={() => {
			ondefer();
			onclose();
		}}>Defer to the end of the stack</button
	>
</Sheet>
