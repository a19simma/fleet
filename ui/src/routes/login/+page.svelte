<!--
@component
Passkey sign-in page.
-->
<script lang="ts">
	import Button from '#lib/components/Button.svelte';
	import Field from '#lib/components/Field.svelte';
	import NeedsJs from '#lib/components/NeedsJs.svelte';
	import Notice from '#lib/components/Notice.svelte';
	import type { PageProps } from './$types';

	let { form }: PageProps = $props();
</script>

<svelte:head>
	<title>Sign in · Fleet</title>
	<script src="/static/passkey.js" defer></script>
</svelte:head>

<main id="app" data-mode="login" tabindex="-1" class="flex min-h-screen items-center justify-center p-4">
	<div class="w-full max-w-96 rounded-field border border-line bg-sunken p-6">
		<h1 class="text-title">Sign in</h1>
		{#if form?.needsJs === true}
			<Notice kind="warning">Passkey sign-in needs JavaScript in this browser.</Notice>
		{:else}
			<NeedsJs message="Passkey sign-in needs JavaScript in this browser." />
		{/if}
		<form id="passkey-form" method="post" class="mt-4 flex flex-col gap-3">
			<Field id="username" name="username" label="Username" autocomplete="username webauthn" required />
			<Button variant="primary">Sign in with a passkey</Button>
		</form>
		<p id="status" role="status" aria-live="polite" class="mt-3 min-h-5 text-small"></p>
	</div>
</main>
