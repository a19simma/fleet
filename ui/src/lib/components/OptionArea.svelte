<!--
@component
The text option area of a decision card: one option at a time, with lettered chips to jump between them.
-->
<script lang="ts">
	import { letter } from '#lib/asks/format.js';
	import type { DecisionAsk, DecisionOption } from '#lib/asks/types.js';

	interface Props {
		ask: DecisionAsk;
		focusedKey: string | undefined;
		rejected: readonly string[];
		onfocus: (key: string) => void;
		onrestore: (key: string) => void;
		onmore: () => void;
	}

	let { ask, focusedKey, rejected, onfocus, onrestore, onmore }: Props = $props();

	const options = $derived(
		ask.spec.options
			.map((o, i) => ({ o, letter: letter(i) }))
			.sort((a, b) => Number(b.o.key === ask.spec.recommendedKey) - Number(a.o.key === ask.spec.recommendedKey))
	);
	const shown = $derived(options.find((x) => x.o.key === focusedKey) ?? options[0]);
	const index = $derived(options.findIndex((x) => x.o.key === shown?.o.key));

	function pick(o: DecisionOption): void {
		if (rejected.includes(o.key)) onrestore(o.key);
		else onfocus(o.key);
	}
</script>

{#if shown !== undefined}
	<div
		class="min-h-0 flex-1 overflow-y-auto border-s-2 [@media(min-height:640px)]:min-h-60 ps-3 {shown.o.key === ask.spec.recommendedKey
			? 'border-link'
			: 'border-transparent'}"
		data-testid="option"
		data-key={shown.o.key}
	>
		<p class="flex flex-wrap items-center gap-2 text-small">
			<span class="font-mono text-meta" aria-hidden="true">{shown.letter}</span>
			{#if shown.o.key === ask.spec.recommendedKey}<span class="font-medium text-link">Recommended</span>{/if}
			{#if rejected.includes(shown.o.key)}<span class="text-muted">✕ Rejected</span>{/if}
		</p>
		<h3 class="mt-1 text-body font-semibold">
			<span class="sr-only">Option {shown.letter}: </span>{shown.o.label}
		</h3>
		<p class="mt-1 line-clamp-6 whitespace-pre-line">{shown.o.detail}</p>
		<p class="mt-2 text-small text-muted">{shown.o.consequence}</p>
		<button type="button" class="mt-1 min-h-11 text-small text-link" onclick={onmore}>More</button>
	</div>
	<div class="flex flex-wrap items-center gap-1" role="group" aria-label="Options">
		{#each options as x (x.o.key)}
			<button
				type="button"
				class="min-h-11 min-w-11 rounded-field border font-mono text-small {x.o.key === shown.o.key
					? 'border-link text-link'
					: 'border-line text-muted'} {rejected.includes(x.o.key) ? 'opacity-60' : ''}"
				aria-pressed={x.o.key === shown.o.key}
				aria-label="Option {x.letter}{rejected.includes(x.o.key) ? ', rejected, tap to restore' : ''}: {x.o.label}"
				data-chip={x.o.key}
				onclick={() => pick(x.o)}
			>
				<span aria-hidden="true">{x.letter}{rejected.includes(x.o.key) ? '✕' : ''}</span>
			</button>
		{/each}
		<span class="ms-2 text-small text-muted">Option {index + 1} of {options.length}</span>
	</div>
{/if}
