<!--
@component
A captioned data table in a focusable scroll region. Renders `empty` instead
of the table when there are no rows. Links live in cells, never on rows.
-->
<script lang="ts" generics="T">
	import type { Snippet } from 'svelte';

	interface Column {
		readonly key: string;
		readonly label: string;
		readonly numeric?: boolean;
	}

	interface Props {
		id: string;
		caption: string;
		captionHidden?: boolean;
		columns: readonly Column[];
		rows: readonly T[];
		row: Snippet<[T]>;
		empty: Snippet;
		compact?: boolean;
	}

	let { id, caption, captionHidden = false, columns, rows, row, empty, compact = false }: Props = $props();
	const captionId = $derived(`${id}-caption`);
</script>

{#if rows.length === 0}
	{@render empty()}
{:else}
	<div class="relative overflow-x-auto" role="region" aria-label="{caption}, scrollable" tabindex="0">
		<table class="w-full border-collapse text-left {compact ? 'table-compact' : ''}">
			<caption id={captionId} class={captionHidden ? 'sr-only' : 'pb-2 text-left font-semibold'}>{caption}</caption>
			<thead>
				<tr class="border-b border-line">
					{#each columns as col (col.key)}
						<th scope="col" class="px-2 py-1 text-meta font-medium text-muted {col.numeric ? 'text-right' : ''}">{col.label}</th>
					{/each}
				</tr>
			</thead>
			<tbody
				class="[&_td]:px-2 [&_td]:align-middle [&>tr]:border-b [&>tr]:border-line {compact
					? '[&>tr]:h-row-compact'
					: '[&>tr]:h-row'} [@media(hover:hover)]:[&>tr:hover]:bg-hover"
			>
				{#each rows as r, i (i)}
					{@render row(r)}
				{/each}
			</tbody>
		</table>
	</div>
{/if}
