<!--
@component
Signed-in shell from ADR-0070: skip link, sidebar on wide screens, a
disclosure menu on narrow ones, and the main landmark. Nav groups, the current
path, the user label and the sign-out form action all come in as props.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';
	import { localHref, type LocalLink } from '../safe-href.js';
	import Button from './Button.svelte';

	interface NavGroup {
		readonly id: string;
		readonly label: string;
		readonly links: readonly LocalLink[];
	}

	interface Props {
		groups: readonly NavGroup[];
		currentPath: string;
		userName: string;
		signOutAction: string;
		csrf?: string;
		homeHref?: string;
		accountHref?: string;
		busy?: boolean;
		children: Snippet;
	}

	let {
		groups,
		currentPath,
		userName,
		signOutAction,
		csrf,
		homeHref = '/jobs',
		accountHref = '/account',
		busy = false,
		children
	}: Props = $props();

	function bare(path: string): string {
		const cut = path.split(/[?#]/u, 1)[0] ?? '';
		return cut.length > 1 && cut.endsWith('/') ? cut.slice(0, -1) : cut;
	}

	function current(href: string): boolean {
		const here = bare(currentPath);
		const target = bare(href);
		return here === target || (target !== '/' && here.startsWith(`${target}/`));
	}

	function navClass(href: string): string {
		const state = current(href) ? 'border-link bg-hover font-semibold' : 'border-transparent';
		return `flex h-8 items-center border-s-2 px-2 text-fg hover:bg-nav-hover hover:no-underline ${state}`;
	}

	const home = $derived(localHref(homeHref));
	const account = $derived(localHref(accountHref));
	const safeGroups = $derived(
		groups.map((group) => ({
			...group,
			links: group.links.flatMap((link) => {
				const href = localHref(link.href);
				return href === undefined ? [] : [{ ...link, href }];
			})
		}))
	);
</script>

{#snippet nav(prefix: string, label: string)}
	<nav aria-label={label} class="flex h-full flex-col gap-4 p-3">
		{#if home !== undefined}<a href={home} class="px-2 font-semibold text-fg">fleet</a>{/if}
		{#each safeGroups as group (group.id)}
			<div>
				<p id="{prefix}-{group.id}" class="px-2 pb-1 text-meta text-muted">{group.label}</p>
				<ul aria-labelledby="{prefix}-{group.id}">
					{#each group.links as link, i (i)}
						<li>
							<a
								href={link.href}
								data-sveltekit-reload={link.reload === true ? '' : undefined}
								aria-current={current(link.href) ? 'page' : undefined}
								class={navClass(link.href)}>{link.label}</a
							>
						</li>
					{/each}
				</ul>
			</div>
		{/each}
		<div class="mt-auto flex flex-col gap-1 border-t border-line pt-3">
			{#if account !== undefined}
				<a href={account} data-sveltekit-reload aria-current={current(account) ? 'page' : undefined} class={navClass(account)}>Account</a>
			{/if}
			<p class="truncate px-2 text-small text-muted" title={userName}>{userName}</p>
			<form method="post" action={signOutAction} class="px-2">
				{#if csrf !== undefined}<input type="hidden" name="csrf" value={csrf} />{/if}
				<Button variant="sidebar" size="sm">Sign out</Button>
			</form>
		</div>
	</nav>
{/snippet}

<a
	href="#app"
	class="sr-only z-10 min-h-6 min-w-6 rounded-field bg-link px-3 py-2 text-on-link focus:not-sr-only focus:absolute focus:px-3 focus:py-2 focus:start-2 focus:top-2"
	>Skip to content</a
>
<div class="min-h-screen lg:flex">
	<aside class="sticky top-0 hidden h-screen w-sidebar shrink-0 overflow-y-auto border-e border-line bg-sunken lg:block">
		{@render nav('wide', 'Main')}
	</aside>
	<details class="mobile-menu border-b border-line bg-sunken lg:hidden">
		<summary class="flex h-11 cursor-pointer items-center px-4">☰ Menu</summary>
		{@render nav('narrow', 'Main menu')}
	</details>
	<main id="app" tabindex="-1" aria-busy={busy ? 'true' : undefined} class="min-w-0 flex-1 p-4 lg:p-6">
		<div class="mx-auto max-w-content-list">
			{@render children()}
		</div>
	</main>
</div>
