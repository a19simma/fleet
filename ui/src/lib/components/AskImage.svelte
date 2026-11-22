<!--
@component
An option image with fixed aspect ratio, a loading skeleton, a failed state with Retry, and a slow notice.
Alt text always comes from the validated spec.
-->
<script lang="ts">
	import { onMount } from 'svelte';

	interface Props {
		src: string;
		alt: string;
		width: number;
		height: number;
		slowMs?: number;
	}

	let { src, alt, width, height, slowMs = 4000 }: Props = $props();
	let status = $state<'loading' | 'loaded' | 'failed'>('loading');
	let slow = $state(false);
	let attempt = $state(0);
	let img: HTMLImageElement | undefined = $state();

	onMount(() => {
		if (img?.complete !== true) return;
		status = img.naturalWidth > 0 ? 'loaded' : 'failed';
	});

	$effect(() => {
		void attempt;
		slow = false;
		if (status !== 'loading') return;
		const id = setTimeout(() => (slow = true), slowMs);
		return () => clearTimeout(id);
	});

	function retry(): void {
		status = 'loading';
		attempt += 1;
	}
</script>

<div class="relative w-full overflow-hidden rounded-field bg-sunken" data-testid="ask-image" data-status={status}>
	{#key attempt}
		<img
			bind:this={img}
			src={attempt === 0 ? src : `${src}?retry=${attempt}`}
			{alt}
			{width}
			{height}
			class="block h-auto w-full {status === 'loaded' ? '' : 'invisible'}"
			loading="lazy"
			decoding="async"
			onload={() => (status = 'loaded')}
			onerror={() => (status = 'failed')}
		/>
	{/key}
	{#if status !== 'loaded'}
		<div class="absolute inset-0 flex flex-col items-center justify-center gap-1 p-2 text-center text-small" role="status">
			{#if status === 'failed'}
				<p class="text-error"><span aria-hidden="true">✕ </span>Image failed to load</p>
				<button type="button" class="min-h-11 rounded-field border border-line bg-surface px-3 text-link" onclick={retry}
					>Retry image</button
				>
			{:else}
				<p class="text-muted">
					<span aria-hidden="true" class="animate-status-pulse">● </span>{slow ? 'Still loading image' : 'Loading image'}
				</p>
			{/if}
		</div>
	{/if}
</div>
