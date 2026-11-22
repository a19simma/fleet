<!--
@component
The fixed bottom action bar of a review card. Every button is 56px high; labels drop to glyphs below 360px.
-->
<script lang="ts">
	import type { BarAction } from '#lib/asks/bar.js';

	interface Props {
		actions: readonly BarAction[];
	}

	let { actions }: Props = $props();
</script>

<div
	class="flex flex-wrap gap-2 border-t border-line bg-surface px-4 pt-2 pb-[max(0.5rem,env(safe-area-inset-bottom))]"
	data-testid="action-bar"
>
	{#each actions as a (a.id)}
		<button
			type="button"
			data-action={a.id}
			aria-label={a.aria}
			aria-disabled={a.disabled === true ? 'true' : undefined}
			aria-describedby={a.disabled === true && a.reason !== undefined ? `reason-${a.id}` : undefined}
			class="flex h-14 items-center justify-center gap-1 rounded-field border font-medium aria-disabled:opacity-60 {a.width} {a.primary ===
			true
				? 'min-w-24 flex-1 border-accept bg-accept text-on-link'
				: 'border-line bg-surface hover:bg-hover'}"
			onclick={() => a.disabled !== true && a.onclick()}
		>
			<span aria-hidden="true">{a.glyph}</span>
			<span class="max-[359px]:sr-only">{a.label}</span>
		</button>
		{#if a.disabled === true && a.reason !== undefined}
			<span id="reason-{a.id}" class="sr-only">{a.reason}</span>
		{/if}
	{/each}
</div>
