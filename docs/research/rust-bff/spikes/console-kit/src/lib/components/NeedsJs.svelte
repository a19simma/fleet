<!--
@component
A warning that renders on the server and goes away once the page hydrates.
Svelte drops `<noscript>` from SSR output, so this stands in for it.
-->
<script lang="ts">
	import { onMount } from 'svelte';
	import Notice from './Notice.svelte';

	interface Props {
		message: string;
	}

	let { message }: Props = $props();
	let hydrated = $state(false);

	onMount(() => {
		hydrated = true;
	});
</script>

{#if !hydrated}<Notice kind="warning">{message}</Notice>{/if}
