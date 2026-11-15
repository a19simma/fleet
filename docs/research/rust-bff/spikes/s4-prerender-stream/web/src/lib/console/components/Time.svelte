<!--
@component
A relative time with the ISO value in `datetime` and `title`. Renders "none"
when `ms` is missing, not finite, or outside the Date range.
-->
<script lang="ts">
	import { absolute, relative } from '../time.js';

	interface Props {
		ms: number | undefined;
		nowMs: number;
	}

	let { ms, nowMs }: Props = $props();
	const iso = $derived(ms === undefined ? undefined : absolute(ms));
	const rel = $derived(ms === undefined ? undefined : relative(ms, nowMs));
</script>

{#if iso === undefined || rel === undefined}
	<span aria-hidden="true">–</span><span class="sr-only">none</span>
{:else}
	<time class="tabular-nums" datetime={iso} title={iso}>{rel}</time>
{/if}
