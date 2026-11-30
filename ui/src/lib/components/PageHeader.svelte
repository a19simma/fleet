<!--
@component
The page title row with an optional action link and meta line.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';

	interface Action {
		readonly href: string;
		readonly label: string;
		readonly reload?: boolean;
	}

	interface Props {
		title: string;
		action?: Action;
		meta?: Snippet;
		heading?: Snippet;
	}

	let { title, action, meta, heading }: Props = $props();
</script>

<header class="mb-4 flex flex-wrap items-center justify-between gap-2">
	<div>
		<h1 class="flex flex-wrap items-center gap-2 text-title">
			{#if heading}{@render heading()}{:else}{title}{/if}
		</h1>
		{#if meta}<div class="mt-1 text-small text-muted [&_a]:underline">{@render meta()}</div>{/if}
	</div>
	{#if action !== undefined}
		{#if action.reload === true}
			<a
				href={action.href}
				data-sveltekit-reload
				class="inline-flex min-h-6 max-lg:min-h-11 min-w-6 items-center rounded-field bg-link px-3 py-1.5 font-medium text-on-link"
				>{action.label}</a
			>
		{:else}
			<a
				href={action.href}
				class="inline-flex min-h-6 max-lg:min-h-11 min-w-6 items-center rounded-field bg-link px-3 py-1.5 font-medium text-on-link"
				>{action.label}</a
			>
		{/if}
	{/if}
</header>
