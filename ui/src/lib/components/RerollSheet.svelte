<!--
@component
Confirms a reroll with an optional one-line note. Nothing is sent until Confirm.
-->
<script lang="ts">
	import { MAX_FEEDBACK_CHARS } from '#lib/asks/types.js';
	import Sheet from './Sheet.svelte';

	interface Props {
		open: boolean;
		what: string;
		left: number;
		onconfirm: (note: string) => void;
		onclose: () => void;
	}

	let { open, what, left, onconfirm, onclose }: Props = $props();
	let note = $state('');
	const used = $derived(3 - left + 1);
</script>

<Sheet {open} title="Reroll {what}" {onclose}>
	<p class="mb-3">Ask the job for a new {what}. This is reroll {used} of 3 and cannot be undone: the job starts work at once.</p>
	<label class="block font-medium" for="reroll-note">Note for the job (optional)</label>
	<textarea
		id="reroll-note"
		class="mt-1 min-h-24 w-full rounded-field border border-line bg-sunken p-2 text-[16px] lg:text-body"
		maxlength={MAX_FEEDBACK_CHARS}
		bind:value={note}></textarea>
	{#snippet footer()}
		<div class="flex gap-2">
			<button type="button" class="h-14 flex-1 rounded-field border border-line hover:bg-hover" onclick={onclose}>Cancel</button>
			<button
				type="button"
				class="h-14 flex-1 rounded-field border border-accept bg-accept font-medium text-on-link"
				onclick={() => {
					onconfirm(note);
					note = '';
				}}>Confirm reroll</button
			>
		</div>
	{/snippet}
</Sheet>
