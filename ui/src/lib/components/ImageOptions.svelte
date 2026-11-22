<!--
@component
The image option area of a decision. Two or three options stack with radios; four to six show a grid with a shortlist and a pairwise compare.
Selecting never sends: the stack sends only from its Choose button.
-->
<script lang="ts">
	import { ChoiceRound } from '#lib/asks/choice.svelte.js';
	import { letter } from '#lib/asks/format.js';
	import { imageLayout, imageSrc } from '#lib/asks/images.js';
	import type { DecisionAsk, DecisionOption } from '#lib/asks/types.js';
	import AskImage from './AskImage.svelte';
	import ImageViewer, { type ViewerItem } from './ImageViewer.svelte';

	interface Props {
		ask: DecisionAsk;
		selected: string | undefined;
	}

	let { ask, selected = $bindable() }: Props = $props();
	const keys = $derived(ask.spec.options.map((o) => o.key));
	const layout = $derived(imageLayout(ask.spec.options.length));
	const round = $derived(new ChoiceRound(keys));
	let viewer = $state<readonly ViewerItem[]>([]);
	let announce = $state('');
	let opener: HTMLElement | undefined;

	const out = $derived(ask.spec.options.every((o) => round.eliminated.includes(o.key)));

	function srcOf(o: DecisionOption): string {
		return o.image === undefined ? '' : imageSrc(ask.id, ask.version, o.image);
	}

	function item(o: DecisionOption): ViewerItem {
		const i = keys.indexOf(o.key);
		return { letter: letter(i), src: srcOf(o), alt: o.image?.alt ?? o.label, caption: o.caption };
	}

	function zoom(e: Event, ...os: DecisionOption[]): void {
		opener = e.currentTarget instanceof HTMLElement ? e.currentTarget : undefined;
		viewer = os.map(item);
	}

	function closeViewer(): void {
		viewer = [];
		opener?.focus();
	}

	function choose(key: string): void {
		round.select(key);
		selected = key;
		announce = `Selected ${letter(keys.indexOf(key))}. Press Choose to confirm.`;
	}

	function star(key: string): void {
		round.toggleStar(key);
		announce = round.starred.includes(key)
			? `${letter(keys.indexOf(key))} shortlisted`
			: `${letter(keys.indexOf(key))} removed from shortlist`;
	}

	function dismiss(key: string): void {
		round.eliminate(key);
		if (selected === key) selected = undefined;
		announce = `${letter(keys.indexOf(key))} dismissed`;
	}

	function decide(winner: string): void {
		const pair = round.pair;
		const loser = pair === undefined ? undefined : pair[0] === winner ? pair[1] : pair[0];
		round.decide(winner);
		if (loser !== undefined && selected === loser) selected = undefined;
		if (round.mode === 'overview') {
			selected = winner;
			announce = `${letter(keys.indexOf(winner))} advances${loser === undefined ? '' : `, ${letter(keys.indexOf(loser))} eliminated`}. Press Choose to confirm.`;
		} else {
			announce = `${letter(keys.indexOf(winner))} advances${loser === undefined ? '' : `, ${letter(keys.indexOf(loser))} eliminated`}.`;
		}
	}

	function undo(): void {
		round.undo();
		if (selected !== round.selected && !(selected !== undefined && layout === 'stacked')) selected = round.selected;
		announce = 'Undone.';
	}

	function key(e: KeyboardEvent): void {
		const t = e.target;
		if (t instanceof HTMLElement && t.closest('input[type=text],textarea')) return;
		if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'z') {
			if (round.canUndo) {
				e.preventDefault();
				undo();
			}
		} else if (e.key === 'Escape' && round.mode === 'comparing' && viewer.length === 0) round.back();
		else if (
			e.key.toLowerCase() === 'c' &&
			!e.ctrlKey &&
			!e.metaKey &&
			round.mode === 'overview' &&
			round.canCompare &&
			viewer.length === 0
		)
			round.startCompare();
	}

	const opts = $derived(ask.spec.options);
	const pair = $derived(round.pair === undefined ? undefined : round.pair.map((k) => opts.find((o) => o.key === k)));
</script>

<svelte:window onkeydown={key} />

<p class="sr-only" role="status" aria-live="polite" data-testid="image-live">{announce}</p>

