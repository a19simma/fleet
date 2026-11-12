<!--
@component
Shows a secret once with a focused heading. The Copy button appears only after
hydration. The value never leaves this component.
-->
<script lang="ts">
	import { onMount, type Snippet } from 'svelte';

	interface Props {
		id: string;
		value: string;
		label: string;
		children?: Snippet;
	}

	let { id, value, label, children }: Props = $props();
	let mounted = $state(false);
	let copied = $state('');

	onMount(() => {
		mounted = true;
	});

	function focusOnMount(node: HTMLElement) {
		node.focus();
	}

	async function copy() {
		try {
			await navigator.clipboard.writeText(value);
			copied = 'Copied';
		} catch {
			copied = 'Copy failed, select the text';
		}
	}
</script>

<section aria-labelledby="{id}-h" class="my-3 rounded-field border border-line p-3">
	<h3 id="{id}-h" tabindex="-1" class="font-semibold" use:focusOnMount>{label}</h3>
	<pre class="secret mt-2 rounded-field border border-line p-2" data-testid="{id}-value">{value}</pre>
	<p class="mt-2 text-small">This value is shown once. Store it now.</p>
	{#if children}{@render children()}{/if}
	{#if mounted}
		<button type="button" class="mt-2 h-7 rounded-field border border-line px-2 text-small hover:bg-hover" onclick={copy}
			>Copy</button
		>
	{/if}
	<span aria-live="polite" class="ms-2 text-small text-muted">{copied}</span>
</section>
