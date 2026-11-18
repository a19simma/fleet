<!--
@component
API tokens, passkeys and new-device codes, read from `GET /api/account` once
the shell's session check has signed the user in. Writes POST JSON with the session's CSRF token. A new token secret and
a device address show once in CopyOnce and are dropped on dismiss.
-->
<script lang="ts">
	import { getContext } from 'svelte';
	import Button from '#lib/console/components/Button.svelte';
	import CopyOnce from '#lib/console/components/CopyOnce.svelte';
	import EmptyState from '#lib/console/components/EmptyState.svelte';
	import ErrorState from '#lib/console/components/ErrorState.svelte';
	import Field from '#lib/console/components/Field.svelte';
	import Notice from '#lib/console/components/Notice.svelte';
	import StatusBadge from '#lib/console/components/StatusBadge.svelte';
	import Table from '#lib/console/components/Table.svelte';
	import { MAX_LABEL, displayDate, tokenLabel } from '#lib/account.js';
	import { AccountPage } from '#lib/account.svelte.js';
	import { SESSION_CONTEXT, type Session } from '#lib/session.js';

	const session = getContext<() => Session | undefined>(SESSION_CONTEXT);
	const ctl = new AccountPage(
		(input, init) => fetch(input, init),
		() => session()?.csrf,
		(href) => location.assign(href),
		() => location.pathname + location.search
	);

	const ready = $derived(session()?.csrf !== undefined);
	const onlyPasskey = $derived(ctl.account?.passkeys.length === 1);

	$effect(() => {
		if (!ready) return;
		const abort = new AbortController();
		void ctl.load(abort.signal);
		return () => abort.abort();
	});

	async function onCreate(event: SubmitEvent) {
		event.preventDefault();
		const form = event.currentTarget;
		if (!(form instanceof HTMLFormElement)) return;
		const label = new FormData(form).get('label');
		if (await ctl.create(typeof label === 'string' ? label : '')) form.reset();
	}

	function onSubmit(run: () => Promise<void>) {
		return (event: SubmitEvent) => {
			event.preventDefault();
			void run();
		};
	}

	const tokenCols = [
		{ key: 'status', label: 'Status' },
		{ key: 'label', label: 'Label' },
		{ key: 'created', label: 'Created' },
		{ key: 'actions', label: 'Actions' }
	];
	const passkeyCols = [
		{ key: 'name', label: 'Name' },
		{ key: 'created', label: 'Created' },
		{ key: 'used', label: 'Last used' },
		{ key: 'actions', label: 'Actions' }
	];
</script>

<svelte:head>
	<title>Account · Fleet</title>
</svelte:head>

<div class="max-w-content-form">
	<h1 class="mb-4 text-title">Account</h1>

	{#if ctl.loadError !== undefined}
		<ErrorState status={ctl.loadError} retryHref="/account" />
	{:else if ctl.account !== undefined}
		{#if ctl.reloadFailed}<Notice kind="warning">Could not refresh the account. The lists below may be out of date.</Notice>{/if}
		<section id="tokens" aria-labelledby="tokens-h" class="mb-8">
			<h2 id="tokens-h" class="mb-2 text-body font-semibold">API tokens</h2>
			{#if ctl.created !== undefined}
				<CopyOnce id="new-token" label="New token: {ctl.created.label}" value={ctl.created.secret}>
					<button type="button" class="mt-2 h-7 rounded-field border border-line px-2 text-small hover:bg-hover" onclick={() => ctl.dismissToken()}>Done</button>
				</CopyOnce>
			{/if}
			{#if ctl.errors.revoke !== undefined}<Notice kind="error">{ctl.errors.revoke}</Notice>{/if}
			<Table id="token-table" caption="API tokens" captionHidden columns={tokenCols} rows={ctl.account.tokens}>
				{#snippet row(t)}
					<tr>
						<td><StatusBadge status={t.status} label={tokenLabel(t.status)} /></td>
						<td>{t.label}</td>
						<td class="text-meta"><time class="whitespace-nowrap" datetime={t.createdAt}>{displayDate(t.createdAt)}</time></td>
						<td>
							{#if t.status !== 'inactive'}
								<form onsubmit={onSubmit(() => ctl.revoke(t.id))}>
									<Button variant="danger" size="sm" disabled={!ready} pending={ctl.pending.has(`revoke-${t.id}`)} pendingLabel="Revoking"
										>Revoke<span class="sr-only"> token {t.label}</span></Button
									>
								</form>
							{/if}
						</td>
					</tr>
				{/snippet}
				{#snippet empty()}
					<EmptyState title="No API tokens" hint="Create one to use the fleet CLI from another machine." />
				{/snippet}
			</Table>
			<form class="mt-3 flex flex-col gap-2" onsubmit={onCreate}>
				<Field
					id="token-label"
					name="label"
					label="Label"
					maxlength={MAX_LABEL}
					autocomplete="off"
					required
					{...ctl.errors.create !== undefined ? { error: ctl.errors.create } : {}}
				/>
				<div><Button variant="primary" disabled={!ready} pending={ctl.pending.has('create')} pendingLabel="Creating">Create token</Button></div>
			</form>
		</section>

		<section id="passkeys" aria-labelledby="passkeys-h" class="mb-8">
			<h2 id="passkeys-h" class="mb-2 text-body font-semibold">Passkeys</h2>
			{#if ctl.errors.passkey !== undefined}<Notice kind="error">{ctl.errors.passkey}</Notice>{/if}
			<Table id="passkey-table" caption="Passkeys" captionHidden columns={passkeyCols} rows={ctl.account.passkeys}>
				{#snippet row(p)}
					<tr>
						<td>{p.name}</td>
						<td class="text-meta"><time class="whitespace-nowrap" datetime={p.createdAt}>{displayDate(p.createdAt)}</time></td>
						<td class="text-meta">{p.lastUsedAt}</td>
						<td>
							<form onsubmit={onSubmit(() => ctl.deletePasskey(p.id))}>
								<Button
									variant="danger"
									size="sm"
									disabled={onlyPasskey || !ready}
									pending={ctl.pending.has(`pk-${p.id}`)}
									pendingLabel="Deleting"
									{...onlyPasskey ? { describedby: 'only-passkey' } : {}}>Delete<span class="sr-only"> {p.name}</span></Button
								>
							</form>
						</td>
					</tr>
				{/snippet}
				{#snippet empty()}<EmptyState title="No passkeys" />{/snippet}
			</Table>
			{#if onlyPasskey}<p id="only-passkey" class="mt-1 text-small text-muted">You cannot delete your only passkey.</p>{/if}
		</section>

		<section id="device" aria-labelledby="device-h">
			<h2 id="device-h" class="mb-2 text-body font-semibold">New device</h2>
			{#if ctl.device !== undefined}
				<CopyOnce id="device-url" label="Device address" value={ctl.device.url}>
					<p class="mt-1 text-small">
						Open this address on the new device. It works once and expires in {ctl.device.minutes} minutes.
					</p>
					<button type="button" class="mt-2 h-7 rounded-field border border-line px-2 text-small hover:bg-hover" onclick={() => ctl.dismissDevice()}>Done</button>
				</CopyOnce>
			{/if}
			{#if ctl.errors.device !== undefined}<Notice kind="error">{ctl.errors.device}</Notice>{/if}
			<form onsubmit={onSubmit(() => ctl.deviceCode())}>
				<Button disabled={!ready} pending={ctl.pending.has('device')} pendingLabel="Creating">Create a code for a new device</Button>
			</form>
		</section>
	{:else}
		<p class="text-muted" aria-busy="true">Loading</p>
	{/if}
</div>
