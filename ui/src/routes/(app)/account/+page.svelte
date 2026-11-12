<!--
@component
API tokens, passkeys and new-device codes. The add-passkey form keeps the ids
`passkey.js` reads.
-->
<script lang="ts">
	import { enhance } from '$app/forms';
	import Button from '#lib/components/Button.svelte';
	import CopyOnce from '#lib/components/CopyOnce.svelte';
	import EmptyState from '#lib/components/EmptyState.svelte';
	import Field from '#lib/components/Field.svelte';
	import NeedsJs from '#lib/components/NeedsJs.svelte';
	import Notice from '#lib/components/Notice.svelte';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import Table from '#lib/components/Table.svelte';
	import type { PageProps } from './$types';
	import { MAX_LABEL } from './limits.js';

	let { data, form }: PageProps = $props();
	let pending = $state('');

	const csrf = $derived(data.csrf);
	const errorFor = (name: string) => (form !== null && 'form' in form && form.form === name ? form.message : undefined);
	const createError = $derived(errorFor('create'));
	const onlyPasskey = $derived(data.passkeys.length <= 1);

	const track = (name: string) => () => {
		pending = name;
		return async ({ update }: { update: () => Promise<void> }) => {
			await update();
			pending = '';
		};
	};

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
	<script src="/static/passkey.js" defer></script>
</svelte:head>

<div class="max-w-content-form">
	<h1 class="mb-4 text-title">Account</h1>

	<section id="tokens" aria-labelledby="tokens-h" class="mb-8">
		<h2 id="tokens-h" class="mb-2 text-body font-semibold">API tokens</h2>
		{#if form !== null && 'created' in form && form.created !== undefined}
			<CopyOnce id="new-token" label="New token: {form.created.label}" value={form.created.secret} />
		{/if}
		{#if errorFor('revoke') !== undefined}<Notice kind="error">{errorFor('revoke')}</Notice>{/if}
		<Table id="token-table" caption="API tokens" captionHidden columns={tokenCols} rows={data.tokens}>
			{#snippet row(t)}
				<tr>
					<td><StatusBadge status={t.status} /></td>
					<td>{t.label}</td>
					<td class="text-meta">{t.createdAt}</td>
					<td>
						{#if t.status !== 'inactive'}
							<form method="POST" action="?/revoke" use:enhance={track(`revoke-${t.id}`)}>
								<input type="hidden" name="csrf" value={csrf} />
								<input type="hidden" name="id" value={t.id} />
								<Button variant="danger" size="sm" pending={pending === `revoke-${t.id}`} pendingLabel="Revoking"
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
		<form method="POST" action="?/create" class="mt-3 flex flex-col gap-2" use:enhance={track('create')}>
			<input type="hidden" name="csrf" value={csrf} />
			<Field
				id="token-label"
				name="label"
				label="Label"
				maxlength={MAX_LABEL}
				autocomplete="off"
				required
				{...createError !== undefined ? { error: createError } : {}}
			/>
			<div><Button variant="primary" pending={pending === 'create'} pendingLabel="Creating">Create token</Button></div>
		</form>
	</section>

	<section id="passkeys" aria-labelledby="passkeys-h" class="mb-8">
		<h2 id="passkeys-h" class="mb-2 text-body font-semibold">Passkeys</h2>
		{#if errorFor('passkey') !== undefined}<Notice kind="error">{errorFor('passkey')}</Notice>{/if}
		<Table id="passkey-table" caption="Passkeys" captionHidden columns={passkeyCols} rows={data.passkeys}>
			{#snippet row(p)}
				<tr>
					<td>{p.name}</td>
					<td class="text-meta">{p.createdAt}</td>
					<td class="text-meta">{p.lastUsedAt}</td>
					<td>
						<form method="POST" action="?/deletePasskey" use:enhance={track(`pk-${p.id}`)}>
							<input type="hidden" name="csrf" value={csrf} />
							<input type="hidden" name="id" value={p.id} />
							<Button
								variant="danger"
								size="sm"
								disabled={onlyPasskey}
								pending={pending === `pk-${p.id}`}
								pendingLabel="Deleting"
								{...onlyPasskey ? { describedby: 'only-passkey' } : {}}
								>Delete<span class="sr-only"> {p.name}</span></Button
							>
						</form>
					</td>
				</tr>
			{/snippet}
			{#snippet empty()}<EmptyState title="No passkeys" />{/snippet}
		</Table>
		{#if onlyPasskey}<p id="only-passkey" class="mt-1 text-small text-muted">You cannot delete your only passkey.</p>{/if}
		<NeedsJs message="Adding a passkey needs JavaScript." />
		<form id="passkey-form" class="mt-3">
			<Button variant="secondary" type="submit">Add a passkey</Button>
		</form>
		<p id="status" role="status" class="mt-1 text-small"></p>
	</section>

	<section id="device" aria-labelledby="device-h">
		<h2 id="device-h" class="mb-2 text-body font-semibold">New device</h2>
		{#if form !== null && 'device' in form && form.device !== undefined}
			<CopyOnce id="device-url" label="Device address" value={form.device.url}>
				<p class="mt-1 text-small">
					Open this address on the new device. It works once and expires in {form.device.minutes} minutes.
				</p>
			</CopyOnce>
		{/if}
		{#if errorFor('device') !== undefined}<Notice kind="error">{errorFor('device')}</Notice>{/if}
		<form method="POST" action="?/deviceCode" use:enhance={track('device')}>
			<input type="hidden" name="csrf" value={csrf} />
			<Button pending={pending === 'device'} pendingLabel="Creating">Create a code for a new device</Button>
		</form>
	</section>
</div>
