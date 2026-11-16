<!--
@component
A native button. While `pending` it is disabled, `aria-busy` and shows
`pendingLabel`. The `sidebar` variant is secondary and uses one fill, through
`press:`, for both hover and press, so the state shows on the sunken sidebar.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';

	type Variant = 'primary' | 'secondary' | 'sidebar' | 'danger' | 'ghost';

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
		onclick?: (event: MouseEvent) => void;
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
		onclick,
		children
	}: Props = $props();

	const VARIANT: Record<Variant, string> = {
		primary: 'bg-link text-on-link border border-link press:bg-link-strong press:border-link-strong',
		secondary: 'border border-neutral text-fg enabled:hover:bg-hover enabled:active:bg-nav-hover',
		sidebar: 'border border-neutral text-fg press:bg-nav-hover',
		danger: 'border border-error text-error press:bg-error press:text-surface enabled:active:border-fg',
		ghost: 'text-link enabled:hover:underline'
	};
	const SIZE = { sm: 'h-7 min-w-6 px-2 text-small', md: 'h-8 min-w-6 px-3' } as const;
</script>

<button
	{id}
	{type}
	{formaction}
	{onclick}
	disabled={disabled || pending}
	aria-busy={pending ? 'true' : undefined}
	aria-describedby={describedby}
	class="inline-flex items-center justify-center gap-1 rounded-field font-medium disabled:cursor-not-allowed disabled:opacity-60 {VARIANT[
		variant
	]} {SIZE[size]}"
>
	{#if pending && pendingLabel !== undefined}{pendingLabel}{:else}{@render children()}{/if}
</button>
