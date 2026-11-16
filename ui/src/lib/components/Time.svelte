<!--
@component
A relative time with the ISO value in `datetime` and `title`.
-->
<script lang="ts">
	import { absolute, relative } from '#lib/time.js';

	interface Props {
		ms: number | undefined;
		nowMs: number;
	}

	let { ms, nowMs }: Props = $props();
</script>

{#if ms === undefined}
	<span aria-hidden="true">–</span><span class="sr-only">none</span>
{:else}
	<time class="tabular-nums" datetime={absolute(ms)} title={absolute(ms)}>{relative(ms, nowMs)}</time>
{/if}
