<script lang="ts">
	import { fade } from 'svelte/transition';

	let count = $state(0);
	let open = $state(false);
	let wide = $derived(count >= 2);
</script>

<h1>CSP spike</h1>
<button type="button" data-testid="inc" onclick={() => count++}>Count {count}</button>
<button type="button" data-testid="toggle" onclick={() => (open = !open)}>Toggle</button>
<div data-testid="bar" class="bar" class:active={open} class:wide>bar</div>
{#if open}
	<p data-testid="faded" transition:fade={{ duration: 200 }}>Faded in</p>
{/if}

<style>
	.bar {
		width: 10px;
	}
	.wide {
		width: 30px;
	}
	.active {
		outline: 2px solid black;
	}
</style>
