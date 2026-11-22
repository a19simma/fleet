<!--
@component
The six-second undo toast. A countdown bar runs by CSS; focus on Undo pauses the session timer.
-->
<script lang="ts">
	import { cssVar } from '#lib/asks/swipe.js';
	import { UNDO_MS } from '#lib/asks/review.svelte.js';

	interface Props {
		label: string;
		onundo: () => void;
		onpause: () => void;
		onresume: () => void;
	}

	let { label, onundo, onpause, onresume }: Props = $props();
	let paused = $state(false);
</script>

<div
	role="status"
	class="fixed inset-x-4 bottom-[calc(5.5rem+env(safe-area-inset-bottom))] z-30 mx-auto max-w-md overflow-hidden rounded-field border border-line bg-sunken {paused
		? 'paused'
		: ''}"
	data-testid="undo-toast"
>
	<div class="flex min-h-11 items-center justify-between gap-3 px-3">
		<span>{label}</span>
		<button
			type="button"
			class="min-h-11 min-w-11 rounded-field px-3 font-medium text-link hover:bg-hover"
			onclick={onundo}
			onfocus={() => {
				paused = true;
				onpause();
			}}
			onblur={() => {
				paused = false;
				onresume();
			}}>Undo</button
		>
	</div>
	<div class="countdown h-1 bg-accept" use:cssVar={{ '--dur': `${UNDO_MS}ms` }}></div>
</div>
