<!--
@component
A row of links with the current one marked `aria-current="page"`.
-->
<script lang="ts">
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
</script>

<nav aria-label={label} class="mb-3 border-b border-line">
	<ul class="flex gap-4">
		{#each items as item (item.href)}
			<li>
				<a
					href={item.href}
					aria-current={item.current ? 'page' : undefined}
					class="-mb-px inline-flex min-h-11 items-center border-b-2 py-2 lg:min-h-0 hover:no-underline {item.current
						? 'border-link text-fg'
						: 'border-transparent text-muted'}">{item.label}</a
				>
			</li>
		{/each}
	</ul>
</nav>
