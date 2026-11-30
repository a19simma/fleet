<!--
@component
Signed-in shell: skip link, sidebar or mobile menu, and the main landmark.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';
	import { navigating, page } from '$app/state';
	import TabBar from '#lib/components/TabBar.svelte';
	import type { LayoutData } from './$types';

	interface Props {
		data: LayoutData;
		children: Snippet;
	}

	interface NavLink {
		readonly href: string;
		readonly label: string;
		readonly ported: boolean;
	}

	interface NavGroup {
		readonly id: string;
		readonly label: string;
		readonly links: readonly NavLink[];
	}

	let { data, children }: Props = $props();

	const groups: readonly NavGroup[] = $derived([
		{
			id: 'nav-run',
			label: 'Run',
			links: [
				{ href: '/decisions', label: 'Decisions', ported: true },
				{ href: '/jobs', label: 'Jobs', ported: true },
				{ href: '/boxes', label: 'Boxes', ported: true },
				{ href: '/work', label: 'Work', ported: false },
				{ href: '/pitfalls', label: 'Pitfalls', ported: false }
			]
		},
		{
			id: 'nav-setup',
			label: 'Setup',
			links: [
				{ href: '/profiles', label: 'Profiles', ported: false },
				{ href: '/environments', label: 'Environments', ported: false },
				{ href: '/repos', label: 'Repositories', ported: false },
				{ href: '/remotes', label: 'Remotes', ported: false },
				{ href: '/credentials', label: 'Credentials', ported: false },
				...(data.user.isAdmin ? [{ href: '/catalog', label: 'Catalog', ported: false }] : [])
			]
		},
		{
			id: 'nav-access',
			label: 'Access',
			links: [
				{ href: '/box-tokens', label: 'Box tokens', ported: false },
				{ href: '/capabilities', label: 'Capabilities', ported: false }
			]
		}
	]);

	function current(href: string): boolean {
		const path = page.url.pathname;
		return path === href || path.startsWith(`${href}/`);
	}

	const reviewing = $derived(page.route.id === '/(app)/decisions/review');

	const mode = $derived(page.route.id === '/(app)/account' ? 'add' : undefined);
</script>

{#snippet nav(prefix: string)}
	<nav aria-label="Main" class="flex h-full flex-col gap-4 p-3">
		<a href="/jobs" class="px-2 font-semibold text-fg">fleet</a>
		{#each groups as group (group.id)}
			<div>
				<p id="{prefix}-{group.id}" class="px-2 pb-1 text-meta text-muted">{group.label}</p>
				<ul aria-labelledby="{prefix}-{group.id}">
					{#each group.links as link (link.href)}
						<li>
							<a
								href={link.href}
								data-sveltekit-reload={link.ported ? undefined : ''}
								aria-current={current(link.href) ? 'page' : undefined}
								class="flex h-11 items-center lg:h-8 border-s-2 px-2 text-fg hover:bg-hover hover:no-underline {current(link.href)
									? 'border-link bg-hover'
									: 'border-transparent'}">{link.label}</a
							>
						</li>
					{/each}
				</ul>
			</div>
		{/each}
		<div class="mt-auto flex flex-col gap-1 border-t border-line pt-3">
			<a
				href="/account"
				data-sveltekit-reload
				aria-current={current('/account') ? 'page' : undefined}
				class="flex h-11 items-center lg:h-8 border-s-2 px-2 text-fg hover:bg-hover hover:no-underline {current('/account')
					? 'border-link bg-hover'
					: 'border-transparent'}">Account</a
			>
			<p class="truncate px-2 text-small text-muted" title={data.user.name}>{data.user.name}</p>
			<form method="post" action="/logout" class="px-2">
				<input type="hidden" name="csrf" value={data.csrf} />
				<button type="submit" class="h-11 lg:h-7 rounded-field border border-line px-2 text-small hover:bg-hover">Sign out</button>
			</form>
		</div>
	</nav>
{/snippet}

<a
	href="#app"
	class="sr-only z-10 min-h-6 min-w-6 rounded-field bg-link px-3 py-2 text-on-link focus:not-sr-only focus:absolute focus:start-2 focus:top-2"
	>Skip to content</a
>
<div class="min-h-dvh lg:flex">
	<aside class="sticky top-0 hidden h-screen w-sidebar shrink-0 overflow-y-auto border-e border-line bg-sunken lg:block">
		{@render nav('wide')}
	</aside>
	{#if !reviewing}
		<details class="mobile-menu border-b border-line bg-sunken lg:hidden">
			<summary class="flex h-11 cursor-pointer items-center px-4">☰ Menu</summary>
			{@render nav('narrow')}
		</details>
	{/if}
	<main
		id="app"
		tabindex="-1"
		data-mode={mode}
		data-csrf={data.csrf}
		aria-busy={navigating.to !== null ? 'true' : undefined}
		class="min-w-0 flex-1 p-4 lg:p-6 {reviewing ? '' : 'pb-[calc(10rem+env(safe-area-inset-bottom))] lg:pb-6'}"
	>
		<div class="mx-auto max-w-content-list">
			{@render children()}
		</div>
	</main>
</div>

{#if !reviewing}
	<TabBar path={page.url.pathname} pending={data.pending} />
{/if}
