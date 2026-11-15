<!--
@component
Root layout: renders the page. The signed-in shell lives in `(app)/+layout.svelte`.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';

	interface Props {
		children: Snippet;
	}

	let { children }: Props = $props();
</script>

{@render children()}
