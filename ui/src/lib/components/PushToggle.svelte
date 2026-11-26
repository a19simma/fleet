<!--
@component
The push switch of the inbox. It renders only when the server flag is on, and asks for permission only on a tap.
-->
<script lang="ts">
	import { onMount } from 'svelte';
	import { disablePush, enablePush, pushState, type PushState, type Register, type Unregister } from '#lib/push.js';

	interface Props {
		vapidKey: string;
		register: Register;
		unregister?: Unregister;
	}

	let { vapidKey, register, unregister }: Props = $props();
	let current = $state<PushState>('unsupported');
	let busy = $state(false);

	onMount(() => void pushState().then((s) => (current = s)));

	async function toggle(): Promise<void> {
		busy = true;
		try {
			current = current === 'on' ? await disablePush(unregister) : await enablePush(vapidKey, register);
		} finally {
			busy = false;
		}
	}
</script>

{#if current !== 'unsupported'}
	<div class="my-3 flex flex-wrap items-center gap-2 text-small" data-testid="push-toggle">
		{#if current === 'denied'}
			<p class="text-muted">Notifications are blocked. Allow them in the browser settings to get a push when a job asks.</p>
		{:else}
			<button
				type="button"
				class="min-h-11 rounded-field border border-line px-3 hover:bg-hover"
				aria-pressed={current === 'on'}
				disabled={busy}
				onclick={toggle}>{current === 'on' ? 'Notifications on' : 'Turn on notifications'}</button
			>
		{/if}
	</div>
{/if}