{#if layout === 'stacked'}
	<fieldset class="flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto" data-testid="image-stacked">
		<legend class="sr-only">Options</legend>
		{#each opts as o, i (o.key)}
			{@const sel = selected === o.key}
			<div class="rounded-field border-2 p-1 {sel ? 'border-success' : 'border-transparent'}" data-testid="image-option" data-key={o.key}>
				<AskImage src={srcOf(o)} alt={o.image?.alt ?? o.label} width={o.image?.width ?? 4} height={o.image?.height ?? 3} />
				<div class="flex items-center gap-2 pt-1">
					<label class="flex min-h-11 flex-1 cursor-pointer items-center gap-2">
						<input type="radio" class="size-5" name="image-choice" value={o.key} checked={sel} onchange={() => choose(o.key)} />
						<span class="font-mono text-meta">{letter(i)}</span>
						<span class="font-medium">{o.label}</span>
						{#if sel}<span class="text-small text-success"><span aria-hidden="true">✓ </span>Selected</span>{/if}
					</label>
					<button
						type="button"
						class="min-h-11 min-w-11 rounded-field border border-line px-3 text-small hover:bg-hover"
						aria-label="Zoom {letter(i)}"
						onclick={(e) => zoom(e, ...(opts.length === 2 ? opts : [o]))}>Zoom</button
					>
				</div>
				{#if o.caption !== undefined}<p class="text-small text-muted">{o.caption}</p>{/if}
			</div>
		{/each}
	</fieldset>
{:else if round.mode === 'comparing' && pair !== undefined}
	<section class="flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto" aria-label="Compare" data-testid="image-compare">
		<div class="flex items-center justify-between">
			<button type="button" class="min-h-11 text-link" onclick={() => round.back()}>‹ Overview</button>
			<span class="tabular-nums text-small text-muted"
				>{pair[0] === undefined ? '' : letter(keys.indexOf(pair[0].key))} vs {pair[1] === undefined
					? ''
					: letter(keys.indexOf(pair[1].key))}</span
			>
		</div>
		{#each pair as o (o?.key)}
			{#if o !== undefined}
				<div data-testid="compare-option" data-key={o.key}>
					<AskImage src={srcOf(o)} alt={o.image?.alt ?? o.label} width={o.image?.width ?? 4} height={o.image?.height ?? 3} />
					<div class="flex gap-2 pt-1">
						<button
							type="button"
							class="h-14 flex-1 rounded-field border border-accept bg-accept font-medium text-on-link"
							onclick={() => decide(o.key)}>Pick {letter(keys.indexOf(o.key))}</button
						>
						<button
							type="button"
							class="min-h-11 min-w-11 rounded-field border border-line px-3 hover:bg-hover"
							aria-label="Zoom {letter(keys.indexOf(o.key))}"
							onclick={(e) => zoom(e, ...pair.filter((x): x is DecisionOption => x !== undefined))}>Zoom</button
						>
					</div>
				</div>
			{/if}
		{/each}
	</section>
{:else}
	<div class="flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto" data-testid="image-grid">
		<div class="flex flex-wrap items-center gap-2 text-small">
			<span>{opts.length} options · {round.contenders.length} shortlisted</span>
			<button
				type="button"
				class="min-h-11 rounded-field border border-line px-3 hover:bg-hover disabled:opacity-60"
				disabled={!round.canUndo}
				onclick={undo}>Undo</button
			>
		</div>
		{#if out}
			<p class="rounded-field border border-dashed border-line p-3" data-testid="no-more">No more options. Restore one, or reroll.</p>
		{/if}
		<ul class="grid grid-cols-2 gap-2">
			{#each opts as o, i (o.key)}
				{@const gone = round.eliminated.includes(o.key)}
				{@const sel = selected === o.key}
				{@const starred = round.starred.includes(o.key)}
				<li
					class="rounded-field border-2 p-1 {sel ? 'border-success' : starred ? 'border-link' : 'border-line'} {gone ? 'opacity-60' : ''}"
					data-testid="image-option"
					data-key={o.key}
				>
					<button type="button" class="block w-full text-start" aria-pressed={sel} disabled={gone} onclick={() => choose(o.key)}>
						<AskImage src={srcOf(o)} alt={o.image?.alt ?? o.label} width={o.image?.width ?? 4} height={o.image?.height ?? 3} />
						<span class="mt-1 flex items-center gap-1 text-small"
							><span class="sr-only">Select </span>
							<span class="font-mono text-meta">{letter(i)}</span>
							<span class="min-w-0 flex-1 truncate">{o.caption ?? o.label}</span>
							{#if sel}<span class="text-success"><span aria-hidden="true">✓</span><span class="sr-only">Selected</span></span>{/if}
							{#if gone}<span class="text-muted"><span aria-hidden="true">✕</span><span class="sr-only">Dismissed</span></span>{/if}
						</span>
					</button>
					<div class="flex">
						<button
							type="button"
							class="min-h-11 min-w-11 flex-1 rounded-field hover:bg-hover"
							aria-pressed={starred}
							aria-label="Shortlist {letter(i)}"
							disabled={gone}
							onclick={() => star(o.key)}
						>
							<span aria-hidden="true">{starred ? '★' : '☆'}</span>
						</button>
						<button
							type="button"
							class="min-h-11 min-w-11 flex-1 rounded-field hover:bg-hover"
							aria-label="Zoom {letter(i)}"
							onclick={(e) => zoom(e, o)}
						>
							<span aria-hidden="true">⌕</span>
						</button>
						{#if gone}
							<button
								type="button"
								class="min-h-11 min-w-11 flex-1 rounded-field hover:bg-hover"
								aria-label="Restore {letter(i)}"
								onclick={() => round.restore(o.key)}
							>
								<span aria-hidden="true">↺</span>
							</button>
						{:else}
							<button
								type="button"
								class="min-h-11 min-w-11 flex-1 rounded-field hover:bg-hover"
								aria-label="Dismiss {letter(i)}"
								onclick={() => dismiss(o.key)}
							>
								<span aria-hidden="true">✕</span>
							</button>
						{/if}
					</div>
				</li>
			{/each}
		</ul>
		<button
			type="button"
			class="h-14 shrink-0 rounded-field border border-line hover:bg-hover aria-disabled:opacity-60"
			aria-disabled={round.canCompare ? undefined : 'true'}
			onclick={() => round.canCompare && round.startCompare()}
		>
			Compare shortlisted ({round.contenders.length})
		</button>
	</div>
{/if}

<ImageViewer open={viewer.length > 0} items={viewer} onclose={closeViewer} />
