<!--
@component
The page title row with an optional action link and meta line.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';
	import { localHref, type LocalLink } from '../safe-href.js';

	interface Props {
		title: string;
		action?: LocalLink;
		meta?: Snippet;
		heading?: Snippet;
	}

	let { title, action, meta, heading }: Props = $props();
	const href = $derived(action === undefined ? undefined : localHref(action.href));
</script>

<header class="mb-4 flex flex-wrap items-center justify-between gap-2">
	<div>
		<h1 class="flex flex-wrap items-center gap-2 text-title">
			{#if heading}{@render heading()}{:else}{title}{/if}
		</h1>
		{#if meta}<div class="mt-1 text-small text-muted [&_a]:underline">{@render meta()}</div>{/if}
	</div>
	{#if action !== undefined && href !== undefined}
		<a
			{href}
			data-sveltekit-reload={action.reload === true ? '' : undefined}
			class="inline-flex min-h-6 min-w-6 items-center rounded-field bg-link px-3 py-1.5 font-medium text-on-link">{action.label}</a
		>
	{/if}
</header>
