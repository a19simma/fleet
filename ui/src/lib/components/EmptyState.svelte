<!--
@component
An empty list: title, hint and at most one local action link.
-->
<script lang="ts">
	import { localHref } from '#lib/safe-href.js';

	interface Action {
		readonly href: string;
		readonly label: string;
		readonly reload?: boolean;
	}

	interface Props {
		title: string;
		hint?: string;
		action?: Action;
	}

	let { title, hint, action }: Props = $props();
	const href = $derived(action === undefined ? undefined : localHref(action.href));
</script>

<section class="rounded-field border border-dashed border-line px-6 py-8">
	<h2 class="font-semibold">{title}</h2>
	{#if hint !== undefined}<p class="mt-1 text-muted">{hint}</p>{/if}
	{#if action !== undefined && href !== undefined}
		{#if action.reload === true}
			<a class="mt-3 inline-block" {href} data-sveltekit-reload>{action.label}</a>
		{:else}
			<a class="mt-3 inline-block" {href}>{action.label}</a>
		{/if}
	{/if}
</section>
