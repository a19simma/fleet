<!--
@component
The bottom tab bar of the phone layout: Decisions with a pending badge, Jobs and Boxes.
-->
<script lang="ts">
	interface Tab {
		readonly href: string;
		readonly label: string;
		readonly glyph: string;
		readonly badge?: number | undefined;
	}

	interface Props {
		path: string;
		pending: number | undefined;
	}

	let { path, pending }: Props = $props();

	const tabs: readonly Tab[] = $derived([
		{ href: '/decisions', label: 'Decisions', glyph: '▲', badge: pending },
		{ href: '/jobs', label: 'Jobs', glyph: '●' },
		{ href: '/boxes', label: 'Boxes', glyph: '■' }
	]);

	function current(href: string): boolean {
		return path === href || path.startsWith(`${href}/`);
	}
</script>

<nav aria-label="Tabs" class="fixed inset-x-0 bottom-0 z-20 flex border-t border-line bg-sunken pb-[env(safe-area-inset-bottom)] lg:hidden">
	{#each tabs as tab (tab.href)}
		<a
			href={tab.href}
			aria-current={current(tab.href) ? 'page' : undefined}
			class="flex h-14 min-w-11 flex-1 flex-col items-center justify-center gap-0.5 text-meta text-fg hover:bg-hover hover:no-underline {current(
				tab.href
			)
				? 'border-t-2 border-link'
				: 'border-t-2 border-transparent text-muted'}"
		>
			<span aria-hidden="true">{tab.glyph}</span>
			<span>
				{tab.label}
				{#if tab.badge !== undefined && tab.badge > 0}
					<span class="ms-1 rounded-badge bg-warning px-1 text-on-link" data-testid="pending-badge"
						>{tab.badge}<span class="sr-only"> pending</span></span
					>
				{/if}
			</span>
		</a>
	{/each}
</nav>
