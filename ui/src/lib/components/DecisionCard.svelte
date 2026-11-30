<!--
@component
A decision card: status line, why, question and the option area. Gestures and actions live in the stack.
-->
<script lang="ts">
	import { cardStatus } from '#lib/asks/status.js';
	import type { DecisionAsk } from '#lib/asks/types.js';
	import { isImageChoice } from '#lib/asks/images.js';
	import ImageOptions from './ImageOptions.svelte';
	import OptionArea from './OptionArea.svelte';
	import StatusBadge from './StatusBadge.svelte';

	interface Props {
		ask: DecisionAsk;
		focusedKey: string | undefined;
		rejected: readonly string[];
		outOfOptions: boolean;
		sendFailed?: boolean;
		imageSelected?: string | undefined;
		onfocus: (key: string) => void;
		onrestore: (key: string) => void;
		onmore: () => void;
	}

	let {
		ask,
		focusedKey,
		rejected,
		outOfOptions,
		sendFailed = false,
		imageSelected = $bindable(),
		onfocus,
		onrestore,
		onmore
	}: Props = $props();
	const images = $derived(isImageChoice(ask));
	const status = $derived(cardStatus({ state: ask.state, sendFailed }));
</script>

<div class="flex min-h-0 flex-1 flex-col gap-2" role="group" aria-roledescription="decision card" aria-labelledby="q-{ask.id}">
	<p class="flex flex-wrap items-center gap-x-2 text-meta">
		<StatusBadge status={status.status} label={status.label} />
		<span class="text-muted">· {ask.jobName} · {ask.box}</span>
	</p>
	<p class="line-clamp-2 shrink-0 text-small text-muted">{ask.spec.why}</p>
	<h2 id="q-{ask.id}" tabindex="-1" class="line-clamp-3 shrink-0 text-title font-semibold" data-testid="question">{ask.spec.question}</h2>
	{#if images}
		{#key `${ask.id}.${ask.version}`}<ImageOptions {ask} bind:selected={imageSelected} />{/key}
	{:else if outOfOptions}
		<div class="flex-1 rounded-field border border-dashed border-line p-4" data-testid="no-more">
			<h3 class="font-semibold">No more options</h3>
			<p class="mt-1 text-muted">You rejected every option. Reroll for new ones, or defer this card.</p>
			<ul class="mt-3 space-y-1">
				{#each ask.spec.options as o (o.key)}
					<li>
						<button type="button" class="min-h-11 text-link" onclick={() => onrestore(o.key)}>Bring back {o.label}</button>
					</li>
				{/each}
			</ul>
		</div>
	{:else}
		<OptionArea {ask} {focusedKey} {rejected} {onfocus} {onrestore} {onmore} />
	{/if}
</div>
