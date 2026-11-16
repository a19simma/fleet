<!--
@component
An empty list: title, hint and at most one local action link.
-->
<script lang="ts">
	import { localHref, type LocalLink } from '../safe-href.js';

	interface Props {
		title: string;
		hint?: string;
		action?: LocalLink;
	}

	let { title, hint, action }: Props = $props();
	const href = $derived(action === undefined ? undefined : localHref(action.href));
</script>

<section class="rounded-field border border-dashed border-neutral px-6 py-8 wrap-anywhere">
	<h2 class="font-semibold">{title}</h2>
	{#if hint !== undefined}<p class="mt-1 max-w-prose text-muted">{hint}</p>{/if}
	{#if action !== undefined && href !== undefined}
		<a class="mt-3 inline-flex min-h-6 items-center underline" {href} data-sveltekit-reload={action.reload === true ? '' : undefined}
			>{action.label}</a
		>
	{/if}
</section>
