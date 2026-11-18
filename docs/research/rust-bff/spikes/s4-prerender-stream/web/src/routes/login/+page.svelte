<!--
@component
Passkey sign-in page, prerendered. `/static/passkey.js`, proxied from
fleet-server, runs the ceremony against `#app[data-mode=login]`,
`#passkey-form`, `#username` and `#status`. The BFF sends a signed-in visitor
to `/jobs` before this page loads; a native POST without JavaScript is 400.
-->
<script lang="ts">
	import Button from '#lib/console/components/Button.svelte';
	import Field from '#lib/console/components/Field.svelte';
	import NeedsJs from '#lib/console/components/NeedsJs.svelte';
	import { NEEDS_JS_SIGN_IN } from '#lib/messages.js';
</script>

<svelte:head>
	<title>Sign in · Fleet</title>
	<script src="/static/passkey.js" defer></script>
</svelte:head>

<main id="app" data-mode="login" tabindex="-1" class="flex min-h-screen items-center justify-center p-4">
	<div class="w-full max-w-96 rounded-field border border-line bg-sunken p-6">
		<h1 class="text-title">Sign in</h1>
		<NeedsJs message={NEEDS_JS_SIGN_IN} />
		<form id="passkey-form" method="post" class="mt-4 flex flex-col gap-3">
			<Field id="username" name="username" label="Username" autocomplete="username webauthn" required />
			<Button variant="primary">Sign in with a passkey</Button>
		</form>
		<p id="status" role="status" aria-live="polite" class="mt-3 min-h-5 text-small empty:mt-0 empty:min-h-0"></p>
	</div>
</main>
