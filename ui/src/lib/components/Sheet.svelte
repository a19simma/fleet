<!--
@component
A bottom sheet on a native modal dialog: focus trap, Escape and backdrop close, and focus returns to the opener.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';
	import { swipe } from '#lib/asks/swipe.js';

	interface Props {
		open: boolean;
		title: string;
		onclose: () => void;
		tall?: boolean;
		children: Snippet;
		footer?: Snippet;
	}

	let { open, title, onclose, tall = false, children, footer }: Props = $props();
	let dialog: HTMLDialogElement | undefined = $state();

	$effect(() => {
		if (dialog === undefined) return;
		if (open && !dialog.open) dialog.showModal();
		if (!open && dialog.open) dialog.close();
	});

	function backdrop(e: MouseEvent): void {
		if (e.target === dialog) onclose();
	}
</script>

<dialog
	bind:this={dialog}
	aria-label={title}
	{onclose}
	onclick={backdrop}
	class="m-0 mt-auto h-[85dvh] max-h-none w-full max-w-none rounded-t-field border border-line bg-surface p-0 text-fg backdrop:bg-sunken/80 sm:m-auto sm:h-[80dvh] sm:max-w-xl sm:rounded-field {tall
		? 'h-dvh sm:h-[90dvh]'
		: ''}"
>
	<div class="flex h-full flex-col">
		<div
			class="swipe-handle flex min-h-14 items-center justify-between border-b border-line px-4"
			use:swipe={{ axes: 'both', onOverlay: () => {}, onCommit: (c) => c === 'down' && onclose() }}
		>
			<h2 class="font-semibold">{title}</h2>
			<button type="button" class="min-h-11 min-w-11 rounded-field border border-line px-3 hover:bg-hover" onclick={onclose}>Close</button>
		</div>
		<div class="min-h-0 flex-1 overflow-y-auto overscroll-contain p-4">
			{#if open}{@render children()}{/if}
		</div>
		{#if footer}<div class="border-t border-line p-4">{@render footer()}</div>{/if}
	</div>
</dialog>
