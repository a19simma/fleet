<!--
@component
A captioned data table in a focusable scroll region. Renders `empty` instead
of the table when there are no rows. Links live in cells, never on rows.
Body cells of a `numeric` column get the `num` class, for up to twelve
columns.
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

	const NUM_CELL = [
		'[&>tr>td:nth-child(1)]:num',
		'[&>tr>td:nth-child(2)]:num',
		'[&>tr>td:nth-child(3)]:num',
		'[&>tr>td:nth-child(4)]:num',
		'[&>tr>td:nth-child(5)]:num',
		'[&>tr>td:nth-child(6)]:num',
		'[&>tr>td:nth-child(7)]:num',
		'[&>tr>td:nth-child(8)]:num',
		'[&>tr>td:nth-child(9)]:num',
		'[&>tr>td:nth-child(10)]:num',
		'[&>tr>td:nth-child(11)]:num',
		'[&>tr>td:nth-child(12)]:num'
	] as const;
	const numCells = $derived(
		columns
			.map((col, i) => (col.numeric === true ? NUM_CELL[i] : undefined))
			.filter((c) => c !== undefined)
			.join(' ')
	);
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
						<th scope="col" class="px-2 py-1 text-meta font-medium text-muted {col.numeric === true ? 'num' : ''}">{col.label}</th>
					{/each}
				</tr>
			</thead>
			<tbody
				class="[&_td]:px-2 [&_td]:align-middle [&>tr]:border-b [&>tr]:border-line {compact
					? '[&>tr]:h-row-compact'
					: '[&>tr]:h-row'} [@media(hover:hover)]:[&>tr:hover]:bg-hover {numCells}"
			>
				{#each rows as r, i (i)}
					{@render row(r)}
				{/each}
			</tbody>
		</table>
	</div>
{/if}
