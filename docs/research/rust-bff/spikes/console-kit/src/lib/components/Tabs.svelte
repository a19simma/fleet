<!--
@component
A row of links with the current one marked `aria-current="page"`.
-->
<script lang="ts">
	import { localHref } from '../safe-href.js';

	interface Item {
		readonly href: string;
		readonly label: string;
		readonly current: boolean;
	}

	interface Props {
		label: string;
		items: readonly Item[];
	}

	let { label, items }: Props = $props();
	const safe = $derived(
		items.flatMap((item) => {
			const href = localHref(item.href);
			return href === undefined ? [] : [{ ...item, href }];
		})
	);
</script>

<nav aria-label={label} class="mb-3 border-b border-line">
	<ul class="flex gap-4">
		{#each safe as item, i (i)}
			<li>
				<a
					href={item.href}
					aria-current={item.current ? 'page' : undefined}
					class="-mb-px inline-block border-b-2 py-2 hover:no-underline {item.current
						? 'border-link text-fg'
						: 'border-transparent text-muted'}">{item.label}</a
				>
			</li>
		{/each}
	</ul>
</nav>
