<script lang="ts">
	import Table from '../../src/lib/components/Table.svelte';

	interface Row {
		readonly name: string;
		readonly jobs: number;
	}

	const columns = [
		{ key: 'name', label: 'Name' },
		{ key: 'jobs', label: 'Jobs', numeric: true }
	] as const;
	const rows: readonly Row[] = [
		{ name: 'build', jobs: 12 },
		{ name: 'test', jobs: 3 }
	];
</script>

{#snippet row(r: Row)}
	<tr><td>{r.name}</td><td>{r.jobs}</td></tr>
{/snippet}
{#snippet empty()}
	<p>No rows.</p>
{/snippet}

<section data-fixture="Table">
	<Table id="boxes" caption="Boxes" {columns} {rows} {row} {empty} />
	<Table id="none" caption="Empty" captionHidden compact {columns} rows={[]} {row} {empty} />
</section>
