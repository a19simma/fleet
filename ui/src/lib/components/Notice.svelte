<!--
@component
An inline message for form results. Warnings and errors are alerts.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';

	type Kind = 'info' | 'success' | 'warning' | 'error';

	interface Props {
		kind: Kind;
		children: Snippet;
	}

	let { kind, children }: Props = $props();

	const BORDER: Record<Kind, string> = {
		info: 'border-s-info',
		success: 'border-s-success',
		warning: 'border-s-warning',
		error: 'border-s-error'
	};
</script>

<div
	class="my-3 rounded-field border border-s-[3px] border-line bg-sunken px-3 py-2 {BORDER[kind]}"
	role={kind === 'info' || kind === 'success' ? 'status' : 'alert'}
	data-kind={kind}
>
	{@render children()}
</div>
