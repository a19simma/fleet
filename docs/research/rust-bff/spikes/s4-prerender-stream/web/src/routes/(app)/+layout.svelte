<!--
@component
Signed-in shell: the kit sidebar with the Run, Setup and Access groups, filled
from `GET /api/session` after mount. Pages read the session through
`SESSION_CONTEXT`. Signed out goes to `/login?next=`; a
failed session read shows the fixed error copy. Before hydration a NeedsJs
notice says the data needs JavaScript, and `main` is marked busy only from mount
until the session read settles.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';
	import { onMount, setContext } from 'svelte';
	import { page } from '$app/state';
	import ErrorState from '#lib/console/components/ErrorState.svelte';
	import NeedsJs from '#lib/console/components/NeedsJs.svelte';
	import Sidebar from '#lib/console/components/Sidebar.svelte';
	import { NEEDS_JS_PAGE } from '#lib/messages.js';
	import { navGroups } from '#lib/nav.js';
	import { SESSION_CONTEXT, loadSession, type SessionResult } from '#lib/session.js';

	interface Props {
		children: Snippet;
	}

	let { children }: Props = $props();
	let result: SessionResult | undefined = $state();
	let mounted = $state(false);

	const session = $derived(result?.kind === 'signed-in' ? result.session : undefined);
	const groups = $derived(navGroups(session?.user ?? { id: '', isAdmin: false }));

	setContext(SESSION_CONTEXT, () => session);

	onMount(() => {
		mounted = true;
		const ctl = new AbortController();
		void loadSession(fetch, location.pathname + location.search, ctl.signal).then((r) => {
			if (r.kind === 'aborted') return;
			if (r.kind === 'signed-out') location.assign(r.href);
			else result = r;
		});
		return () => ctl.abort();
	});
</script>

<Sidebar
	{groups}
	currentPath={page.url.pathname}
	userName={session?.user.name ?? ''}
	signOutAction="/logout"
	csrf={session?.csrf}
	busy={mounted && result === undefined}
>
	<div class="flex flex-col gap-4">
		<NeedsJs message={NEEDS_JS_PAGE} />
		{#if result?.kind === 'error'}
			<ErrorState status={result.status} retryHref={page.url.pathname + page.url.search} />
		{:else}
			{@render children()}
		{/if}
	</div>
</Sidebar>
