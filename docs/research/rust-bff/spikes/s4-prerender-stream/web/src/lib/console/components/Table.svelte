<!--
@component
A captioned data table in a focusable scroll region. Renders `empty` instead
of the table when there are no rows. Links live in cells, never on rows.
The `row` snippet receives the row and a cell class lookup: pass a column
key, get `num` for a numeric column and an empty string otherwise. Put the
result on each `td` so alignment follows the column key, not the cell position.
The region is a tab stop even when nothing overflows: detecting overflow needs
script, and the kit renders without it.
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
		row: Snippet<[T, (key: string) => string]>;
		empty: Snippet;
		compact?: boolean;
	}

	let { id, caption, captionHidden = false, columns, rows, row, empty, compact = false }: Props = $props();
	const captionId = $derived(`${id}-caption`);

	const numericKeys = $derived(new Set(columns.filter((col) => col.numeric === true).map((col) => col.key)));
	const cellClass = (key: string): string => (numericKeys.has(key) ? 'num' : '');
</script>

{#if rows.length === 0}
	{@render empty()}
{:else}
	<div class="relative overflow-x-auto focus-visible:outline-offset-[-2px]" role="region" aria-label="{caption}, scrollable" tabindex="0">
		<table class="w-full border-collapse text-left {compact ? 'table-compact' : ''}">
			<caption id={captionId} class={captionHidden ? 'sr-only' : 'px-2 pb-2 text-left font-semibold'}>{caption}</caption>
			<thead>
				<tr class="border-b border-line">
					{#each columns as col (col.key)}
						<th scope="col" class="px-2 py-1 text-meta font-medium text-muted {col.numeric === true ? 'num' : ''}">{col.label}</th>
					{/each}
				</tr>
			</thead>
			<tbody
				class="[&_td]:px-2 [&_td]:align-middle [&>tr]:border-b [&>tr]:border-line {compact
					? '[&>tr]:h-row-compact'
					: '[&>tr]:h-row'} [@media(hover:hover)]:[&>tr:hover]:bg-hover"
			>
				{#each rows as r, i (i)}
					{@render row(r, cellClass)}
				{/each}
			</tbody>
		</table>
	</div>
{/if}
