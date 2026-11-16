<!--
@component
Shows a secret once with a focused heading. The Copy button appears only after
hydration. The value never leaves this component.

Each copy clears the live message, then waits a tick and a frame before it
writes the result, so a screen reader re-announces "Copied" on a repeat copy.
A sequence number drops every state write from a copy that a later click
overtook, so a late failure never replaces a newer success.
-->
<script lang="ts">
	import { onMount, tick, type Snippet } from 'svelte';
	import Button from './Button.svelte';

	interface Props {
		id: string;
		value: string;
		label: string;
		children?: Snippet;
	}

	let { id, value, label, children }: Props = $props();
	let mounted = $state(false);
	let copied = $state('');
	let copySeq = 0;

	onMount(() => {
		mounted = true;
	});

	function focusOnMount(node: HTMLElement) {
		node.focus();
	}

	function nextFrame(): Promise<void> {
		if (typeof requestAnimationFrame === 'undefined') return Promise.resolve();
		return new Promise<void>((resolve) => {
			requestAnimationFrame(() => {
				resolve();
			});
		});
	}

	async function copy() {
		const seq = ++copySeq;
		let next: string;
		try {
			await navigator.clipboard.writeText(value);
			next = 'Copied';
		} catch {
			next = 'Copy failed, select the text';
		}
		if (seq !== copySeq) return;
		copied = '';
		await tick();
		await nextFrame();
		if (seq !== copySeq) return;
		copied = next;
	}
</script>

<section aria-labelledby="{id}-h" class="my-3 rounded-field border border-neutral p-3">
	<h3 id="{id}-h" tabindex="-1" class="font-semibold" use:focusOnMount>{label}</h3>
	<pre class="secret mt-2 rounded-field border border-line p-2" data-testid="{id}-value">{value}</pre>
	<p class="mt-2 text-small">This value is shown once. Store it now.</p>
	{#if children}<div class="mt-2 text-small">{@render children()}</div>{/if}
	<div class="mt-2">
		{#if mounted}<Button variant="secondary" size="sm" type="button" onclick={copy}>Copy</Button>{/if}
		<span aria-live="polite" class="ms-2 text-small text-muted">{copied}</span>
	</div>
</section>
