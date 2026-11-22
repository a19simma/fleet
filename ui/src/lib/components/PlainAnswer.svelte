<!--
@component
The no-JavaScript answer form for the first pending ask. A decision is a radio list with one Send button; a plan is Approve and Reject.
It posts to the `answer` action and goes away once the page hydrates.
-->
<script lang="ts">
	import { onMount } from 'svelte';
	import { titleOf } from '#lib/asks/inbox.js';
	import type { Ask } from '#lib/asks/types.js';
	import Notice from './Notice.svelte';

	interface Props {
		ask: Ask | undefined;
		csrf: string;
		error?: string | undefined;
		answered?: boolean;
	}

	let { ask, csrf, error, answered = false }: Props = $props();
	let hydrated = $state(false);

	onMount(() => {
		hydrated = true;
	});

	const json = (o: object): string => JSON.stringify(o);
</script>

{#if !hydrated}
	<div data-testid="plain-answer">
		<h1 class="text-title">Decisions</h1>
		{#if error !== undefined}<Notice kind="error">{error}</Notice>{/if}
		{#if answered}<Notice kind="success">Answer sent.</Notice>{/if}
		{#if ask === undefined}
			<p class="mt-2 text-muted">Nothing is waiting.</p>
		{:else}
			<form method="POST" action="?/answer" class="mt-2 flex flex-col gap-3">
				<input type="hidden" name="id" value={ask.id} />
				<input type="hidden" name="version" value={ask.version} />
				<input type="hidden" name="csrf" value={csrf} />
				<fieldset class="flex flex-col gap-2">
					<legend class="font-medium">{titleOf(ask)}</legend>
					{#if ask.kind === 'decision'}
						{#each ask.spec.options as o, i (o.key)}
							<label class="flex min-h-11 items-start gap-2 rounded-field border border-line p-3">
								<input type="radio" name="outcome" value={json({ outcome: 'pick', key: o.key })} required />
								<span
									><span class="font-medium">{String.fromCharCode(65 + i)}. {o.label}</span><span class="block text-muted">{o.detail}</span
									></span
								>
							</label>
						{/each}
						<button type="submit" class="min-h-11 rounded-field border border-accept bg-accept px-4 font-medium text-on-link">Send</button>
					{:else}
						<div class="flex gap-2">
							<button
								type="submit"
								name="outcome"
								value={json({ outcome: 'reject' })}
								class="min-h-11 flex-1 rounded-field border border-line px-4">Reject</button
							>
							<button
								type="submit"
								name="outcome"
								value={json({ outcome: 'approve' })}
								class="min-h-11 flex-1 rounded-field border border-accept bg-accept px-4 font-medium text-on-link">Approve</button
							>
						</div>
					{/if}
				</fieldset>
			</form>
		{/if}
	</div>
{/if}
