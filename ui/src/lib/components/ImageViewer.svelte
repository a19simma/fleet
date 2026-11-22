<!--
@component
The full-screen image viewer. One or two images share one zoom transform; Unlink lets each move alone.
Buttons and keys cover pinch and drag: Fit, 2x, 3x, + and -.
-->
<script lang="ts">
	import { SvelteMap } from 'svelte/reactivity';
	import { ZoomState } from '#lib/asks/zoom.svelte.js';
	import Sheet from './Sheet.svelte';

	/** One image shown in the viewer. */
	export interface ViewerItem {
		readonly letter: string;
		readonly src: string;
		readonly alt: string;
		readonly caption?: string | undefined;
	}

	interface Props {
		open: boolean;
		items: readonly ViewerItem[];
		onclose: () => void;
	}

	let { open, items, onclose }: Props = $props();
	const shared = new ZoomState();
	const own = new ZoomState();
	let linked = $state(true);
	let active = $state(0);
	let announce = $state('');
	const surfaces: (HTMLElement | undefined)[] = $state([undefined, undefined]);
	const layers: (HTMLElement | undefined)[] = $state([undefined, undefined]);
	const pointers = new SvelteMap<number, { x: number; y: number; i: number }>();
	let pinch: { dist: number; i: number } | undefined;

	function zoomOf(i: number): ZoomState {
		return linked || i === 0 ? shared : own;
	}

	$effect(() => {
		for (const i of [0, 1]) {
			const layer = layers[i];
			if (layer === undefined) continue;
			const z = zoomOf(i);
			layer.style.setProperty('--zs', String(z.scale));
			layer.style.setProperty('--tx', `${z.x}px`);
			layer.style.setProperty('--ty', `${z.y}px`);
		}
	});

	function size(i: number): { w: number; h: number } {
		const r = surfaces[i]?.getBoundingClientRect();
		return { w: r?.width ?? 0, h: r?.height ?? 0 };
	}

	function set(scale: number): void {
		for (const i of linked ? [0] : [active]) {
			const { w, h } = size(i);
			zoomOf(i).zoomTo(scale, w / 2, h / 2, w, h);
		}
		announce = scale === 1 ? 'Fit' : `Zoom ${scale} times`;
	}

	function step(delta: number): void {
		set(Math.round(zoomOf(linked ? 0 : active).scale + delta));
	}

	function down(e: PointerEvent, i: number): void {
		active = i;
		pointers.set(e.pointerId, { x: e.clientX, y: e.clientY, i });
		(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
		if (pointers.size === 2) {
			const [a, b] = [...pointers.values()];
			if (a !== undefined && b !== undefined) pinch = { dist: Math.hypot(a.x - b.x, a.y - b.y), i };
		}
	}

	function move(e: PointerEvent, i: number): void {
		const p = pointers.get(e.pointerId);
		if (p === undefined) return;
		const { w, h } = size(i);
		if (pointers.size === 2 && pinch !== undefined) {
			pointers.set(e.pointerId, { ...p, x: e.clientX, y: e.clientY });
			const [a, b] = [...pointers.values()];
			if (a === undefined || b === undefined) return;
			const dist = Math.hypot(a.x - b.x, a.y - b.y);
			if (pinch.dist > 0) zoomOf(i).zoomTo(zoomOf(i).scale * (dist / pinch.dist), w / 2, h / 2, w, h);
			pinch = { ...pinch, dist };
			return;
		}
		const z = zoomOf(i);
		if (z.zoomed) z.pan(e.clientX - p.x, e.clientY - p.y, w, h);
		pointers.set(e.pointerId, { ...p, x: e.clientX, y: e.clientY });
	}

	function up(e: PointerEvent): void {
		pointers.delete(e.pointerId);
		pinch = undefined;
	}

	function toggleLink(): void {
		if (linked) own.copy(shared);
		linked = !linked;
		announce = linked ? 'Zoom linked' : 'Zoom unlinked';
	}

	function key(e: KeyboardEvent): void {
		if (!open) return;
		if (e.key === '+' || e.key === '=') step(1);
		else if (e.key === '-') step(-1);
		else if (e.key === '0') set(1);
		else return;
		e.preventDefault();
	}
</script>

<svelte:window onkeydown={key} />

<Sheet {open} title={items.length > 1 ? 'Compare images' : 'Image'} tall {onclose}>
	<div class="flex flex-wrap items-center gap-2 pb-3" role="toolbar" aria-label="Zoom">
		{#each [1, 2, 3] as s (s)}
			<button
				type="button"
				class="min-h-11 min-w-11 rounded-field border px-3 {Math.round(shared.scale) === s ? 'border-link text-link' : 'border-line'}"
				aria-pressed={Math.round(shared.scale) === s}
				onclick={() => set(s)}>{s === 1 ? 'Fit' : `${s}x`}</button
			>
		{/each}
		<button type="button" class="min-h-11 min-w-11 rounded-field border border-line px-3" aria-label="Zoom out" onclick={() => step(-1)}
			>−</button
		>
		<button type="button" class="min-h-11 min-w-11 rounded-field border border-line px-3" aria-label="Zoom in" onclick={() => step(1)}
			>+</button
		>
		{#if items.length > 1}
			<button
				type="button"
				class="min-h-11 rounded-field border px-3 {linked ? 'border-link text-link' : 'border-line'}"
				aria-pressed={linked}
				onclick={toggleLink}>{linked ? 'Linked' : 'Unlinked'}</button
			>
		{/if}
	</div>
	<p class="sr-only" role="status">{announce}</p>
	<div class="grid gap-3">
		{#each items as it, i (it.letter)}
			<figure>
				<div
					bind:this={surfaces[i]}
					class="zoom-surface h-[40dvh] rounded-field bg-sunken"
					role="group"
					aria-label="Image {it.letter}, zoomable"
					onpointerdown={(e) => down(e, i)}
					onpointermove={(e) => move(e, i)}
					onpointerup={up}
					onpointercancel={up}
				>
					<div bind:this={layers[i]} class="zoom-layer h-full w-full">
						<img src={it.src} alt={it.alt} class="h-full w-full object-contain" draggable="false" />
					</div>
				</div>
				<figcaption class="mt-1 text-small text-muted">
					<span class="font-mono">{it.letter}</span>{it.caption === undefined ? '' : ` · ${it.caption}`}
				</figcaption>
			</figure>
		{/each}
	</div>
</Sheet>
