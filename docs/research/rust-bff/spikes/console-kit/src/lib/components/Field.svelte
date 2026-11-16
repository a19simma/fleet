<!--
@component
A labelled text input with optional hint and error, both linked through
`aria-describedby`.
-->
<script lang="ts">
	import type { HTMLInputAttributes } from 'svelte/elements';

	interface Props {
		id: string;
		label: string;
		name: string;
		type?: 'text' | 'search';
		value?: string;
		required?: boolean;
		maxlength?: number;
		inputmode?: HTMLInputAttributes['inputmode'];
		autocomplete?: HTMLInputAttributes['autocomplete'];
		hint?: string;
		error?: string;
		disabled?: boolean;
	}

	let {
		id,
		label,
		name,
		type = 'text',
		value = '',
		required = false,
		maxlength,
		inputmode,
		autocomplete,
		hint,
		error,
		disabled = false
	}: Props = $props();

	const describedBy = $derived(
		[hint !== undefined ? `${id}-hint` : '', error !== undefined ? `${id}-error` : ''].filter((s) => s !== '').join(' ') || undefined
	);
</script>

<div class="flex flex-col gap-1">
	<label for={id} class="text-small font-medium">
		{label}
		{#if required}<span class="font-normal text-muted">(required)</span>{/if}
	</label>
	<input
		{id}
		{name}
		{type}
		{value}
		{required}
		{maxlength}
		{inputmode}
		{autocomplete}
		{disabled}
		aria-describedby={describedBy}
		aria-invalid={error !== undefined ? 'true' : undefined}
		class="h-8 rounded-field border bg-surface px-2 text-base text-fg md:text-body disabled:cursor-not-allowed disabled:opacity-60 {error !==
		undefined
			? 'border-error'
			: 'border-neutral'}"
	/>
	{#if hint !== undefined}<p id="{id}-hint" class="text-meta text-muted">{hint}</p>{/if}
	{#if error !== undefined}<p id="{id}-error" class="text-meta text-error">Error: {error}</p>{/if}
</div>
