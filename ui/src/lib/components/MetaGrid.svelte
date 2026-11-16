<!--
@component
A definition list of label and value pairs. A value can be a snippet; an
empty value reads "none".
-->
<script lang="ts">
	import type { Snippet } from 'svelte';

	interface Item {
		readonly label: string;
		readonly value?: string | undefined;
		readonly mono?: boolean;
		readonly snippet?: Snippet | undefined;
	}

	interface Props {
		items: readonly Item[];
	}

	let { items }: Props = $props();
</script>

<dl class="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1">
	{#each items as item (item.label)}
		<dt class="text-meta leading-5 text-muted">{item.label}</dt>
		<dd class="min-w-0 break-words {item.mono === true ? 'font-mono text-meta leading-5' : ''}">
			{#if item.snippet !== undefined}
				{@render item.snippet()}
			{:else if item.value !== undefined && item.value !== ''}
				{item.value}
			{:else}
				<span aria-hidden="true">–</span><span class="sr-only">none</span>
			{/if}
		</dd>
	{/each}
</dl>
