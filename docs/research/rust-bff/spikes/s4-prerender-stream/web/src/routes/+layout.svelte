<!--
@component
Root layout: renders the page and drops the `200.html` needs-JS notice once mounted.
The signed-in shell lives in `(app)/+layout.svelte`.
-->
<script lang="ts">
	import '#lib/console/console.css';
	import type { Snippet } from 'svelte';
	import { onMount } from 'svelte';

	interface Props {
		children: Snippet;
	}

	let { children }: Props = $props();

	onMount(() => {
		document.getElementById('needs-js')?.remove();
	});
</script>

{@render children()}
