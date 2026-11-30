<!--
@component
A native button. While `pending` it is disabled, `aria-busy` and shows
`pendingLabel`.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';

	type Variant = 'primary' | 'secondary' | 'danger' | 'ghost';

	interface Props {
		variant?: Variant;
		size?: 'sm' | 'md';
		type?: 'submit' | 'button';
		id?: string;
		pending?: boolean;
		pendingLabel?: string;
		disabled?: boolean;
		describedby?: string;
		formaction?: string;
		children: Snippet;
	}

	let {
		variant = 'secondary',
		size = 'md',
		type = 'submit',
		id,
		pending = false,
		pendingLabel,
		disabled = false,
		describedby,
		formaction,
		children
	}: Props = $props();

	const VARIANT: Record<Variant, string> = {
		primary: 'bg-link text-on-link border border-link enabled:hover:opacity-90',
		secondary: 'border border-line text-fg enabled:hover:bg-hover',
		danger: 'border border-error text-error enabled:hover:bg-error enabled:hover:text-surface',
		ghost: 'text-link enabled:hover:underline'
	};
	const SIZE = { sm: 'h-7 min-w-6 px-2 text-small max-lg:h-11', md: 'h-8 min-w-6 px-3 max-lg:h-11' } as const;
</script>

<button
	{id}
	{type}
	{formaction}
	disabled={disabled || pending}
	aria-busy={pending ? 'true' : undefined}
	aria-describedby={describedby}
	class="inline-flex items-center justify-center gap-1 rounded-field font-medium disabled:cursor-not-allowed disabled:opacity-60 {VARIANT[
		variant
	]} {SIZE[size]}"
>
	{#if pending && pendingLabel !== undefined}{pendingLabel}{:else}{@render children()}{/if}
</button>
