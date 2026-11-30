<!--
@component
A labelled native select with the same shape as `Field`.
-->
<script lang="ts">
	interface Option {
		readonly value: string;
		readonly label: string;
	}

	interface Props {
		id: string;
		label: string;
		name: string;
		options: readonly Option[];
		value: string;
		onchange?: (event: Event & { currentTarget: HTMLSelectElement }) => void;
	}

	let { id, label, name, options, value, onchange }: Props = $props();
</script>

<div class="flex flex-col gap-1">
	<label for={id} class="text-small font-medium">{label}</label>
	<select
		{id}
		{name}
		{onchange}
		class="h-8 rounded-field border border-neutral bg-surface px-2 text-[16px] text-fg max-lg:h-11 lg:text-body"
	>
		{#each options as o (o.value)}
			<option value={o.value} selected={o.value === value}>{o.label}</option>
		{/each}
	</select>
</div>
